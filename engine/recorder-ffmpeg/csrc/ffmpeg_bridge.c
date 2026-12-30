#include "ffmpeg_bridge.h"

#include <d3d11.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/avutil.h>
#include <libavutil/channel_layout.h>
#include <libavutil/dict.h>
#include <libavutil/error.h>
#include <libavutil/frame.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_d3d11va.h>
#include <libavutil/log.h>
#include <libavutil/opt.h>
#include <libavutil/pixfmt.h>
#include <libavutil/rational.h>
#include <libavutil/samplefmt.h>

struct FfHwDevice {
    AVBufferRef *device_ref;
};

struct FfEncoder {
    AVCodecContext *codec_ctx;
    AVBufferRef *hw_frames_ref;
    AVPacket *scratch_pkt;
    int uses_bgra;
};

struct FfHwFramePool {
    AVBufferRef *hw_frames_ref;
};

struct FfAudioEncoder {
    AVCodecContext *codec_ctx;
    AVFrame *scratch_frame;
    AVPacket *scratch_pkt;
    uint32_t channels;
    uint32_t sample_rate;
};

struct FfHwFrame {
    AVFrame *frame;
};

struct FfPacket {
    AVPacket *pkt;
};

struct FfMuxer {
    AVFormatContext *fmt_ctx;
    AVStream *video_stream;
    AVRational video_enc_tb;
    int64_t last_video_dts;
    int has_video_dts;
    uint32_t num_audio_streams;
    AVStream *audio_streams[FF_MAX_AUDIO_TRACKS];
    AVRational audio_enc_tb[FF_MAX_AUDIO_TRACKS];
    int64_t last_audio_dts[FF_MAX_AUDIO_TRACKS];
    int has_audio_dts[FF_MAX_AUDIO_TRACKS];
    AVPacket *scratch_pkt;
    int header_written;
};

struct FfMuxerTemplate {
    AVCodecParameters *video_par;
    AVRational video_enc_tb;
    AVRational video_framerate;
    uint32_t num_audio_streams;
    AVCodecParameters *audio_pars[FF_MAX_AUDIO_TRACKS];
    AVRational audio_enc_tb[FF_MAX_AUDIO_TRACKS];
    char audio_titles[FF_MAX_AUDIO_TRACKS][128];
};

static void write_err(char *buf, size_t len, const char *prefix, int averr) {
    if (!buf || len == 0) {
        return;
    }
    if (averr < 0) {
        char avmsg[AV_ERROR_MAX_STRING_SIZE];
        av_strerror(averr, avmsg, sizeof(avmsg));
        snprintf(buf, len, "%s: %s (code %d)", prefix, avmsg, averr);
    } else {
        snprintf(buf, len, "%s", prefix);
    }
    buf[len - 1] = '\0';
}

void ff_bridge_init_logging(void) {
    av_log_set_level(AV_LOG_WARNING);
}

FfHwDevice *ff_hw_device_create_from_d3d11(
    void *d3d11_device,
    char *err_buf,
    size_t err_buf_len
) {
    if (!d3d11_device) {
        write_err(err_buf, err_buf_len, "d3d11_device pointer is null", 0);
        return NULL;
    }

    AVBufferRef *dev_ref = av_hwdevice_ctx_alloc(AV_HWDEVICE_TYPE_D3D11VA);
    if (!dev_ref) {
        write_err(err_buf, err_buf_len, "av_hwdevice_ctx_alloc(D3D11VA) failed", 0);
        return NULL;
    }

    AVHWDeviceContext *hwdev = (AVHWDeviceContext *)dev_ref->data;
    AVD3D11VADeviceContext *d3d_ctx = (AVD3D11VADeviceContext *)hwdev->hwctx;

    ID3D11Device *dev = (ID3D11Device *)d3d11_device;
    ID3D11Device_AddRef(dev);
    d3d_ctx->device = dev;
    d3d_ctx->BindFlags = D3D11_BIND_RENDER_TARGET;

    int ret = av_hwdevice_ctx_init(dev_ref);
    if (ret < 0) {
        write_err(err_buf, err_buf_len, "av_hwdevice_ctx_init(D3D11VA) failed", ret);
        av_buffer_unref(&dev_ref);
        return NULL;
    }

    FfHwDevice *wrapper = (FfHwDevice *)calloc(1, sizeof(FfHwDevice));
    if (!wrapper) {
        write_err(err_buf, err_buf_len, "out of memory allocating FfHwDevice", 0);
        av_buffer_unref(&dev_ref);
        return NULL;
    }
    wrapper->device_ref = dev_ref;
    return wrapper;
}

void ff_hw_device_destroy(FfHwDevice *dev) {
    if (!dev) {
        return;
    }
    av_buffer_unref(&dev->device_ref);
    free(dev);
}

void ff_hw_device_lock(FfHwDevice *dev) {
    if (!dev || !dev->device_ref) {
        return;
    }
    AVHWDeviceContext *hwdev = (AVHWDeviceContext *)dev->device_ref->data;
    AVD3D11VADeviceContext *d3d_ctx = (AVD3D11VADeviceContext *)hwdev->hwctx;
    if (d3d_ctx->lock) {
        d3d_ctx->lock(d3d_ctx->lock_ctx);
    }
}

void ff_hw_device_unlock(FfHwDevice *dev) {
    if (!dev || !dev->device_ref) {
        return;
    }
    AVHWDeviceContext *hwdev = (AVHWDeviceContext *)dev->device_ref->data;
    AVD3D11VADeviceContext *d3d_ctx = (AVD3D11VADeviceContext *)hwdev->hwctx;
    if (d3d_ctx->unlock) {
        d3d_ctx->unlock(d3d_ctx->lock_ctx);
    }
}

static int configure_encoder_options(
    AVCodecContext *ctx,
    const FfEncoderConfig *cfg,
    char *err_buf,
    size_t err_buf_len
) {
    const char *name = cfg->encoder_name ? cfg->encoder_name : "";
    int is_nvenc = strstr(name, "_nvenc") != NULL;
    int is_amf = strstr(name, "_amf") != NULL;
    int is_qsv = strstr(name, "_qsv") != NULL;
    char num_buf[64];

    if (is_nvenc) {
        int is_hevc = strstr(name, "hevc_") != NULL;
        int is_h264 = strstr(name, "h264_") != NULL;
        if (cfg->preset_name && cfg->preset_name[0] != '\0') {
            av_opt_set(ctx->priv_data, "preset", cfg->preset_name, 0);
        }
        const char *tune = (cfg->tune_name && cfg->tune_name[0] != '\0') ? cfg->tune_name : "hq";
        uint32_t surfaces = cfg->surfaces > 0 ? cfg->surfaces : 24;
        uint32_t delay = cfg->delay > 0 ? cfg->delay : 6;
        av_opt_set(ctx->priv_data, "tune", tune, 0);
        av_opt_set(ctx->priv_data, "forced-idr", "1", 0);
        /* Keep encoding strictly on dedicated NVENC silicon:
         * - spatial-aq=0 avoids CUDA 3D/Compute shaders competing behind a 99%-saturated game 3D queue.
         * - multipass=disabled removes the extra pass + sync barrier per frame.
         * - surfaces + delay give an async hardware pipeline so NvEncLockBitstream never lockstep-stalls. */
        av_opt_set(ctx->priv_data, "spatial-aq", "0", 0);
        av_opt_set(ctx->priv_data, "multipass", "disabled", 0);
        snprintf(num_buf, sizeof(num_buf), "%u", surfaces);
        av_opt_set(ctx->priv_data, "surfaces", num_buf, 0);
        snprintf(num_buf, sizeof(num_buf), "%u", delay);
        av_opt_set(ctx->priv_data, "delay", num_buf, 0);
        if (is_h264) {
            av_opt_set(ctx->priv_data, "profile", "high", 0);
        } else if (is_hevc) {
            av_opt_set(ctx->priv_data, "profile", "main", 0);
        }

        switch (cfg->rc_mode) {
            case FF_RC_CQP:
                av_opt_set(ctx->priv_data, "rc", "constqp", 0);
                snprintf(num_buf, sizeof(num_buf), "%u", cfg->qp_or_cq);
                av_opt_set(ctx->priv_data, "qp", num_buf, 0);
                ctx->bit_rate = 0;
                break;
            case FF_RC_CQ_VBR:
                av_opt_set(ctx->priv_data, "rc", "vbr", 0);
                snprintf(num_buf, sizeof(num_buf), "%u", cfg->qp_or_cq);
                av_opt_set(ctx->priv_data, "cq", num_buf, 0);
                ctx->bit_rate = 0;
                if (cfg->max_bitrate_kbps > 0) {
                    ctx->rc_max_rate = (int64_t)cfg->max_bitrate_kbps * 1000;
                    ctx->rc_buffer_size = (int)(ctx->rc_max_rate * 2);
                }
                break;
            case FF_RC_VBR:
                av_opt_set(ctx->priv_data, "rc", "vbr", 0);
                ctx->bit_rate = (int64_t)cfg->target_bitrate_kbps * 1000;
                ctx->rc_max_rate = (int64_t)cfg->max_bitrate_kbps * 1000;
                ctx->rc_buffer_size = (int)(ctx->rc_max_rate * 2);
                break;
            case FF_RC_CBR:
                av_opt_set(ctx->priv_data, "rc", "cbr", 0);
                ctx->bit_rate = (int64_t)cfg->target_bitrate_kbps * 1000;
                ctx->rc_max_rate = ctx->bit_rate;
                ctx->rc_buffer_size = (int)(ctx->bit_rate * 2);
                break;
        }
    } else if (is_amf) {
        av_opt_set(ctx->priv_data, "usage", "transcoding", 0);
        switch (cfg->rc_mode) {
            case FF_RC_CQP:
            case FF_RC_CQ_VBR:
                av_opt_set(ctx->priv_data, "rc", "cqp", 0);
                snprintf(num_buf, sizeof(num_buf), "%u", cfg->qp_or_cq);
                av_opt_set(ctx->priv_data, "qp_i", num_buf, 0);
                av_opt_set(ctx->priv_data, "qp_p", num_buf, 0);
                break;
            case FF_RC_VBR:
                av_opt_set(ctx->priv_data, "rc", "vbr_peak", 0);
                ctx->bit_rate = (int64_t)cfg->target_bitrate_kbps * 1000;
                ctx->rc_max_rate = (int64_t)cfg->max_bitrate_kbps * 1000;
                break;
            case FF_RC_CBR:
                av_opt_set(ctx->priv_data, "rc", "cbr", 0);
                ctx->bit_rate = (int64_t)cfg->target_bitrate_kbps * 1000;
                ctx->rc_max_rate = ctx->bit_rate;
                break;
        }
    } else if (is_qsv) {
        av_opt_set(ctx->priv_data, "forced_idr", "1", 0);
        switch (cfg->rc_mode) {
            case FF_RC_CQP:
            case FF_RC_CQ_VBR:
                ctx->global_quality = (int)cfg->qp_or_cq;
                break;
            case FF_RC_VBR:
                ctx->bit_rate = (int64_t)cfg->target_bitrate_kbps * 1000;
                ctx->rc_max_rate = (int64_t)cfg->max_bitrate_kbps * 1000;
                break;
            case FF_RC_CBR:
                ctx->bit_rate = (int64_t)cfg->target_bitrate_kbps * 1000;
                ctx->rc_max_rate = ctx->bit_rate;
                break;
        }
    } else {
        if (cfg->rc_mode == FF_RC_CBR || cfg->rc_mode == FF_RC_VBR) {
            ctx->bit_rate = (int64_t)cfg->target_bitrate_kbps * 1000;
        } else {
            ctx->bit_rate = 18000000;
        }
    }

    (void)err_buf;
    (void)err_buf_len;
    return 0;
}

static int init_hw_frames_ctx(
    FfHwDevice *dev,
    uint32_t width,
    uint32_t height,
    enum AVPixelFormat sw_fmt,
    AVBufferRef **out_frames_ref,
    char *err_buf,
    size_t err_buf_len
) {
    AVBufferRef *frames_ref = av_hwframe_ctx_alloc(dev->device_ref);
    if (!frames_ref) {
        write_err(err_buf, err_buf_len, "av_hwframe_ctx_alloc failed", 0);
        return AVERROR(ENOMEM);
    }

    AVHWFramesContext *frames_ctx = (AVHWFramesContext *)frames_ref->data;
    frames_ctx->format = AV_PIX_FMT_D3D11;
    frames_ctx->sw_format = sw_fmt;
    frames_ctx->width = (int)width;
    frames_ctx->height = (int)height;
    /* Keep initial_pool_size = 0 so D3D11VA uses ArraySize=1 surfaces (required by
     * D3D11_BIND_RENDER_TARGET for VideoProcessorOutputView / CopyResource) backed by FFmpeg's AVBufferPool. */
    frames_ctx->initial_pool_size = 0;

    AVD3D11VAFramesContext *d3d_frames = (AVD3D11VAFramesContext *)frames_ctx->hwctx;
    d3d_frames->BindFlags = (sw_fmt == AV_PIX_FMT_BGRA)
        ? (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE)
        : D3D11_BIND_RENDER_TARGET;

    int ret = av_hwframe_ctx_init(frames_ref);
    if (ret < 0) {
        write_err(err_buf, err_buf_len, "av_hwframe_ctx_init(D3D11) failed", ret);
        av_buffer_unref(&frames_ref);
        return ret;
    }

    *out_frames_ref = frames_ref;
    return 0;
}

static FfEncoder *open_encoder_with_sw_fmt(
    FfHwDevice *dev,
    const AVCodec *codec,
    const FfEncoderConfig *cfg,
    enum AVPixelFormat sw_fmt,
    char *err_buf,
    size_t err_buf_len
) {
    AVBufferRef *frames_ref = NULL;
    int ret = init_hw_frames_ctx(dev, cfg->width, cfg->height, sw_fmt, &frames_ref, err_buf, err_buf_len);
    if (ret < 0) {
        return NULL;
    }

    AVCodecContext *ctx = avcodec_alloc_context3(codec);
    if (!ctx) {
        write_err(err_buf, err_buf_len, "avcodec_alloc_context3 failed", 0);
        av_buffer_unref(&frames_ref);
        return NULL;
    }

    ctx->width = (int)cfg->width;
    ctx->height = (int)cfg->height;
    ctx->time_base = av_make_q(1, (int)cfg->fps);
    ctx->framerate = av_make_q((int)cfg->fps, 1);
    ctx->pix_fmt = AV_PIX_FMT_D3D11;
    ctx->sw_pix_fmt = sw_fmt;
    ctx->gop_size = (int)cfg->gop_size;
    ctx->max_b_frames = 0;
    ctx->color_primaries = AVCOL_PRI_BT709;
    ctx->color_trc = AVCOL_TRC_BT709;
    ctx->colorspace = AVCOL_SPC_BT709;
    ctx->color_range = AVCOL_RANGE_MPEG;
    ctx->flags |= AV_CODEC_FLAG_GLOBAL_HEADER;
    ctx->hw_device_ctx = av_buffer_ref(dev->device_ref);
    ctx->hw_frames_ctx = av_buffer_ref(frames_ref);

    configure_encoder_options(ctx, cfg, err_buf, err_buf_len);

    ret = avcodec_open2(ctx, codec, NULL);
    if (ret < 0) {
        char prefix[192];
        snprintf(prefix, sizeof(prefix), "avcodec_open2(%s) failed", cfg->encoder_name);
        write_err(err_buf, err_buf_len, prefix, ret);
        avcodec_free_context(&ctx);
        av_buffer_unref(&frames_ref);
        return NULL;
    }

    AVPacket *scratch = av_packet_alloc();
    if (!scratch) {
        write_err(err_buf, err_buf_len, "av_packet_alloc failed", 0);
        avcodec_free_context(&ctx);
        av_buffer_unref(&frames_ref);
        return NULL;
    }

    FfEncoder *enc = (FfEncoder *)calloc(1, sizeof(FfEncoder));
    if (!enc) {
        write_err(err_buf, err_buf_len, "out of memory allocating FfEncoder", 0);
        av_packet_free(&scratch);
        avcodec_free_context(&ctx);
        av_buffer_unref(&frames_ref);
        return NULL;
    }
    enc->codec_ctx = ctx;
    enc->hw_frames_ref = frames_ref;
    enc->scratch_pkt = scratch;
    enc->uses_bgra = (sw_fmt == AV_PIX_FMT_BGRA) ? 1 : 0;
    return enc;
}

FfEncoder *ff_encoder_open(
    FfHwDevice *dev,
    const FfEncoderConfig *cfg,
    char *err_buf,
    size_t err_buf_len
) {
    if (!dev || !dev->device_ref || !cfg || !cfg->encoder_name) {
        write_err(err_buf, err_buf_len, "Invalid arguments to ff_encoder_open", 0);
        return NULL;
    }

    const AVCodec *codec = avcodec_find_encoder_by_name(cfg->encoder_name);
    if (!codec) {
        char msg[160];
        snprintf(msg, sizeof(msg), "FFmpeg encoder '%s' not found", cfg->encoder_name);
        write_err(err_buf, err_buf_len, msg, 0);
        return NULL;
    }

    if (cfg->prefer_bgra_input) {
        char bgra_err[256] = {0};
        FfEncoder *bgra_enc = open_encoder_with_sw_fmt(
            dev, codec, cfg, AV_PIX_FMT_BGRA, bgra_err, sizeof(bgra_err));
        if (bgra_enc) {
            return bgra_enc;
        }
    }

    return open_encoder_with_sw_fmt(dev, codec, cfg, AV_PIX_FMT_NV12, err_buf, err_buf_len);
}

int32_t ff_encoder_uses_bgra_input(const FfEncoder *enc) {
    return (enc && enc->uses_bgra) ? 1 : 0;
}

void ff_encoder_destroy(FfEncoder *enc) {
    if (!enc) {
        return;
    }
    if (enc->scratch_pkt) {
        av_packet_free(&enc->scratch_pkt);
    }
    if (enc->codec_ctx) {
        avcodec_free_context(&enc->codec_ctx);
    }
    av_buffer_unref(&enc->hw_frames_ref);
    free(enc);
}

int32_t ff_probe_encoder(
    FfHwDevice *dev,
    const char *encoder_name,
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    int32_t *out_zero_copy_d3d11,
    char *err_buf,
    size_t err_buf_len
) {
    if (out_zero_copy_d3d11) {
        *out_zero_copy_d3d11 = 0;
    }
    FfEncoderConfig cfg;
    memset(&cfg, 0, sizeof(cfg));
    cfg.encoder_name = encoder_name;
    cfg.preset_name = "p4";
    cfg.width = width;
    cfg.height = height;
    cfg.fps = fps;
    cfg.gop_size = fps * 2;
    cfg.rc_mode = FF_RC_CQP;
    cfg.qp_or_cq = 23;

    int prev_log_level = av_log_get_level();
    av_log_set_level(AV_LOG_QUIET);
    FfEncoder *enc = ff_encoder_open(dev, &cfg, err_buf, err_buf_len);
    av_log_set_level(prev_log_level);
    if (enc) {
        ff_encoder_destroy(enc);
        if (out_zero_copy_d3d11) {
            *out_zero_copy_d3d11 = 1;
        }
        return 1;
    }
    return 0;
}

static FfHwFrame *acquire_frame_from_ref(
    AVBufferRef *hw_frames_ref,
    void **out_d3d11_texture2d,
    uint32_t *out_array_index,
    char *err_buf,
    size_t err_buf_len
) {
    if (!hw_frames_ref) {
        write_err(err_buf, err_buf_len, "Invalid hw_frames_ref in acquire_frame", 0);
        return NULL;
    }

    AVFrame *frame = av_frame_alloc();
    if (!frame) {
        write_err(err_buf, err_buf_len, "av_frame_alloc failed", 0);
        return NULL;
    }

    int ret = av_hwframe_get_buffer(hw_frames_ref, frame, 0);
    if (ret < 0) {
        write_err(err_buf, err_buf_len, "av_hwframe_get_buffer failed", ret);
        av_frame_free(&frame);
        return NULL;
    }

    frame->color_primaries = AVCOL_PRI_BT709;
    frame->color_trc = AVCOL_TRC_BT709;
    frame->colorspace = AVCOL_SPC_BT709;
    frame->color_range = AVCOL_RANGE_MPEG;

    FfHwFrame *wrapped = (FfHwFrame *)calloc(1, sizeof(FfHwFrame));
    if (!wrapped) {
        write_err(err_buf, err_buf_len, "out of memory allocating FfHwFrame", 0);
        av_frame_free(&frame);
        return NULL;
    }
    wrapped->frame = frame;

    if (out_d3d11_texture2d) {
        *out_d3d11_texture2d = (void *)frame->data[0];
    }
    if (out_array_index) {
        *out_array_index = (uint32_t)(intptr_t)frame->data[1];
    }
    return wrapped;
}

FfHwFramePool *ff_encoder_create_frame_pool(
    const FfEncoder *enc,
    char *err_buf,
    size_t err_buf_len
) {
    if (!enc || !enc->hw_frames_ref) {
        write_err(err_buf, err_buf_len, "Invalid encoder in ff_encoder_create_frame_pool", 0);
        return NULL;
    }
    AVBufferRef *ref = av_buffer_ref(enc->hw_frames_ref);
    if (!ref) {
        write_err(err_buf, err_buf_len, "av_buffer_ref failed for frame pool", 0);
        return NULL;
    }
    FfHwFramePool *pool = (FfHwFramePool *)calloc(1, sizeof(FfHwFramePool));
    if (!pool) {
        av_buffer_unref(&ref);
        write_err(err_buf, err_buf_len, "out of memory allocating FfHwFramePool", 0);
        return NULL;
    }
    pool->hw_frames_ref = ref;
    return pool;
}

void ff_frame_pool_destroy(FfHwFramePool *pool) {
    if (!pool) {
        return;
    }
    av_buffer_unref(&pool->hw_frames_ref);
    free(pool);
}

FfHwFrame *ff_frame_pool_acquire_frame(
    FfHwFramePool *pool,
    void **out_d3d11_texture2d,
    uint32_t *out_array_index,
    char *err_buf,
    size_t err_buf_len
) {
    if (!pool) {
        write_err(err_buf, err_buf_len, "Invalid pool in ff_frame_pool_acquire_frame", 0);
        return NULL;
    }
    return acquire_frame_from_ref(
        pool->hw_frames_ref,
        out_d3d11_texture2d,
        out_array_index,
        err_buf,
        err_buf_len
    );
}

FfHwFrame *ff_encoder_acquire_frame(
    FfEncoder *enc,
    void **out_d3d11_texture2d,
    uint32_t *out_array_index,
    char *err_buf,
    size_t err_buf_len
) {
    if (!enc) {
        write_err(err_buf, err_buf_len, "Invalid encoder in ff_encoder_acquire_frame", 0);
        return NULL;
    }
    return acquire_frame_from_ref(
        enc->hw_frames_ref,
        out_d3d11_texture2d,
        out_array_index,
        err_buf,
        err_buf_len
    );
}

void ff_hw_frame_discard(FfHwFrame *frame) {
    if (!frame) {
        return;
    }
    if (frame->frame) {
        av_frame_free(&frame->frame);
    }
    free(frame);
}

static int drain_codec_packets(
    AVCodecContext *codec_ctx,
    AVPacket *scratch_pkt,
    FfPacketCallback callback,
    void *user_data,
    char *err_buf,
    size_t err_buf_len
) {
    while (1) {
        int ret = avcodec_receive_packet(codec_ctx, scratch_pkt);
        if (ret == AVERROR(EAGAIN) || ret == AVERROR_EOF) {
            return 0;
        }
        if (ret < 0) {
            write_err(err_buf, err_buf_len, "avcodec_receive_packet failed", ret);
            return ret;
        }

        if (callback) {
            AVPacket *owned = av_packet_alloc();
            if (!owned) {
                av_packet_unref(scratch_pkt);
                write_err(err_buf, err_buf_len, "av_packet_alloc failed", 0);
                return AVERROR(ENOMEM);
            }
            av_packet_move_ref(owned, scratch_pkt);

            FfPacket *pkt_wrap = (FfPacket *)calloc(1, sizeof(FfPacket));
            if (!pkt_wrap) {
                av_packet_free(&owned);
                write_err(err_buf, err_buf_len, "out of memory allocating FfPacket", 0);
                return AVERROR(ENOMEM);
            }
            pkt_wrap->pkt = owned;

            FfPacketMeta meta;
            meta.pts = owned->pts;
            meta.dts = owned->dts;
            meta.duration = owned->duration;
            meta.is_keyframe = (owned->flags & AV_PKT_FLAG_KEY) ? 1 : 0;
            meta.size_bytes = owned->size;

            callback(pkt_wrap, &meta, user_data);
        } else {
            av_packet_unref(scratch_pkt);
        }
    }
}

int32_t ff_encoder_encode_frame(
    FfEncoder *enc,
    FfHwFrame *frame,
    int64_t pts,
    int32_t force_keyframe,
    FfPacketCallback callback,
    void *user_data,
    char *err_buf,
    size_t err_buf_len
) {
    if (!enc || !frame || !frame->frame) {
        write_err(err_buf, err_buf_len, "Invalid arguments to ff_encoder_encode_frame", 0);
        return -1;
    }

    AVFrame *avf = frame->frame;
    avf->pts = pts;
    if (force_keyframe) {
        avf->pict_type = AV_PICTURE_TYPE_I;
        avf->flags |= AV_FRAME_FLAG_KEY;
    } else {
        avf->pict_type = AV_PICTURE_TYPE_NONE;
        avf->flags &= ~AV_FRAME_FLAG_KEY;
    }

    int ret = avcodec_send_frame(enc->codec_ctx, avf);
    av_frame_free(&frame->frame);
    free(frame);

    if (ret < 0) {
        write_err(err_buf, err_buf_len, "avcodec_send_frame failed", ret);
        return ret;
    }

    return drain_codec_packets(enc->codec_ctx, enc->scratch_pkt, callback, user_data, err_buf, err_buf_len);
}

int32_t ff_encoder_flush(
    FfEncoder *enc,
    FfPacketCallback callback,
    void *user_data,
    char *err_buf,
    size_t err_buf_len
) {
    if (!enc || !enc->codec_ctx) {
        return 0;
    }
    int ret = avcodec_send_frame(enc->codec_ctx, NULL);
    if (ret < 0 && ret != AVERROR_EOF) {
        write_err(err_buf, err_buf_len, "avcodec_send_frame(flush) failed", ret);
        return ret;
    }
    return drain_codec_packets(enc->codec_ctx, enc->scratch_pkt, callback, user_data, err_buf, err_buf_len);
}

/* ==================== AAC AUDIO ENCODER ==================== */

FfAudioEncoder *ff_audio_encoder_open(
    uint32_t sample_rate,
    uint32_t channels,
    uint32_t bitrate_bps,
    char *err_buf,
    size_t err_buf_len
) {
    if (sample_rate == 0 || (channels != 1 && channels != 2)) {
        write_err(err_buf, err_buf_len, "Invalid sample_rate or channels in ff_audio_encoder_open", 0);
        return NULL;
    }

    const AVCodec *codec = avcodec_find_encoder_by_name("aac");
    if (!codec) {
        codec = avcodec_find_encoder(AV_CODEC_ID_AAC);
    }
    if (!codec) {
        write_err(err_buf, err_buf_len, "Built-in AAC encoder not found", 0);
        return NULL;
    }

    AVCodecContext *ctx = avcodec_alloc_context3(codec);
    if (!ctx) {
        write_err(err_buf, err_buf_len, "avcodec_alloc_context3(aac) failed", 0);
        return NULL;
    }

    ctx->sample_fmt = AV_SAMPLE_FMT_FLTP;
    ctx->sample_rate = (int)sample_rate;
    ctx->bit_rate = (int64_t)bitrate_bps;
    ctx->time_base = av_make_q(1, (int)sample_rate);
    ctx->flags |= AV_CODEC_FLAG_GLOBAL_HEADER;
    av_channel_layout_default(&ctx->ch_layout, (int)channels);

    int ret = avcodec_open2(ctx, codec, NULL);
    if (ret < 0) {
        write_err(err_buf, err_buf_len, "avcodec_open2(aac) failed", ret);
        avcodec_free_context(&ctx);
        return NULL;
    }

    AVFrame *frame = av_frame_alloc();
    AVPacket *scratch = av_packet_alloc();
    if (!frame || !scratch) {
        write_err(err_buf, err_buf_len, "Failed to allocate audio frame/packet", 0);
        if (frame) av_frame_free(&frame);
        if (scratch) av_packet_free(&scratch);
        avcodec_free_context(&ctx);
        return NULL;
    }

    frame->format = ctx->sample_fmt;
    frame->sample_rate = ctx->sample_rate;
    frame->nb_samples = ctx->frame_size > 0 ? ctx->frame_size : 1024;
    av_channel_layout_copy(&frame->ch_layout, &ctx->ch_layout);
    ret = av_frame_get_buffer(frame, 0);
    if (ret < 0) {
        write_err(err_buf, err_buf_len, "av_frame_get_buffer(audio) failed", ret);
        av_frame_free(&frame);
        av_packet_free(&scratch);
        avcodec_free_context(&ctx);
        return NULL;
    }

    FfAudioEncoder *enc = (FfAudioEncoder *)calloc(1, sizeof(FfAudioEncoder));
    if (!enc) {
        write_err(err_buf, err_buf_len, "out of memory allocating FfAudioEncoder", 0);
        av_frame_free(&frame);
        av_packet_free(&scratch);
        avcodec_free_context(&ctx);
        return NULL;
    }
    enc->codec_ctx = ctx;
    enc->scratch_frame = frame;
    enc->scratch_pkt = scratch;
    enc->channels = channels;
    enc->sample_rate = sample_rate;
    return enc;
}

uint32_t ff_audio_encoder_frame_size(const FfAudioEncoder *enc) {
    if (!enc || !enc->codec_ctx) {
        return 1024;
    }
    return enc->codec_ctx->frame_size > 0 ? (uint32_t)enc->codec_ctx->frame_size : 1024;
}

uint32_t ff_audio_encoder_sample_rate(const FfAudioEncoder *enc) {
    return enc ? enc->sample_rate : 48000;
}

void ff_audio_encoder_destroy(FfAudioEncoder *enc) {
    if (!enc) {
        return;
    }
    if (enc->scratch_frame) {
        av_frame_free(&enc->scratch_frame);
    }
    if (enc->scratch_pkt) {
        av_packet_free(&enc->scratch_pkt);
    }
    if (enc->codec_ctx) {
        avcodec_free_context(&enc->codec_ctx);
    }
    free(enc);
}

int32_t ff_audio_encoder_encode_f32(
    FfAudioEncoder *enc,
    const float *interleaved_f32,
    uint32_t num_frames,
    int64_t pts_samples,
    FfPacketCallback callback,
    void *user_data,
    char *err_buf,
    size_t err_buf_len
) {
    if (!enc || !enc->codec_ctx || !interleaved_f32 || num_frames == 0) {
        write_err(err_buf, err_buf_len, "Invalid arguments to ff_audio_encoder_encode_f32", 0);
        return -1;
    }

    uint32_t expected = ff_audio_encoder_frame_size(enc);
    if (num_frames != expected) {
        char msg[128];
        snprintf(msg, sizeof(msg), "AAC frame size mismatch: got %u, expected %u", num_frames, expected);
        write_err(err_buf, err_buf_len, msg, 0);
        return -1;
    }

    int ret = av_frame_make_writable(enc->scratch_frame);
    if (ret < 0) {
        write_err(err_buf, err_buf_len, "av_frame_make_writable(audio) failed", ret);
        return ret;
    }

    enc->scratch_frame->nb_samples = (int)num_frames;
    enc->scratch_frame->pts = pts_samples;

    if (enc->channels == 2) {
        float *left = (float *)enc->scratch_frame->data[0];
        float *right = (float *)enc->scratch_frame->data[1];
        for (uint32_t i = 0; i < num_frames; ++i) {
            left[i] = interleaved_f32[i * 2];
            right[i] = interleaved_f32[i * 2 + 1];
        }
    } else {
        float *mono = (float *)enc->scratch_frame->data[0];
        memcpy(mono, interleaved_f32, num_frames * sizeof(float));
    }

    ret = avcodec_send_frame(enc->codec_ctx, enc->scratch_frame);
    if (ret < 0) {
        write_err(err_buf, err_buf_len, "avcodec_send_frame(audio) failed", ret);
        return ret;
    }

    return drain_codec_packets(enc->codec_ctx, enc->scratch_pkt, callback, user_data, err_buf, err_buf_len);
}

int32_t ff_audio_encoder_flush(
    FfAudioEncoder *enc,
    FfPacketCallback callback,
    void *user_data,
    char *err_buf,
    size_t err_buf_len
) {
    if (!enc || !enc->codec_ctx) {
        return 0;
    }
    int ret = avcodec_send_frame(enc->codec_ctx, NULL);
    if (ret < 0 && ret != AVERROR_EOF) {
        write_err(err_buf, err_buf_len, "avcodec_send_frame(audio flush) failed", ret);
        return ret;
    }
    return drain_codec_packets(enc->codec_ctx, enc->scratch_pkt, callback, user_data, err_buf, err_buf_len);
}

/* ==================== PACKET CLONE / FREE ==================== */

FfPacket *ff_packet_clone(const FfPacket *pkt) {
    if (!pkt || !pkt->pkt) {
        return NULL;
    }
    AVPacket *cloned = av_packet_clone(pkt->pkt);
    if (!cloned) {
        return NULL;
    }
    FfPacket *wrap = (FfPacket *)calloc(1, sizeof(FfPacket));
    if (!wrap) {
        av_packet_free(&cloned);
        return NULL;
    }
    wrap->pkt = cloned;
    return wrap;
}

void ff_packet_free(FfPacket *pkt) {
    if (!pkt) {
        return;
    }
    if (pkt->pkt) {
        av_packet_free(&pkt->pkt);
    }
    free(pkt);
}

/* ==================== MULTI-TRACK MUXER ==================== */

void ff_muxer_template_destroy(FfMuxerTemplate *tmpl) {
    if (!tmpl) {
        return;
    }
    if (tmpl->video_par) {
        avcodec_parameters_free(&tmpl->video_par);
    }
    for (uint32_t i = 0; i < FF_MAX_AUDIO_TRACKS; ++i) {
        if (tmpl->audio_pars[i]) {
            avcodec_parameters_free(&tmpl->audio_pars[i]);
        }
    }
    free(tmpl);
}

FfMuxerTemplate *ff_muxer_template_create(
    const FfEncoder *enc,
    const FfAudioEncoder *const *audio_encs,
    const char *const *audio_track_titles,
    uint32_t num_audio_tracks,
    char *err_buf,
    size_t err_buf_len
) {
    if (!enc || !enc->codec_ctx) {
        write_err(err_buf, err_buf_len, "Invalid video encoder in ff_muxer_template_create", 0);
        return NULL;
    }
    if (num_audio_tracks > FF_MAX_AUDIO_TRACKS) {
        write_err(err_buf, err_buf_len, "Too many audio tracks requested", 0);
        return NULL;
    }

    FfMuxerTemplate *tmpl = (FfMuxerTemplate *)calloc(1, sizeof(FfMuxerTemplate));
    if (!tmpl) {
        write_err(err_buf, err_buf_len, "out of memory allocating FfMuxerTemplate", 0);
        return NULL;
    }

    tmpl->video_par = avcodec_parameters_alloc();
    if (!tmpl->video_par) {
        write_err(err_buf, err_buf_len, "avcodec_parameters_alloc(video) failed", 0);
        ff_muxer_template_destroy(tmpl);
        return NULL;
    }
    int ret = avcodec_parameters_from_context(tmpl->video_par, enc->codec_ctx);
    if (ret < 0) {
        write_err(err_buf, err_buf_len, "avcodec_parameters_from_context(video) failed", ret);
        ff_muxer_template_destroy(tmpl);
        return NULL;
    }
    tmpl->video_enc_tb = enc->codec_ctx->time_base;
    tmpl->video_framerate = enc->codec_ctx->framerate;
    tmpl->num_audio_streams = num_audio_tracks;

    for (uint32_t i = 0; i < num_audio_tracks; ++i) {
        const FfAudioEncoder *aenc = audio_encs ? audio_encs[i] : NULL;
        if (!aenc || !aenc->codec_ctx) {
            write_err(err_buf, err_buf_len, "Null audio encoder passed to ff_muxer_template_create", 0);
            ff_muxer_template_destroy(tmpl);
            return NULL;
        }
        tmpl->audio_pars[i] = avcodec_parameters_alloc();
        if (!tmpl->audio_pars[i]) {
            write_err(err_buf, err_buf_len, "avcodec_parameters_alloc(audio) failed", 0);
            ff_muxer_template_destroy(tmpl);
            return NULL;
        }
        ret = avcodec_parameters_from_context(tmpl->audio_pars[i], aenc->codec_ctx);
        if (ret < 0) {
            write_err(err_buf, err_buf_len, "avcodec_parameters_from_context(audio) failed", ret);
            ff_muxer_template_destroy(tmpl);
            return NULL;
        }
        tmpl->audio_enc_tb[i] = aenc->codec_ctx->time_base;
        if (audio_track_titles && audio_track_titles[i] && audio_track_titles[i][0] != '\0') {
            snprintf(tmpl->audio_titles[i], sizeof(tmpl->audio_titles[i]), "%s", audio_track_titles[i]);
        }
    }

    return tmpl;
}

FfMuxer *ff_muxer_open_from_template(
    const char *output_path_utf8,
    const char *format_name,
    const FfMuxerTemplate *tmpl,
    char *err_buf,
    size_t err_buf_len
) {
    if (!output_path_utf8 || !format_name || !tmpl || !tmpl->video_par) {
        write_err(err_buf, err_buf_len, "Invalid arguments to ff_muxer_open_from_template", 0);
        return NULL;
    }

    AVFormatContext *fmt_ctx = NULL;
    int ret = avformat_alloc_output_context2(&fmt_ctx, NULL, format_name, output_path_utf8);
    if (ret < 0 || !fmt_ctx) {
        write_err(err_buf, err_buf_len, "avformat_alloc_output_context2 failed", ret);
        return NULL;
    }

    AVStream *video_stream = avformat_new_stream(fmt_ctx, NULL);
    if (!video_stream) {
        write_err(err_buf, err_buf_len, "avformat_new_stream(video) failed", 0);
        avformat_free_context(fmt_ctx);
        return NULL;
    }

    ret = avcodec_parameters_copy(video_stream->codecpar, tmpl->video_par);
    if (ret < 0) {
        write_err(err_buf, err_buf_len, "avcodec_parameters_copy(video) failed", ret);
        avformat_free_context(fmt_ctx);
        return NULL;
    }
    if (strcmp(format_name, "mp4") == 0 && video_stream->codecpar->codec_id == AV_CODEC_ID_HEVC) {
        video_stream->codecpar->codec_tag = MKTAG('h', 'v', 'c', '1');
    } else {
        video_stream->codecpar->codec_tag = 0;
    }
    video_stream->time_base = tmpl->video_enc_tb;
    video_stream->avg_frame_rate = tmpl->video_framerate;
    video_stream->r_frame_rate = tmpl->video_framerate;

    FfMuxer *muxer = (FfMuxer *)calloc(1, sizeof(FfMuxer));
    if (!muxer) {
        write_err(err_buf, err_buf_len, "out of memory allocating FfMuxer", 0);
        avformat_free_context(fmt_ctx);
        return NULL;
    }
    muxer->fmt_ctx = fmt_ctx;
    muxer->video_stream = video_stream;
    muxer->video_enc_tb = tmpl->video_enc_tb;
    muxer->num_audio_streams = tmpl->num_audio_streams;

    for (uint32_t i = 0; i < tmpl->num_audio_streams; ++i) {
        if (!tmpl->audio_pars[i]) {
            write_err(err_buf, err_buf_len, "Null audio params in FfMuxerTemplate", 0);
            avformat_free_context(fmt_ctx);
            free(muxer);
            return NULL;
        }
        AVStream *astream = avformat_new_stream(fmt_ctx, NULL);
        if (!astream) {
            write_err(err_buf, err_buf_len, "avformat_new_stream(audio) failed", 0);
            avformat_free_context(fmt_ctx);
            free(muxer);
            return NULL;
        }
        ret = avcodec_parameters_copy(astream->codecpar, tmpl->audio_pars[i]);
        if (ret < 0) {
            write_err(err_buf, err_buf_len, "avcodec_parameters_copy(audio) failed", ret);
            avformat_free_context(fmt_ctx);
            free(muxer);
            return NULL;
        }
        astream->codecpar->codec_tag = 0;
        astream->time_base = tmpl->audio_enc_tb[i];
        if (i == 0) {
            astream->disposition |= AV_DISPOSITION_DEFAULT;
        } else {
            astream->disposition = 0;
        }
        if (tmpl->audio_titles[i][0] != '\0') {
            av_dict_set(&astream->metadata, "title", tmpl->audio_titles[i], 0);
            av_dict_set(&astream->metadata, "handler_name", tmpl->audio_titles[i], 0);
        }
        muxer->audio_streams[i] = astream;
        muxer->audio_enc_tb[i] = tmpl->audio_enc_tb[i];
    }

    if (!(fmt_ctx->oformat->flags & AVFMT_NOFILE)) {
        ret = avio_open(&fmt_ctx->pb, output_path_utf8, AVIO_FLAG_WRITE);
        if (ret < 0) {
            write_err(err_buf, err_buf_len, "avio_open failed", ret);
            avformat_free_context(fmt_ctx);
            free(muxer);
            return NULL;
        }
    }

    AVDictionary *mux_opts = NULL;
    if (strcmp(format_name, "matroska") == 0) {
        av_dict_set(&mux_opts, "cluster_time_limit", "2000", 0);
    } else if (strcmp(format_name, "mp4") == 0) {
        av_dict_set(&mux_opts, "movflags", "+faststart", 0);
    }

    ret = avformat_write_header(fmt_ctx, &mux_opts);
    av_dict_free(&mux_opts);
    if (ret < 0) {
        write_err(err_buf, err_buf_len, "avformat_write_header failed", ret);
        if (!(fmt_ctx->oformat->flags & AVFMT_NOFILE)) {
            avio_closep(&fmt_ctx->pb);
        }
        avformat_free_context(fmt_ctx);
        free(muxer);
        return NULL;
    }

    AVPacket *scratch = av_packet_alloc();
    if (!scratch) {
        write_err(err_buf, err_buf_len, "av_packet_alloc failed in muxer", 0);
        av_write_trailer(fmt_ctx);
        if (!(fmt_ctx->oformat->flags & AVFMT_NOFILE)) {
            avio_closep(&fmt_ctx->pb);
        }
        avformat_free_context(fmt_ctx);
        free(muxer);
        return NULL;
    }

    muxer->scratch_pkt = scratch;
    muxer->header_written = 1;
    return muxer;
}

FfMuxer *ff_muxer_open_multi(
    const char *output_path_utf8,
    const char *format_name,
    const FfEncoder *enc,
    const FfAudioEncoder *const *audio_encs,
    const char *const *audio_track_titles,
    uint32_t num_audio_tracks,
    char *err_buf,
    size_t err_buf_len
) {
    if (!output_path_utf8 || !format_name || !enc || !enc->codec_ctx) {
        write_err(err_buf, err_buf_len, "Invalid arguments to ff_muxer_open_multi", 0);
        return NULL;
    }
    FfMuxerTemplate *tmpl = ff_muxer_template_create(
        enc,
        audio_encs,
        audio_track_titles,
        num_audio_tracks,
        err_buf,
        err_buf_len
    );
    if (!tmpl) {
        return NULL;
    }
    FfMuxer *muxer = ff_muxer_open_from_template(
        output_path_utf8,
        format_name,
        tmpl,
        err_buf,
        err_buf_len
    );
    ff_muxer_template_destroy(tmpl);
    return muxer;
}

FfMuxer *ff_muxer_open(
    const char *output_path_utf8,
    const char *format_name,
    const FfEncoder *enc,
    char *err_buf,
    size_t err_buf_len
) {
    return ff_muxer_open_multi(
        output_path_utf8,
        format_name,
        enc,
        NULL,
        NULL,
        0,
        err_buf,
        err_buf_len
    );
}

int32_t ff_muxer_write_video_packet(
    FfMuxer *muxer,
    const FfPacket *pkt,
    int64_t pts_offset,
    char *err_buf,
    size_t err_buf_len
) {
    if (!muxer || !muxer->fmt_ctx || !pkt || !pkt->pkt) {
        write_err(err_buf, err_buf_len, "Invalid arguments to ff_muxer_write_video_packet", 0);
        return -1;
    }

    int ret = av_packet_ref(muxer->scratch_pkt, pkt->pkt);
    if (ret < 0) {
        write_err(err_buf, err_buf_len, "av_packet_ref failed", ret);
        return ret;
    }

    AVPacket *out = muxer->scratch_pkt;
    if (out->pts != AV_NOPTS_VALUE) {
        out->pts -= pts_offset;
        if (out->pts < 0) {
            out->pts = 0;
        }
    }
    if (out->dts != AV_NOPTS_VALUE) {
        out->dts -= pts_offset;
        if (out->dts < 0) {
            out->dts = 0;
        }
    }
    if (out->duration <= 0) {
        out->duration = 1;
    }

    av_packet_rescale_ts(out, muxer->video_enc_tb, muxer->video_stream->time_base);
    if (out->dts != AV_NOPTS_VALUE) {
        if (muxer->has_video_dts && out->dts <= muxer->last_video_dts) {
            out->dts = muxer->last_video_dts + 1;
        }
        if (out->pts != AV_NOPTS_VALUE && out->pts < out->dts) {
            out->pts = out->dts;
        }
        muxer->last_video_dts = out->dts;
        muxer->has_video_dts = 1;
    }
    out->stream_index = muxer->video_stream->index;

    ret = av_interleaved_write_frame(muxer->fmt_ctx, out);
    av_packet_unref(out);
    if (ret < 0) {
        write_err(err_buf, err_buf_len, "av_interleaved_write_frame(video) failed", ret);
        return ret;
    }
    return 0;
}

int32_t ff_muxer_write_audio_packet(
    FfMuxer *muxer,
    uint32_t audio_track_index,
    const FfPacket *pkt,
    int64_t pts_offset_samples,
    char *err_buf,
    size_t err_buf_len
) {
    if (!muxer || !muxer->fmt_ctx || !pkt || !pkt->pkt || audio_track_index >= muxer->num_audio_streams) {
        write_err(err_buf, err_buf_len, "Invalid arguments to ff_muxer_write_audio_packet", 0);
        return -1;
    }

    int ret = av_packet_ref(muxer->scratch_pkt, pkt->pkt);
    if (ret < 0) {
        write_err(err_buf, err_buf_len, "av_packet_ref(audio) failed", ret);
        return ret;
    }

    AVStream *stream = muxer->audio_streams[audio_track_index];
    AVPacket *out = muxer->scratch_pkt;
    int64_t min_priming = -(int64_t)(stream->codecpar->initial_padding > 0 ? stream->codecpar->initial_padding : 1024);
    /* Preserve negative AAC encoder priming PTS (e.g. -1024 samples) so Matroska CodecDelay and MP4
     * edit lists align the first real decoded audio sample to exact 0.000s with zero +21.3ms shift. */
    if (out->pts != AV_NOPTS_VALUE) {
        out->pts -= pts_offset_samples;
        if (out->pts < min_priming) {
            out->pts = min_priming;
        }
    }
    if (out->dts != AV_NOPTS_VALUE) {
        out->dts -= pts_offset_samples;
        if (out->dts < min_priming) {
            out->dts = min_priming;
        }
    }

    av_packet_rescale_ts(out, muxer->audio_enc_tb[audio_track_index], stream->time_base);
    if (out->dts != AV_NOPTS_VALUE) {
        if (muxer->has_audio_dts[audio_track_index] && out->dts <= muxer->last_audio_dts[audio_track_index]) {
            out->dts = muxer->last_audio_dts[audio_track_index] + 1;
        }
        if (out->pts != AV_NOPTS_VALUE && out->pts < out->dts) {
            out->pts = out->dts;
        }
        muxer->last_audio_dts[audio_track_index] = out->dts;
        muxer->has_audio_dts[audio_track_index] = 1;
    }
    out->stream_index = stream->index;

    ret = av_interleaved_write_frame(muxer->fmt_ctx, out);
    av_packet_unref(out);
    if (ret < 0) {
        write_err(err_buf, err_buf_len, "av_interleaved_write_frame(audio) failed", ret);
        return ret;
    }
    return 0;
}

int32_t ff_muxer_close(
    FfMuxer *muxer,
    char *err_buf,
    size_t err_buf_len
) {
    if (!muxer) {
        return 0;
    }
    int ret = 0;
    if (muxer->fmt_ctx) {
        if (muxer->header_written) {
            ret = av_write_trailer(muxer->fmt_ctx);
            if (ret < 0) {
                write_err(err_buf, err_buf_len, "av_write_trailer failed", ret);
            }
        }
        if (!(muxer->fmt_ctx->oformat->flags & AVFMT_NOFILE)) {
            int close_ret = avio_closep(&muxer->fmt_ctx->pb);
            if (ret == 0 && close_ret < 0) {
                ret = close_ret;
                write_err(err_buf, err_buf_len, "avio_closep failed", close_ret);
            }
        }
        avformat_free_context(muxer->fmt_ctx);
    }
    if (muxer->scratch_pkt) {
        av_packet_free(&muxer->scratch_pkt);
    }
    free(muxer);
    return ret;
}
