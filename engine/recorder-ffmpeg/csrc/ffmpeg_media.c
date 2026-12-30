#include "ffmpeg_bridge.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/avutil.h>
#include <libavutil/error.h>
#include <libavutil/frame.h>
#include <libavutil/imgutils.h>
#include <libavutil/pixfmt.h>
#include <libswscale/swscale.h>

static void set_media_err(char *buf, size_t len, const char *prefix, int averr) {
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

static int write_bmp_bgr24(const char *path_utf8, const uint8_t *bgr, int width, int height, int stride) {
    FILE *f = NULL;
    if (fopen_s(&f, path_utf8, "wb") != 0 || !f) {
        return -1;
    }
    int row_bytes = width * 3;
    int pad = (4 - (row_bytes % 4)) % 4;
    uint32_t img_size = (uint32_t)((row_bytes + pad) * height);
    uint32_t file_size = 54 + img_size;

    uint8_t header[54];
    memset(header, 0, sizeof(header));
    header[0] = 'B';
    header[1] = 'M';
    memcpy(header + 2, &file_size, 4);
    uint32_t offset = 54;
    memcpy(header + 10, &offset, 4);
    uint32_t dib_size = 40;
    memcpy(header + 14, &dib_size, 4);
    int32_t w = width;
    int32_t h = -height; /* top-down DIB */
    memcpy(header + 18, &w, 4);
    memcpy(header + 22, &h, 4);
    uint16_t planes = 1;
    uint16_t bpp = 24;
    memcpy(header + 26, &planes, 2);
    memcpy(header + 28, &bpp, 2);
    memcpy(header + 34, &img_size, 4);

    if (fwrite(header, 1, 54, f) != 54) {
        fclose(f);
        return -1;
    }
    uint8_t zeros[4] = {0, 0, 0, 0};
    for (int y = 0; y < height; ++y) {
        if (fwrite(bgr + (size_t)y * (size_t)stride, 1, (size_t)row_bytes, f) != (size_t)row_bytes) {
            fclose(f);
            return -1;
        }
        if (pad > 0 && fwrite(zeros, 1, (size_t)pad, f) != (size_t)pad) {
            fclose(f);
            return -1;
        }
    }
    fclose(f);
    return 0;
}

int32_t ff_probe_media_info(
    const char *input_path_utf8,
    FfMediaInfo *out_info,
    char *err_buf,
    size_t err_buf_len
) {
    if (!input_path_utf8 || !out_info) {
        set_media_err(err_buf, err_buf_len, "Invalid arguments to ff_probe_media_info", 0);
        return -1;
    }
    memset(out_info, 0, sizeof(*out_info));

    AVFormatContext *fmt = NULL;
    int ret = avformat_open_input(&fmt, input_path_utf8, NULL, NULL);
    if (ret < 0) {
        set_media_err(err_buf, err_buf_len, "avformat_open_input failed", ret);
        return ret;
    }
    ret = avformat_find_stream_info(fmt, NULL);
    if (ret < 0) {
        set_media_err(err_buf, err_buf_len, "avformat_find_stream_info failed", ret);
        avformat_close_input(&fmt);
        return ret;
    }

    if (fmt->duration != AV_NOPTS_VALUE && fmt->duration > 0) {
        out_info->duration_secs = (double)fmt->duration / (double)AV_TIME_BASE;
    }

    uint32_t audio_count = 0;
    for (unsigned i = 0; i < fmt->nb_streams; ++i) {
        AVStream *st = fmt->streams[i];
        if (st->codecpar->codec_type == AVMEDIA_TYPE_VIDEO && out_info->width == 0) {
            out_info->width = (uint32_t)st->codecpar->width;
            out_info->height = (uint32_t)st->codecpar->height;
            if (st->avg_frame_rate.num > 0 && st->avg_frame_rate.den > 0) {
                out_info->fps = (double)st->avg_frame_rate.num / (double)st->avg_frame_rate.den;
            }
            const char *cname = avcodec_get_name(st->codecpar->codec_id);
            if (cname) {
                snprintf(out_info->video_codec, sizeof(out_info->video_codec), "%s", cname);
            }
        } else if (st->codecpar->codec_type == AVMEDIA_TYPE_AUDIO) {
            if (audio_count < FF_MAX_AUDIO_TRACKS) {
                const AVDictionaryEntry *title = av_dict_get(st->metadata, "title", NULL, 0);
                if (!title) {
                    title = av_dict_get(st->metadata, "handler_name", NULL, 0);
                }
                if (title && title->value) {
                    snprintf(
                        out_info->audio_titles[audio_count],
                        sizeof(out_info->audio_titles[audio_count]),
                        "%s",
                        title->value
                    );
                } else {
                    snprintf(
                        out_info->audio_titles[audio_count],
                        sizeof(out_info->audio_titles[audio_count]),
                        "Track %u",
                        audio_count + 1
                    );
                }
            }
            audio_count++;
        }
    }
    out_info->audio_tracks = audio_count;

    avformat_close_input(&fmt);
    return 0;
}

static int decode_frame_near_target(
    AVFormatContext *fmt,
    AVCodecContext *dec_ctx,
    int vidx,
    AVStream *vstream,
    int64_t target_us,
    int64_t origin_us,
    AVFrame *out_frame
) {
    AVPacket *pkt = av_packet_alloc();
    AVFrame *tmp = av_frame_alloc();
    if (!pkt || !tmp) {
        av_packet_free(&pkt);
        av_frame_free(&tmp);
        return 0;
    }

    int got_any = 0;
    int decoded_count = 0;
    const int max_decode_frames = 240;

    while (av_read_frame(fmt, pkt) >= 0) {
        if (pkt->stream_index == vidx) {
            if (avcodec_send_packet(dec_ctx, pkt) >= 0) {
                while (avcodec_receive_frame(dec_ctx, tmp) == 0) {
                    av_frame_unref(out_frame);
                    av_frame_move_ref(out_frame, tmp);
                    got_any = 1;
                    decoded_count++;

                    if (target_us <= 0 || decoded_count >= max_decode_frames) {
                        av_packet_unref(pkt);
                        av_packet_free(&pkt);
                        av_frame_free(&tmp);
                        return 1;
                    }

                    int64_t ts = out_frame->best_effort_timestamp;
                    if (ts != AV_NOPTS_VALUE) {
                        int64_t pts_us = av_rescale_q(ts, vstream->time_base, AV_TIME_BASE_Q) - origin_us;
                        if (pts_us >= target_us) {
                            av_packet_unref(pkt);
                            av_packet_free(&pkt);
                            av_frame_free(&tmp);
                            return 1;
                        }
                    } else {
                        av_packet_unref(pkt);
                        av_packet_free(&pkt);
                        av_frame_free(&tmp);
                        return 1;
                    }
                }
            }
        }
        av_packet_unref(pkt);
    }

    avcodec_send_packet(dec_ctx, NULL);
    while (avcodec_receive_frame(dec_ctx, tmp) == 0) {
        av_frame_unref(out_frame);
        av_frame_move_ref(out_frame, tmp);
        got_any = 1;
        if (target_us <= 0) {
            break;
        }
        int64_t ts = out_frame->best_effort_timestamp;
        if (ts != AV_NOPTS_VALUE) {
            int64_t pts_us = av_rescale_q(ts, vstream->time_base, AV_TIME_BASE_Q) - origin_us;
            if (pts_us >= target_us) {
                break;
            }
        }
    }

    av_packet_free(&pkt);
    av_frame_free(&tmp);
    return got_any;
}

int32_t ff_generate_thumbnail_bmp_ex(
    const char *input_path_utf8,
    const char *output_bmp_utf8,
    uint32_t thumb_width,
    uint32_t thumb_height,
    double seek_fraction,
    double max_seek_secs,
    char *err_buf,
    size_t err_buf_len
) {
    if (!input_path_utf8 || !output_bmp_utf8 || thumb_width < 16 || thumb_height < 16) {
        set_media_err(err_buf, err_buf_len, "Invalid arguments to ff_generate_thumbnail_bmp_ex", 0);
        return -1;
    }
    if (seek_fraction < 0.0) seek_fraction = 0.0;
    if (seek_fraction > 0.95) seek_fraction = 0.95;

    AVFormatContext *fmt = NULL;
    int ret = avformat_open_input(&fmt, input_path_utf8, NULL, NULL);
    if (ret < 0) {
        set_media_err(err_buf, err_buf_len, "avformat_open_input(thumb) failed", ret);
        return ret;
    }
    ret = avformat_find_stream_info(fmt, NULL);
    if (ret < 0) {
        set_media_err(err_buf, err_buf_len, "avformat_find_stream_info(thumb) failed", ret);
        avformat_close_input(&fmt);
        return ret;
    }

    int vidx = av_find_best_stream(fmt, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0);
    if (vidx < 0) {
        set_media_err(err_buf, err_buf_len, "No video stream found for thumbnail", vidx);
        avformat_close_input(&fmt);
        return vidx;
    }

    AVStream *vstream = fmt->streams[vidx];
    const AVCodec *dec = avcodec_find_decoder(vstream->codecpar->codec_id);
    if (!dec) {
        set_media_err(err_buf, err_buf_len, "Video decoder not found for thumbnail", 0);
        avformat_close_input(&fmt);
        return -1;
    }

    AVCodecContext *dec_ctx = avcodec_alloc_context3(dec);
    if (!dec_ctx) {
        avformat_close_input(&fmt);
        return AVERROR(ENOMEM);
    }
    ret = avcodec_parameters_to_context(dec_ctx, vstream->codecpar);
    if (ret >= 0) {
        ret = avcodec_open2(dec_ctx, dec, NULL);
    }
    if (ret < 0) {
        set_media_err(err_buf, err_buf_len, "avcodec_open2(thumb decoder) failed", ret);
        avcodec_free_context(&dec_ctx);
        avformat_close_input(&fmt);
        return ret;
    }

    int64_t duration_us = 0;
    if (fmt->duration != AV_NOPTS_VALUE && fmt->duration > 0) {
        duration_us = fmt->duration;
    } else if (vstream->duration != AV_NOPTS_VALUE && vstream->duration > 0) {
        duration_us = av_rescale_q(vstream->duration, vstream->time_base, AV_TIME_BASE_Q);
    }

    int64_t origin_us = (fmt->start_time != AV_NOPTS_VALUE && fmt->start_time > 0) ? fmt->start_time : 0;
    int64_t target_us = 0;
    if (duration_us > (AV_TIME_BASE / 2) && seek_fraction > 0.0) {
        target_us = (int64_t)((double)duration_us * seek_fraction);
        if (max_seek_secs > 0.0) {
            int64_t cap_us = (int64_t)(max_seek_secs * (double)AV_TIME_BASE);
            if (target_us > cap_us) {
                target_us = cap_us;
            }
        }
        int64_t max_safe = duration_us - (AV_TIME_BASE / 10);
        if (max_safe > 0 && target_us > max_safe) {
            target_us = max_safe;
        }
        if (target_us > 0) {
            av_seek_frame(fmt, -1, origin_us + target_us, AVSEEK_FLAG_BACKWARD);
            avcodec_flush_buffers(dec_ctx);
        }
    }

    AVFrame *frame = av_frame_alloc();
    int got_frame = 0;
    if (frame) {
        got_frame = decode_frame_near_target(fmt, dec_ctx, vidx, vstream, target_us, origin_us, frame);
        if (!got_frame && target_us > 0) {
            /* Clean fallback to near-start if midpoint seek could not decode a frame. */
            av_seek_frame(fmt, -1, origin_us, AVSEEK_FLAG_BACKWARD);
            avcodec_flush_buffers(dec_ctx);
            got_frame = decode_frame_near_target(fmt, dec_ctx, vidx, vstream, 0, origin_us, frame);
        }
    }

    int out_res = -1;
    if (got_frame) {
        struct SwsContext *sws = sws_getContext(
            frame->width,
            frame->height,
            (enum AVPixelFormat)frame->format,
            (int)thumb_width,
            (int)thumb_height,
            AV_PIX_FMT_BGR24,
            SWS_BILINEAR,
            NULL,
            NULL,
            NULL
        );
        if (sws) {
            int stride = (int)thumb_width * 3;
            uint8_t *bgr = (uint8_t *)malloc((size_t)stride * (size_t)thumb_height);
            if (bgr) {
                uint8_t *dst_data[4] = { bgr, NULL, NULL, NULL };
                int dst_linesize[4] = { stride, 0, 0, 0 };
                sws_scale(
                    sws,
                    (const uint8_t *const *)frame->data,
                    frame->linesize,
                    0,
                    frame->height,
                    dst_data,
                    dst_linesize
                );
                out_res = write_bmp_bgr24(output_bmp_utf8, bgr, (int)thumb_width, (int)thumb_height, stride);
                free(bgr);
            }
            sws_freeContext(sws);
        }
        if (out_res != 0) {
            set_media_err(err_buf, err_buf_len, "Failed to write thumbnail BMP", 0);
        }
    } else {
        set_media_err(err_buf, err_buf_len, "Could not decode a video frame for thumbnail", 0);
    }

    av_frame_free(&frame);
    avcodec_free_context(&dec_ctx);
    avformat_close_input(&fmt);
    return out_res;
}

int32_t ff_generate_thumbnail_bmp(
    const char *input_path_utf8,
    const char *output_bmp_utf8,
    uint32_t thumb_width,
    uint32_t thumb_height,
    char *err_buf,
    size_t err_buf_len
) {
    /* Sessions fallback: seek to ~15% into the file (capped at 3s). */
    return ff_generate_thumbnail_bmp_ex(
        input_path_utf8,
        output_bmp_utf8,
        thumb_width,
        thumb_height,
        1.0 / 6.0,
        3.0,
        err_buf,
        err_buf_len
    );
}
