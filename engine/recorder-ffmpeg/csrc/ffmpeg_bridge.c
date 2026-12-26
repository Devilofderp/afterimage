#include "ffmpeg_bridge.h"

#include <d3d11.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/avutil.h>
#include <libavutil/dict.h>
#include <libavutil/error.h>
#include <libavutil/frame.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_d3d11va.h>
#include <libavutil/log.h>
#include <libavutil/opt.h>
#include <libavutil/pixfmt.h>
#include <libavutil/rational.h>

struct FfHwDevice {
    AVBufferRef *device_ref;
};

struct FfEncoder {
    AVCodecContext *codec_ctx;
    AVBufferRef *hw_frames_ref;
    AVPacket *scratch_pkt;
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
    AVRational enc_time_base;
    AVPacket *scratch_pkt;
    int header_written;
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
        if (cfg->preset_name && cfg->preset_name[0] != '\0') {
            av_opt_set(ctx->priv_data, "preset", cfg->preset_name, 0);
        }
        av_opt_set(ctx->priv_data, "tune", "hq", 0);
        av_opt_set(ctx->priv_data, "forced-idr", "1", 0);
        av_opt_set(ctx->priv_data, "zerolatency", "1", 0);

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
                    ctx->rc_buffer_size = (int)(ctx->rc_max_rate);
                }
                break;
            case FF_RC_VBR:
                av_opt_set(ctx->priv_data, "rc", "vbr", 0);
                ctx->bit_rate = (int64_t)cfg->target_bitrate_kbps * 1000;
                ctx->rc_max_rate = (int64_t)cfg->max_bitrate_kbps * 1000;
                ctx->rc_buffer_size = (int)(ctx->rc_max_rate);
                break;
            case FF_RC_CBR:
                av_opt_set(ctx->priv_data, "rc", "cbr", 0);
                ctx->bit_rate = (int64_t)cfg->target_bitrate_kbps * 1000;
                ctx->rc_max_rate = ctx->bit_rate;
                ctx->rc_buffer_size = (int)(ctx->bit_rate);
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
        /* MediaFoundation or other generic hardware encoders */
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
    frames_ctx->sw_format = AV_PIX_FMT_NV12;
    frames_ctx->width = (int)width;
    frames_ctx->height = (int)height;
    /* Individual non-array D3D11 textures (index=0) for universal VideoProcessorOutputView + NVENC compatibility */
    frames_ctx->initial_pool_size = 0;

    AVD3D11VAFramesContext *d3d_frames = (AVD3D11VAFramesContext *)frames_ctx->hwctx;
    d3d_frames->BindFlags = D3D11_BIND_RENDER_TARGET;

    int ret = av_hwframe_ctx_init(frames_ref);
    if (ret < 0) {
        write_err(err_buf, err_buf_len, "av_hwframe_ctx_init(D3D11/NV12) failed", ret);
        av_buffer_unref(&frames_ref);
        return ret;
    }

    *out_frames_ref = frames_ref;
    return 0;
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

    AVBufferRef *frames_ref = NULL;
    int ret = init_hw_frames_ctx(dev, cfg->width, cfg->height, &frames_ref, err_buf, err_buf_len);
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
    ctx->sw_pix_fmt = AV_PIX_FMT_NV12;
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
    return enc;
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

FfHwFrame *ff_encoder_acquire_frame(
    FfEncoder *enc,
    void **out_d3d11_texture2d,
    uint32_t *out_array_index,
    char *err_buf,
    size_t err_buf_len
) {
    if (!enc || !enc->hw_frames_ref) {
        write_err(err_buf, err_buf_len, "Invalid encoder in ff_encoder_acquire_frame", 0);
        return NULL;
    }

    AVFrame *frame = av_frame_alloc();
    if (!frame) {
        write_err(err_buf, err_buf_len, "av_frame_alloc failed", 0);
        return NULL;
    }

    int ret = av_hwframe_get_buffer(enc->hw_frames_ref, frame, 0);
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

void ff_hw_frame_discard(FfHwFrame *frame) {
    if (!frame) {
        return;
    }
    if (frame->frame) {
        av_frame_free(&frame->frame);
    }
    free(frame);
}

static int drain_packets(
    FfEncoder *enc,
    FfPacketCallback callback,
    void *user_data,
    char *err_buf,
    size_t err_buf_len
) {
    while (1) {
        int ret = avcodec_receive_packet(enc->codec_ctx, enc->scratch_pkt);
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
                av_packet_unref(enc->scratch_pkt);
                write_err(err_buf, err_buf_len, "av_packet_alloc failed", 0);
                return AVERROR(ENOMEM);
            }
            av_packet_move_ref(owned, enc->scratch_pkt);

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
            av_packet_unref(enc->scratch_pkt);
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

    return drain_packets(enc, callback, user_data, err_buf, err_buf_len);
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
    return drain_packets(enc, callback, user_data, err_buf, err_buf_len);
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

FfMuxer *ff_muxer_open(
    const char *output_path_utf8,
    const char *format_name,
    const FfEncoder *enc,
    char *err_buf,
    size_t err_buf_len
) {
    if (!output_path_utf8 || !format_name || !enc || !enc->codec_ctx) {
        write_err(err_buf, err_buf_len, "Invalid arguments to ff_muxer_open", 0);
        return NULL;
    }

    AVFormatContext *fmt_ctx = NULL;
    int ret = avformat_alloc_output_context2(&fmt_ctx, NULL, format_name, output_path_utf8);
    if (ret < 0 || !fmt_ctx) {
        write_err(err_buf, err_buf_len, "avformat_alloc_output_context2 failed", ret);
        return NULL;
    }

    AVStream *stream = avformat_new_stream(fmt_ctx, NULL);
    if (!stream) {
        write_err(err_buf, err_buf_len, "avformat_new_stream failed", 0);
        avformat_free_context(fmt_ctx);
        return NULL;
    }

    ret = avcodec_parameters_from_context(stream->codecpar, enc->codec_ctx);
    if (ret < 0) {
        write_err(err_buf, err_buf_len, "avcodec_parameters_from_context failed", ret);
        avformat_free_context(fmt_ctx);
        return NULL;
    }
    stream->codecpar->codec_tag = 0;
    stream->time_base = enc->codec_ctx->time_base;
    stream->avg_frame_rate = enc->codec_ctx->framerate;
    stream->r_frame_rate = enc->codec_ctx->framerate;

    if (!(fmt_ctx->oformat->flags & AVFMT_NOFILE)) {
        ret = avio_open(&fmt_ctx->pb, output_path_utf8, AVIO_FLAG_WRITE);
        if (ret < 0) {
            write_err(err_buf, err_buf_len, "avio_open failed", ret);
            avformat_free_context(fmt_ctx);
            return NULL;
        }
    }

    AVDictionary *mux_opts = NULL;
    if (strcmp(format_name, "matroska") == 0) {
        /* Write clusters every 2 seconds so unexpected power loss loses minimal footage. */
        av_dict_set(&mux_opts, "cluster_time_limit", "2000", 0);
    }

    ret = avformat_write_header(fmt_ctx, &mux_opts);
    av_dict_free(&mux_opts);
    if (ret < 0) {
        write_err(err_buf, err_buf_len, "avformat_write_header failed", ret);
        if (!(fmt_ctx->oformat->flags & AVFMT_NOFILE)) {
            avio_closep(&fmt_ctx->pb);
        }
        avformat_free_context(fmt_ctx);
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
        return NULL;
    }

    FfMuxer *muxer = (FfMuxer *)calloc(1, sizeof(FfMuxer));
    if (!muxer) {
        write_err(err_buf, err_buf_len, "out of memory allocating FfMuxer", 0);
        av_packet_free(&scratch);
        av_write_trailer(fmt_ctx);
        if (!(fmt_ctx->oformat->flags & AVFMT_NOFILE)) {
            avio_closep(&fmt_ctx->pb);
        }
        avformat_free_context(fmt_ctx);
        return NULL;
    }
    muxer->fmt_ctx = fmt_ctx;
    muxer->video_stream = stream;
    muxer->enc_time_base = enc->codec_ctx->time_base;
    muxer->scratch_pkt = scratch;
    muxer->header_written = 1;
    return muxer;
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

    av_packet_rescale_ts(out, muxer->enc_time_base, muxer->video_stream->time_base);
    out->stream_index = muxer->video_stream->index;

    ret = av_interleaved_write_frame(muxer->fmt_ctx, out);
    av_packet_unref(out);
    if (ret < 0) {
        write_err(err_buf, err_buf_len, "av_interleaved_write_frame failed", ret);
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
