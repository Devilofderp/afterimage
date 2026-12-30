#ifndef RECORDER_FFMPEG_BRIDGE_H
#define RECORDER_FFMPEG_BRIDGE_H

#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

#define FF_MAX_AUDIO_TRACKS 8

typedef struct FfHwDevice FfHwDevice;
typedef struct FfEncoder FfEncoder;
typedef struct FfHwFramePool FfHwFramePool;
typedef struct FfAudioEncoder FfAudioEncoder;
typedef struct FfHwFrame FfHwFrame;
typedef struct FfPacket FfPacket;
typedef struct FfMuxer FfMuxer;
typedef struct FfMuxerTemplate FfMuxerTemplate;

typedef enum FfRateControlMode {
    FF_RC_CQP = 0,
    FF_RC_CQ_VBR = 1,
    FF_RC_VBR = 2,
    FF_RC_CBR = 3
} FfRateControlMode;

typedef struct FfEncoderConfig {
    const char *encoder_name;     /* e.g. "h264_nvenc", "hevc_nvenc", "av1_nvenc", "h264_amf" */
    const char *preset_name;      /* e.g. "p4" */
    uint32_t width;
    uint32_t height;
    uint32_t fps;
    uint32_t gop_size;
    FfRateControlMode rc_mode;
    uint32_t qp_or_cq;            /* CQP QP or CQ-VBR CQ */
    uint32_t target_bitrate_kbps; /* VBR/CBR target */
    uint32_t max_bitrate_kbps;    /* VBR/CQ-VBR peak (0 = unlimited) */
    int32_t prefer_bgra_input;    /* 1 = prefer D3D11 BGRA direct input for NVENC silicon CSC */
    const char *tune_name;        /* NULL/empty = default ("hq"); e.g. "hq", "ll" */
    uint32_t surfaces;            /* 0 = default (24) */
    uint32_t delay;               /* 0 = default (6) */
} FfEncoderConfig;

typedef struct FfPacketMeta {
    int64_t pts;
    int64_t dts;
    int64_t duration;
    int32_t is_keyframe;
    int32_t size_bytes;
} FfPacketMeta;

typedef void (*FfPacketCallback)(
    FfPacket *owned_pkt,
    const FfPacketMeta *meta,
    void *user_data
);

/* Initializes FFmpeg logging level (quiet/warning). */
void ff_bridge_init_logging(void);

/* Wraps an existing ID3D11Device* (AddRef'd internally) into an FFmpeg AV_HWDEVICE_TYPE_D3D11VA context. */
FfHwDevice *ff_hw_device_create_from_d3d11(
    void *d3d11_device,
    char *err_buf,
    size_t err_buf_len
);
void ff_hw_device_destroy(FfHwDevice *dev);

/* Locks/unlocks the same recursive mutex FFmpeg uses around ID3D11DeviceContext operations. */
void ff_hw_device_lock(FfHwDevice *dev);
void ff_hw_device_unlock(FfHwDevice *dev);

/* Probes whether a named hardware encoder opens cleanly with D3D11VA zero-copy NV12 frames. */
int32_t ff_probe_encoder(
    FfHwDevice *dev,
    const char *encoder_name,
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    int32_t *out_zero_copy_d3d11,
    char *err_buf,
    size_t err_buf_len
);

/* Opens a zero-copy D3D11VA hardware encoder. */
FfEncoder *ff_encoder_open(
    FfHwDevice *dev,
    const FfEncoderConfig *cfg,
    char *err_buf,
    size_t err_buf_len
);
void ff_encoder_destroy(FfEncoder *enc);

/* Returns 1 if the opened encoder's D3D11 surfaces are BGRA (DXGI_FORMAT_B8G8R8A8_UNORM), 0 for NV12. */
int32_t ff_encoder_uses_bgra_input(const FfEncoder *enc);

/* Creates a thread-safe ref-counted handle to the encoder's D3D11VA hardware frame pool
 * so a capture thread can acquire/fill GPU textures while a dedicated encoder thread encodes. */
FfHwFramePool *ff_encoder_create_frame_pool(
    const FfEncoder *enc,
    char *err_buf,
    size_t err_buf_len
);
void ff_frame_pool_destroy(FfHwFramePool *pool);
FfHwFrame *ff_frame_pool_acquire_frame(
    FfHwFramePool *pool,
    void **out_d3d11_texture2d,
    uint32_t *out_array_index,
    char *err_buf,
    size_t err_buf_len
);

/* Acquires a pooled D3D11 NV12 frame texture for zero-copy VideoProcessorBlt output. */
FfHwFrame *ff_encoder_acquire_frame(
    FfEncoder *enc,
    void **out_d3d11_texture2d,
    uint32_t *out_array_index,
    char *err_buf,
    size_t err_buf_len
);

/* Releases an acquired frame without encoding (e.g., on error before submit). */
void ff_hw_frame_discard(FfHwFrame *frame);

/* Submits the acquired frame (consumes it) to the encoder and emits ready packets via callback. */
int32_t ff_encoder_encode_frame(
    FfEncoder *enc,
    FfHwFrame *frame,
    int64_t pts,
    int32_t force_keyframe,
    FfPacketCallback callback,
    void *user_data,
    char *err_buf,
    size_t err_buf_len
);

/* Flushes delayed encoder packets at end of session. */
int32_t ff_encoder_flush(
    FfEncoder *enc,
    FfPacketCallback callback,
    void *user_data,
    char *err_buf,
    size_t err_buf_len
);

/* Opens an LGPL built-in AAC audio encoder (stereo float planar, global header). */
FfAudioEncoder *ff_audio_encoder_open(
    uint32_t sample_rate,
    uint32_t channels,
    uint32_t bitrate_bps,
    char *err_buf,
    size_t err_buf_len
);
uint32_t ff_audio_encoder_frame_size(const FfAudioEncoder *enc);
uint32_t ff_audio_encoder_sample_rate(const FfAudioEncoder *enc);
void ff_audio_encoder_destroy(FfAudioEncoder *enc);

/* Encodes exactly `num_frames` interleaved f32 samples (channels interleaved) at `pts_samples`. */
int32_t ff_audio_encoder_encode_f32(
    FfAudioEncoder *enc,
    const float *interleaved_f32,
    uint32_t num_frames,
    int64_t pts_samples,
    FfPacketCallback callback,
    void *user_data,
    char *err_buf,
    size_t err_buf_len
);

/* Flushes delayed AAC audio encoder packets. */
int32_t ff_audio_encoder_flush(
    FfAudioEncoder *enc,
    FfPacketCallback callback,
    void *user_data,
    char *err_buf,
    size_t err_buf_len
);

/* Frees or ref-count clones an owned packet received from FfPacketCallback. */
FfPacket *ff_packet_clone(const FfPacket *pkt);
void ff_packet_free(FfPacket *pkt);

/* Creates an immutable, thread-safe snapshot of video+audio codec parameters so a background
 * disk-writer thread can open new MKV/MP4 segments without touching active encoder contexts. */
FfMuxerTemplate *ff_muxer_template_create(
    const FfEncoder *enc,
    const FfAudioEncoder *const *audio_encs,
    const char *const *audio_track_titles,
    uint32_t num_audio_tracks,
    char *err_buf,
    size_t err_buf_len
);
void ff_muxer_template_destroy(FfMuxerTemplate *tmpl);

/* Opens a Matroska (.mkv) or MP4 (.mp4) muxer from an immutable FfMuxerTemplate (safe on any thread). */
FfMuxer *ff_muxer_open_from_template(
    const char *output_path_utf8,
    const char *format_name, /* "matroska" or "mp4" */
    const FfMuxerTemplate *tmpl,
    char *err_buf,
    size_t err_buf_len
);

/* Opens a Matroska (.mkv) or MP4 (.mp4) muxer with 1 video stream and 0..FF_MAX_AUDIO_TRACKS audio streams. */
FfMuxer *ff_muxer_open_multi(
    const char *output_path_utf8,
    const char *format_name, /* "matroska" or "mp4" */
    const FfEncoder *enc,
    const FfAudioEncoder *const *audio_encs,
    const char *const *audio_track_titles,
    uint32_t num_audio_tracks,
    char *err_buf,
    size_t err_buf_len
);

/* Video-only convenience wrapper around ff_muxer_open_multi. */
FfMuxer *ff_muxer_open(
    const char *output_path_utf8,
    const char *format_name,
    const FfEncoder *enc,
    char *err_buf,
    size_t err_buf_len
);

/* Writes a video packet to the muxer, rebasing timestamps by subtracting pts_offset. */
int32_t ff_muxer_write_video_packet(
    FfMuxer *muxer,
    const FfPacket *pkt,
    int64_t pts_offset,
    char *err_buf,
    size_t err_buf_len
);

/* Writes an audio packet for `audio_track_index` (0-based among audio streams), rebasing by pts_offset_samples. */
int32_t ff_muxer_write_audio_packet(
    FfMuxer *muxer,
    uint32_t audio_track_index,
    const FfPacket *pkt,
    int64_t pts_offset_samples,
    char *err_buf,
    size_t err_buf_len
);

/* Finalizes trailer, closes file handle, and frees the muxer. */
int32_t ff_muxer_close(
    FfMuxer *muxer,
    char *err_buf,
    size_t err_buf_len
);

typedef struct FfMediaInfo {
    double duration_secs;
    double fps;
    uint32_t width;
    uint32_t height;
    uint32_t audio_tracks;
    char video_codec[32];
    char audio_titles[FF_MAX_AUDIO_TRACKS][64];
} FfMediaInfo;

int32_t ff_probe_media_info(
    const char *input_path_utf8,
    FfMediaInfo *out_info,
    char *err_buf,
    size_t err_buf_len
);

int32_t ff_generate_thumbnail_bmp(
    const char *input_path_utf8,
    const char *output_bmp_utf8,
    uint32_t thumb_width,
    uint32_t thumb_height,
    char *err_buf,
    size_t err_buf_len
);

/* Extracts a scaled BMP thumbnail seeking to `seek_fraction` (0.0..1.0) of duration,
 * optionally capped at `max_seek_secs` (<= 0.0 means uncapped, e.g. exact 50% midpoint for clips). */
int32_t ff_generate_thumbnail_bmp_ex(
    const char *input_path_utf8,
    const char *output_bmp_utf8,
    uint32_t thumb_width,
    uint32_t thumb_height,
    double seek_fraction,
    double max_seek_secs,
    char *err_buf,
    size_t err_buf_len
);

typedef void (*FfExportProgressCallback)(float percent, void *user_data);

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
);

#ifdef __cplusplus
}
#endif

#endif /* RECORDER_FFMPEG_BRIDGE_H */
