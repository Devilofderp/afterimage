#include "ffmpeg_bridge.h"

#include <math.h>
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
#include <libavutil/opt.h>
#include <libavutil/pixfmt.h>
#include <libavutil/samplefmt.h>
#include <libswresample/swresample.h>
#include <libswscale/swscale.h>

static void set_edit_err(char *buf, size_t len, const char *prefix, int averr) {
    if (!buf || len == 0) return;
    if (averr < 0) {
        char avmsg[AV_ERROR_MAX_STRING_SIZE];
        av_strerror(averr, avmsg, sizeof(avmsg));
        snprintf(buf, len, "%s: %s (code %d)", prefix, avmsg, averr);
    } else {
        snprintf(buf, len, "%s", prefix);
    }
    buf[len - 1] = '\0';
}

static inline float soft_limit_f32(float x) {
    float a = fabsf(x);
    if (a <= 0.88f) return x;
    float excess = a - 0.88f;
    float out = 0.88f + 0.12f * (excess / (0.12f + excess));
    return x < 0.0f ? -out : out;
}

static AVCodecContext *open_export_video_encoder(
    int width,
    int height,
    AVRational fps,
    enum AVPixelFormat *out_pix_fmt,
    char *err_buf,
    size_t err_buf_len
) {
    const char *candidates[] = {
        "h264_nvenc",
        "h264_amf",
        "h264_qsv",
        "h264_mf",
        "libopenh264",
        NULL
    };

    int prev_log = av_log_get_level();
    av_log_set_level(AV_LOG_QUIET);

    for (int i = 0; candidates[i] != NULL; ++i) {
        const AVCodec *enc = avcodec_find_encoder_by_name(candidates[i]);
        if (!enc) continue;

        AVCodecContext *ctx = avcodec_alloc_context3(enc);
        if (!ctx) continue;

        ctx->width = width;
        ctx->height = height;
        ctx->time_base = av_make_q(fps.den, fps.num);
        ctx->framerate = fps;
        ctx->gop_size = (fps.num / (fps.den > 0 ? fps.den : 1)) * 2;
        if (ctx->gop_size < 30) ctx->gop_size = 60;
        ctx->max_b_frames = 0;
        ctx->color_primaries = AVCOL_PRI_BT709;
        ctx->color_trc = AVCOL_TRC_BT709;
        ctx->colorspace = AVCOL_SPC_BT709;
        ctx->color_range = AVCOL_RANGE_MPEG;
        ctx->flags |= AV_CODEC_FLAG_GLOBAL_HEADER;

        if (strstr(candidates[i], "_nvenc") != NULL) {
            ctx->pix_fmt = AV_PIX_FMT_NV12;
            av_opt_set(ctx->priv_data, "preset", "p5", 0);
            av_opt_set(ctx->priv_data, "tune", "hq", 0);
            av_opt_set(ctx->priv_data, "rc", "vbr", 0);
            av_opt_set(ctx->priv_data, "multipass", "qres", 0);
            av_opt_set(ctx->priv_data, "spatial-aq", "1", 0);
            av_opt_set(ctx->priv_data, "temporal-aq", "1", 0);
            av_opt_set(ctx->priv_data, "aq-strength", "8", 0);
            av_opt_set(ctx->priv_data, "cq", "20", 0);
            ctx->bit_rate = 0;
            ctx->rc_max_rate = 22500000;
            ctx->rc_buffer_size = 45000000;
            av_opt_set(ctx->priv_data, "profile", "high", 0);
        } else if (strstr(candidates[i], "_amf") != NULL || strstr(candidates[i], "_qsv") != NULL) {
            ctx->pix_fmt = AV_PIX_FMT_NV12;
            ctx->bit_rate = 14000000;
        } else if (strstr(candidates[i], "_mf") != NULL) {
            ctx->pix_fmt = AV_PIX_FMT_NV12;
            ctx->bit_rate = 14000000;
        } else {
            ctx->pix_fmt = AV_PIX_FMT_YUV420P;
            ctx->bit_rate = 12000000;
        }

        if (avcodec_open2(ctx, enc, NULL) == 0) {
            av_log_set_level(prev_log);
            *out_pix_fmt = ctx->pix_fmt;
            return ctx;
        }
        avcodec_free_context(&ctx);
    }

    av_log_set_level(prev_log);
    set_edit_err(err_buf, err_buf_len, "No H.264 encoder available for MP4 export", 0);
    return NULL;
}

static int drain_encoder_to_muxer(
    AVCodecContext *enc_ctx,
    AVFormatContext *out_fmt,
    AVStream *out_stream,
    AVPacket *pkt,
    int64_t *last_dts,
    int *has_dts,
    char *err_buf,
    size_t err_buf_len
) {
    while (1) {
        int ret = avcodec_receive_packet(enc_ctx, pkt);
        if (ret == AVERROR(EAGAIN) || ret == AVERROR_EOF) {
            return 0;
        }
        if (ret < 0) {
            set_edit_err(err_buf, err_buf_len, "avcodec_receive_packet(export) failed", ret);
            return ret;
        }
        if (pkt->duration <= 0) {
            pkt->duration = 1;
        }
        av_packet_rescale_ts(pkt, enc_ctx->time_base, out_stream->time_base);
        if (pkt->dts != AV_NOPTS_VALUE) {
            if (*has_dts && pkt->dts <= *last_dts) {
                pkt->dts = *last_dts + 1;
            }
            if (pkt->pts != AV_NOPTS_VALUE && pkt->pts < pkt->dts) {
                pkt->pts = pkt->dts;
            }
            *last_dts = pkt->dts;
            *has_dts = 1;
        }
        pkt->stream_index = out_stream->index;
        ret = av_interleaved_write_frame(out_fmt, pkt);
        av_packet_unref(pkt);
        if (ret < 0) {
            set_edit_err(err_buf, err_buf_len, "av_interleaved_write_frame(export) failed", ret);
            return ret;
        }
    }
}

int32_t ff_export_trimmed_mp4(
    const char *input_path_utf8,
    const char *output_path_utf8,
    double start_secs,
    double end_secs,
    const float *audio_track_gains,
    uint32_t num_audio_gains,
    FfExportProgressCallback progress_cb,
    void *user_data,
    char *err_buf,
    size_t err_buf_len
) {
    if (!input_path_utf8 || !output_path_utf8) {
        set_edit_err(err_buf, err_buf_len, "Invalid input/output path for export", 0);
        return -1;
    }
    if (start_secs < 0.0) start_secs = 0.0;
    if (end_secs <= start_secs + 0.05) {
        set_edit_err(err_buf, err_buf_len, "End trim time must be greater than start time", 0);
        return -1;
    }

    AVFormatContext *in_fmt = NULL;
    int ret = avformat_open_input(&in_fmt, input_path_utf8, NULL, NULL);
    if (ret < 0) {
        set_edit_err(err_buf, err_buf_len, "Failed to open source media for export", ret);
        return ret;
    }
    ret = avformat_find_stream_info(in_fmt, NULL);
    if (ret < 0) {
        set_edit_err(err_buf, err_buf_len, "Failed to read stream info for export", ret);
        avformat_close_input(&in_fmt);
        return ret;
    }

    int in_vidx = av_find_best_stream(in_fmt, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0);
    if (in_vidx < 0) {
        set_edit_err(err_buf, err_buf_len, "Source file contains no video stream", in_vidx);
        avformat_close_input(&in_fmt);
        return in_vidx;
    }

    /* Identify all audio streams and open decoders + resamplers for any track with gain > 0. */
    int audio_stream_indices[FF_MAX_AUDIO_TRACKS];
    AVCodecContext *audio_dec_ctxs[FF_MAX_AUDIO_TRACKS];
    SwrContext *audio_swrs[FF_MAX_AUDIO_TRACKS];
    float active_gains[FF_MAX_AUDIO_TRACKS];
    int64_t audio_next_pos[FF_MAX_AUDIO_TRACKS];
    int audio_has_pos[FF_MAX_AUDIO_TRACKS];
    uint32_t audio_stream_count = 0;
    int any_active_audio = 0;

    memset(audio_dec_ctxs, 0, sizeof(audio_dec_ctxs));
    memset(audio_swrs, 0, sizeof(audio_swrs));
    memset(active_gains, 0, sizeof(active_gains));
    memset(audio_next_pos, 0, sizeof(audio_next_pos));
    memset(audio_has_pos, 0, sizeof(audio_has_pos));

    AVChannelLayout out_ch_layout;
    av_channel_layout_default(&out_ch_layout, 2);
    const int out_sr = 48000;

    for (unsigned i = 0; i < in_fmt->nb_streams && audio_stream_count < FF_MAX_AUDIO_TRACKS; ++i) {
        AVStream *st = in_fmt->streams[i];
        if (st->codecpar->codec_type != AVMEDIA_TYPE_AUDIO) continue;
        uint32_t aidx = audio_stream_count++;
        audio_stream_indices[aidx] = (int)i;
        float gain = (audio_track_gains && aidx < num_audio_gains)
            ? audio_track_gains[aidx]
            : (aidx == 0 ? 1.0f : 0.0f);
        active_gains[aidx] = gain;

        if (gain > 0.0005f) {
            const AVCodec *adec = avcodec_find_decoder(st->codecpar->codec_id);
            if (!adec) continue;
            AVCodecContext *actx = avcodec_alloc_context3(adec);
            if (!actx) continue;
            if (avcodec_parameters_to_context(actx, st->codecpar) < 0 || avcodec_open2(actx, adec, NULL) < 0) {
                avcodec_free_context(&actx);
                continue;
            }
            SwrContext *swr = NULL;
            if (swr_alloc_set_opts2(
                    &swr,
                    &out_ch_layout,
                    AV_SAMPLE_FMT_FLT,
                    out_sr,
                    &actx->ch_layout,
                    actx->sample_fmt,
                    actx->sample_rate,
                    0,
                    NULL
                ) < 0 || swr_init(swr) < 0) {
                if (swr) swr_free(&swr);
                avcodec_free_context(&actx);
                continue;
            }
            audio_dec_ctxs[aidx] = actx;
            audio_swrs[aidx] = swr;
            any_active_audio = 1;
        }
    }

    /* Open video decoder */
    AVStream *in_vstream = in_fmt->streams[in_vidx];
    const AVCodec *vdec = avcodec_find_decoder(in_vstream->codecpar->codec_id);
    AVCodecContext *vdec_ctx = vdec ? avcodec_alloc_context3(vdec) : NULL;
    if (!vdec_ctx || avcodec_parameters_to_context(vdec_ctx, in_vstream->codecpar) < 0 ||
        avcodec_open2(vdec_ctx, vdec, NULL) < 0) {
        set_edit_err(err_buf, err_buf_len, "Failed to open video decoder for export", 0);
        if (vdec_ctx) avcodec_free_context(&vdec_ctx);
        for (uint32_t k = 0; k < audio_stream_count; ++k) {
            if (audio_dec_ctxs[k]) avcodec_free_context(&audio_dec_ctxs[k]);
            if (audio_swrs[k]) swr_free(&audio_swrs[k]);
        }
        avformat_close_input(&in_fmt);
        return -1;
    }

    int out_w = (vdec_ctx->width & ~1);
    int out_h = (vdec_ctx->height & ~1);
    if (out_w < 320) out_w = 320;
    if (out_h < 240) out_h = 240;

    AVRational fps = in_vstream->avg_frame_rate;
    if (fps.num <= 0 || fps.den <= 0 || (double)fps.num / (double)fps.den > 240.0 || (double)fps.num / (double)fps.den < 10.0) {
        fps = av_make_q(60, 1);
    }
    double fps_d = (double)fps.num / (double)fps.den;

    enum AVPixelFormat enc_pix_fmt = AV_PIX_FMT_NV12;
    AVCodecContext *venc_ctx = open_export_video_encoder(out_w, out_h, fps, &enc_pix_fmt, err_buf, err_buf_len);
    if (!venc_ctx) {
        avcodec_free_context(&vdec_ctx);
        for (uint32_t k = 0; k < audio_stream_count; ++k) {
            if (audio_dec_ctxs[k]) avcodec_free_context(&audio_dec_ctxs[k]);
            if (audio_swrs[k]) swr_free(&audio_swrs[k]);
        }
        avformat_close_input(&in_fmt);
        return -1;
    }

    /* Open AAC encoder for the mixed output audio track */
    AVCodecContext *aenc_ctx = NULL;
    if (any_active_audio) {
        const AVCodec *aenc = avcodec_find_encoder_by_name("aac");
        if (!aenc) aenc = avcodec_find_encoder(AV_CODEC_ID_AAC);
        if (aenc) {
            aenc_ctx = avcodec_alloc_context3(aenc);
            if (aenc_ctx) {
                aenc_ctx->sample_fmt = AV_SAMPLE_FMT_FLTP;
                aenc_ctx->sample_rate = out_sr;
                aenc_ctx->bit_rate = 192000;
                aenc_ctx->time_base = av_make_q(1, out_sr);
                aenc_ctx->flags |= AV_CODEC_FLAG_GLOBAL_HEADER;
                av_channel_layout_copy(&aenc_ctx->ch_layout, &out_ch_layout);
                if (avcodec_open2(aenc_ctx, aenc, NULL) < 0) {
                    avcodec_free_context(&aenc_ctx);
                }
            }
        }
    }

    /* Open output MP4 muxer with +faststart (Discord-compatible) */
    AVFormatContext *out_fmt = NULL;
    ret = avformat_alloc_output_context2(&out_fmt, NULL, "mp4", output_path_utf8);
    if (ret < 0 || !out_fmt) {
        set_edit_err(err_buf, err_buf_len, "avformat_alloc_output_context2(export mp4) failed", ret);
        goto cleanup_fail;
    }

    AVStream *out_vstream = avformat_new_stream(out_fmt, NULL);
    if (!out_vstream || avcodec_parameters_from_context(out_vstream->codecpar, venc_ctx) < 0) {
        set_edit_err(err_buf, err_buf_len, "Failed to create export video stream", 0);
        goto cleanup_fail;
    }
    out_vstream->codecpar->codec_tag = 0;
    out_vstream->time_base = venc_ctx->time_base;
    out_vstream->avg_frame_rate = fps;
    out_vstream->r_frame_rate = fps;

    AVStream *out_astream = NULL;
    if (aenc_ctx) {
        out_astream = avformat_new_stream(out_fmt, NULL);
        if (!out_astream || avcodec_parameters_from_context(out_astream->codecpar, aenc_ctx) < 0) {
            set_edit_err(err_buf, err_buf_len, "Failed to create export audio stream", 0);
            goto cleanup_fail;
        }
        out_astream->codecpar->codec_tag = 0;
        out_astream->time_base = aenc_ctx->time_base;
        out_astream->disposition |= AV_DISPOSITION_DEFAULT;
        av_dict_set(&out_astream->metadata, "title", "Mixed Audio", 0);
        av_dict_set(&out_astream->metadata, "handler_name", "Mixed Audio", 0);
    }

    if (!(out_fmt->oformat->flags & AVFMT_NOFILE)) {
        ret = avio_open(&out_fmt->pb, output_path_utf8, AVIO_FLAG_WRITE);
        if (ret < 0) {
            set_edit_err(err_buf, err_buf_len, "avio_open(export mp4) failed", ret);
            goto cleanup_fail;
        }
    }

    AVDictionary *mux_opts = NULL;
    av_dict_set(&mux_opts, "movflags", "+faststart", 0);
    ret = avformat_write_header(out_fmt, &mux_opts);
    av_dict_free(&mux_opts);
    if (ret < 0) {
        set_edit_err(err_buf, err_buf_len, "avformat_write_header(export mp4) failed", ret);
        goto cleanup_fail;
    }

    /* Pre-allocate sample-accurate stereo f32 mix buffer for [start_secs .. end_secs] */
    double clip_dur = end_secs - start_secs;
    size_t total_mix_frames = (size_t)ceil(clip_dur * (double)out_sr) + 2048;
    float *mix_buf = NULL;
    if (aenc_ctx) {
        /* Cap mix buffer at 30 minutes (~690 MB) as safety guard */
        if (total_mix_frames > (size_t)out_sr * 1800) {
            total_mix_frames = (size_t)out_sr * 1800;
        }
        mix_buf = (float *)calloc(total_mix_frames * 2, sizeof(float));
        if (!mix_buf) {
            set_edit_err(err_buf, err_buf_len, "Out of memory allocating audio mix buffer", 0);
            goto cleanup_fail;
        }
    }

    /* Seek slightly before start_secs so keyframe decoding starts cleanly */
    if (start_secs > 0.25) {
        double seek_target = start_secs - 2.0;
        if (seek_target < 0.0) seek_target = 0.0;
        av_seek_frame(in_fmt, -1, (int64_t)(seek_target * (double)AV_TIME_BASE), AVSEEK_FLAG_BACKWARD);
    }

    AVPacket *in_pkt = av_packet_alloc();
    AVPacket *out_pkt = av_packet_alloc();
    AVFrame *dec_frame = av_frame_alloc();
    AVFrame *enc_vframe = av_frame_alloc();
    enc_vframe->format = enc_pix_fmt;
    enc_vframe->width = out_w;
    enc_vframe->height = out_h;
    enc_vframe->color_primaries = AVCOL_PRI_BT709;
    enc_vframe->color_trc = AVCOL_TRC_BT709;
    enc_vframe->colorspace = AVCOL_SPC_BT709;
    enc_vframe->color_range = AVCOL_RANGE_MPEG;
    av_frame_get_buffer(enc_vframe, 0);

    struct SwsContext *sws = NULL;
    int64_t last_vdts = 0, last_adts = 0;
    int has_vdts = 0, has_adts = 0;
    int64_t next_vpts = 0;
    int64_t last_written_vpts = -1;
    int video_done = 0;
    int last_reported_pct = -1;

    /* Scratch resample buffer for audio frames */
    size_t resample_cap = 16384;
    float *resample_tmp = (float *)malloc(resample_cap * 2 * sizeof(float));

    while (av_read_frame(in_fmt, in_pkt) >= 0) {
        if (in_pkt->stream_index == in_vidx && !video_done) {
            if (avcodec_send_packet(vdec_ctx, in_pkt) >= 0) {
                while (avcodec_receive_frame(vdec_ctx, dec_frame) == 0) {
                    int64_t best_ts = dec_frame->best_effort_timestamp;
                    double pts_sec = (best_ts != AV_NOPTS_VALUE)
                        ? (double)best_ts * av_q2d(in_vstream->time_base)
                        : 0.0;

                    if (pts_sec < start_secs - (0.5 / fps_d)) {
                        continue;
                    }
                    if (pts_sec > end_secs + (0.25 / fps_d)) {
                        video_done = 1;
                        break;
                    }

                    if (!sws) {
                        sws = sws_getContext(
                            dec_frame->width,
                            dec_frame->height,
                            (enum AVPixelFormat)dec_frame->format,
                            out_w,
                            out_h,
                            enc_pix_fmt,
                            SWS_BILINEAR,
                            NULL,
                            NULL,
                            NULL
                        );
                    }
                    if (sws) {
                        av_frame_make_writable(enc_vframe);
                        sws_scale(
                            sws,
                            (const uint8_t *const *)dec_frame->data,
                            dec_frame->linesize,
                            0,
                            dec_frame->height,
                            enc_vframe->data,
                            enc_vframe->linesize
                        );
                        int64_t target_vpts = (int64_t)llround((pts_sec - start_secs) * fps_d);
                        if (target_vpts < next_vpts) {
                            target_vpts = next_vpts;
                        }
                        enc_vframe->pts = target_vpts;
                        last_written_vpts = target_vpts;
                        next_vpts = target_vpts + 1;
                        if (avcodec_send_frame(venc_ctx, enc_vframe) >= 0) {
                            ret = drain_encoder_to_muxer(
                                venc_ctx, out_fmt, out_vstream, out_pkt, &last_vdts, &has_vdts, err_buf, err_buf_len
                            );
                            if (ret < 0) {
                                av_packet_unref(in_pkt);
                                goto cleanup_loop_fail;
                            }
                        }
                    }

                    if (progress_cb) {
                        int pct = (int)(((pts_sec - start_secs) / clip_dur) * 80.0);
                        if (pct < 0) pct = 0;
                        if (pct > 80) pct = 80;
                        if (pct != last_reported_pct) {
                            last_reported_pct = pct;
                            progress_cb((float)pct, user_data);
                        }
                    }
                }
            }
        } else if (mix_buf) {
            /* Check if this packet belongs to any enabled audio track */
            for (uint32_t k = 0; k < audio_stream_count; ++k) {
                if (audio_dec_ctxs[k] && in_pkt->stream_index == audio_stream_indices[k]) {
                    AVStream *ast = in_fmt->streams[in_pkt->stream_index];
                    if (avcodec_send_packet(audio_dec_ctxs[k], in_pkt) >= 0) {
                        while (avcodec_receive_frame(audio_dec_ctxs[k], dec_frame) == 0) {
                            int64_t ts = dec_frame->best_effort_timestamp;
                            double pts_sec = (ts != AV_NOPTS_VALUE)
                                ? (double)ts * av_q2d(ast->time_base)
                                : 0.0;
                            double frame_dur = (double)dec_frame->nb_samples / (double)audio_dec_ctxs[k]->sample_rate;
                            if (pts_sec + frame_dur < start_secs) continue;
                            if (pts_sec > end_secs + 0.05) continue;

                            int64_t est_out = swr_get_out_samples(audio_swrs[k], dec_frame->nb_samples) + 64;
                            if ((size_t)est_out > resample_cap) {
                                resample_cap = (size_t)est_out + 1024;
                                float *grown = (float *)realloc(resample_tmp, resample_cap * 2 * sizeof(float));
                                if (!grown) continue;
                                resample_tmp = grown;
                            }
                            uint8_t *out_planes[1] = { (uint8_t *)resample_tmp };
                            int got = swr_convert(
                                audio_swrs[k],
                                out_planes,
                                (int)resample_cap,
                                (const uint8_t **)dec_frame->data,
                                dec_frame->nb_samples
                            );
                            if (got > 0) {
                                int64_t expected_idx = (int64_t)llround((pts_sec - start_secs) * (double)out_sr);
                                int64_t start_idx;
                                if (!audio_has_pos[k] || llabs(expected_idx - audio_next_pos[k]) > 480) {
                                    start_idx = expected_idx;
                                    audio_has_pos[k] = 1;
                                } else {
                                    /* Smooth over 1ms Matroska timestamp quantization so adjacent AAC frames join sample-accurately */
                                    start_idx = audio_next_pos[k];
                                }
                                audio_next_pos[k] = start_idx + got;
                                float g = active_gains[k];
                                for (int s = 0; s < got; ++s) {
                                    int64_t dst_idx = start_idx + s;
                                    if (dst_idx >= 0 && (size_t)dst_idx < total_mix_frames) {
                                        mix_buf[(size_t)dst_idx * 2] += resample_tmp[s * 2] * g;
                                        mix_buf[(size_t)dst_idx * 2 + 1] += resample_tmp[s * 2 + 1] * g;
                                    }
                                }
                            }
                        }
                    }
                    break;
                }
            }
        }
        av_packet_unref(in_pkt);
    }

    /* Flush video decoder for any final frames inside [start_secs .. end_secs] */
    if (!video_done) {
        avcodec_send_packet(vdec_ctx, NULL);
        while (avcodec_receive_frame(vdec_ctx, dec_frame) == 0) {
            int64_t best_ts = dec_frame->best_effort_timestamp;
            double pts_sec = (best_ts != AV_NOPTS_VALUE)
                ? (double)best_ts * av_q2d(in_vstream->time_base)
                : 0.0;
            if (pts_sec < start_secs - (0.5 / fps_d) || pts_sec > end_secs + (0.25 / fps_d)) {
                continue;
            }
            if (sws) {
                av_frame_make_writable(enc_vframe);
                sws_scale(
                    sws,
                    (const uint8_t *const *)dec_frame->data,
                    dec_frame->linesize,
                    0,
                    dec_frame->height,
                    enc_vframe->data,
                    enc_vframe->linesize
                );
                int64_t target_vpts = (int64_t)llround((pts_sec - start_secs) * fps_d);
                if (target_vpts < next_vpts) {
                    target_vpts = next_vpts;
                }
                enc_vframe->pts = target_vpts;
                last_written_vpts = target_vpts;
                next_vpts = target_vpts + 1;
                if (avcodec_send_frame(venc_ctx, enc_vframe) >= 0) {
                    drain_encoder_to_muxer(venc_ctx, out_fmt, out_vstream, out_pkt, &last_vdts, &has_vdts, err_buf, err_buf_len);
                }
            }
        }
    }

    /* Flush video encoder */
    avcodec_send_frame(venc_ctx, NULL);
    ret = drain_encoder_to_muxer(venc_ctx, out_fmt, out_vstream, out_pkt, &last_vdts, &has_vdts, err_buf, err_buf_len);
    if (ret < 0) goto cleanup_loop_fail;

    /* Encode & write the mixed audio track matched to exact video duration */
    if (aenc_ctx && out_astream && mix_buf) {
        double exact_dur = last_written_vpts >= 0 ? ((double)(last_written_vpts + 1) / fps_d) : clip_dur;
        size_t target_samples = (size_t)llround(exact_dur * (double)out_sr);
        if (target_samples > total_mix_frames) target_samples = total_mix_frames;

        int frame_sz = aenc_ctx->frame_size > 0 ? aenc_ctx->frame_size : 1024;
        AVFrame *aframe = av_frame_alloc();
        aframe->format = aenc_ctx->sample_fmt;
        aframe->sample_rate = out_sr;
        aframe->nb_samples = frame_sz;
        av_channel_layout_copy(&aframe->ch_layout, &out_ch_layout);
        av_frame_get_buffer(aframe, 0);

        for (size_t pos = 0; pos < target_samples; pos += (size_t)frame_sz) {
            av_frame_make_writable(aframe);
            float *left = (float *)aframe->data[0];
            float *right = (float *)aframe->data[1];
            for (int i = 0; i < frame_sz; ++i) {
                size_t idx = pos + (size_t)i;
                if (idx < target_samples) {
                    left[i] = soft_limit_f32(mix_buf[idx * 2]);
                    right[i] = soft_limit_f32(mix_buf[idx * 2 + 1]);
                } else {
                    left[i] = 0.0f;
                    right[i] = 0.0f;
                }
            }
            aframe->pts = (int64_t)pos;
            if (avcodec_send_frame(aenc_ctx, aframe) >= 0) {
                drain_encoder_to_muxer(aenc_ctx, out_fmt, out_astream, out_pkt, &last_adts, &has_adts, err_buf, err_buf_len);
            }
        }
        avcodec_send_frame(aenc_ctx, NULL);
        drain_encoder_to_muxer(aenc_ctx, out_fmt, out_astream, out_pkt, &last_adts, &has_adts, err_buf, err_buf_len);
        av_frame_free(&aframe);
    }

    if (progress_cb) {
        progress_cb(95.0f, user_data);
    }

    ret = av_write_trailer(out_fmt);
    if (ret < 0) {
        set_edit_err(err_buf, err_buf_len, "av_write_trailer(export mp4) failed", ret);
        goto cleanup_loop_fail;
    }

    if (progress_cb) {
        progress_cb(100.0f, user_data);
    }

    ret = 0;

cleanup_loop_fail:
    if (sws) sws_freeContext(sws);
    if (resample_tmp) free(resample_tmp);
    if (mix_buf) free(mix_buf);
    av_frame_free(&enc_vframe);
    av_frame_free(&dec_frame);
    av_packet_free(&out_pkt);
    av_packet_free(&in_pkt);

cleanup_fail:
    if (out_fmt) {
        if (!(out_fmt->oformat->flags & AVFMT_NOFILE) && out_fmt->pb) {
            avio_closep(&out_fmt->pb);
        }
        avformat_free_context(out_fmt);
    }
    if (aenc_ctx) avcodec_free_context(&aenc_ctx);
    if (venc_ctx) avcodec_free_context(&venc_ctx);
    if (vdec_ctx) avcodec_free_context(&vdec_ctx);
    for (uint32_t k = 0; k < audio_stream_count; ++k) {
        if (audio_dec_ctxs[k]) avcodec_free_context(&audio_dec_ctxs[k]);
        if (audio_swrs[k]) swr_free(&audio_swrs[k]);
    }
    avformat_close_input(&in_fmt);
    return ret;
}
