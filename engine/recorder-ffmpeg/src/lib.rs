mod ffi;

use anyhow::{anyhow, Context, Result};
use recorder_core::{
    EncoderBackend, EncoderCapability, RateControl, VideoCodec, VideoQualityConfig,
};
use std::ffi::{c_char, c_void, CStr, CString};
use std::path::Path;
use std::sync::Once;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows_core::Interface;

static LOG_INIT: Once = Once::new();

fn init_logging_once() {
    LOG_INIT.call_once(|| unsafe {
        ffi::ff_bridge_init_logging();
    });
}

fn read_err_buf(buf: &[c_char]) -> String {
    unsafe {
        CStr::from_ptr(buf.as_ptr())
            .to_string_lossy()
            .into_owned()
    }
}

/// Shared D3D11VA hardware device wrapper used by FFmpeg encoders so GPU surfaces stay zero-copy.
pub struct FfmpegHwDevice {
    raw: *mut ffi::FfHwDevice,
}

unsafe impl Send for FfmpegHwDevice {}
unsafe impl Sync for FfmpegHwDevice {}

impl FfmpegHwDevice {
    pub fn from_d3d11_device(device: &ID3D11Device) -> Result<Self> {
        init_logging_once();
        let mut err_buf = [0 as c_char; 512];
        let raw = unsafe {
            ffi::ff_hw_device_create_from_d3d11(
                device.as_raw(),
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if raw.is_null() {
            return Err(anyhow!("{}", read_err_buf(&err_buf)));
        }
        Ok(Self { raw })
    }

    pub fn lock(&self) -> HwDeviceLockGuard<'_> {
        unsafe {
            ffi::ff_hw_device_lock(self.raw);
        }
        HwDeviceLockGuard { dev: self }
    }

    pub fn probe_encoders(&self) -> Vec<EncoderCapability> {
        let codecs = [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1];
        let mut out = Vec::new();
        for backend in EncoderBackend::PROBE_ORDER {
            for codec in codecs {
                let Some(ffmpeg_name) = codec.ffmpeg_encoder_name(backend) else {
                    continue;
                };
                let Ok(c_name) = CString::new(ffmpeg_name) else {
                    continue;
                };
                let mut zero_copy = 0i32;
                let mut err_buf = [0 as c_char; 512];
                let ok = unsafe {
                    ffi::ff_probe_encoder(
                        self.raw,
                        c_name.as_ptr(),
                        1280,
                        720,
                        60,
                        &mut zero_copy,
                        err_buf.as_mut_ptr(),
                        err_buf.len(),
                    )
                };
                out.push(EncoderCapability {
                    backend,
                    codec,
                    ffmpeg_name: ffmpeg_name.to_string(),
                    available: ok != 0,
                    zero_copy_d3d11: zero_copy != 0,
                    detail: if ok != 0 {
                        "Ready (zero-copy D3D11VA)".to_string()
                    } else {
                        read_err_buf(&err_buf)
                    },
                });
            }
        }
        out
    }

    pub fn select_encoder_name(
        &self,
        backend: EncoderBackend,
        codec: VideoCodec,
    ) -> Result<(EncoderBackend, &'static str)> {
        if backend != EncoderBackend::Auto {
            let name = codec
                .ffmpeg_encoder_name(backend)
                .ok_or_else(|| anyhow!("No encoder mapping for {:?} + {:?}", backend, codec))?;
            return Ok((backend, name));
        }

        let mut errors = Vec::new();
        for candidate in EncoderBackend::PROBE_ORDER {
            let Some(name) = codec.ffmpeg_encoder_name(candidate) else {
                continue;
            };
            let c_name = CString::new(name)?;
            let mut zero_copy = 0i32;
            let mut err_buf = [0 as c_char; 512];
            let ok = unsafe {
                ffi::ff_probe_encoder(
                    self.raw,
                    c_name.as_ptr(),
                    1280,
                    720,
                    60,
                    &mut zero_copy,
                    err_buf.as_mut_ptr(),
                    err_buf.len(),
                )
            };
            if ok != 0 {
                return Ok((candidate, name));
            }
            errors.push(format!("{}: {}", name, read_err_buf(&err_buf)));
        }
        Err(anyhow!(
            "No hardware encoder available for {} ({})",
            codec,
            errors.join("; ")
        ))
    }
}

impl Drop for FfmpegHwDevice {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe {
                ffi::ff_hw_device_destroy(self.raw);
            }
            self.raw = std::ptr::null_mut();
        }
    }
}

pub struct HwDeviceLockGuard<'a> {
    dev: &'a FfmpegHwDevice,
}

impl Drop for HwDeviceLockGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            ffi::ff_hw_device_unlock(self.dev.raw);
        }
    }
}

/// Pooled D3D11 NV12/BGRA surface acquired from FFmpeg's hardware frames context.
pub struct AcquiredGpuFrame {
    raw: *mut ffi::FfHwFrame,
    texture: ID3D11Texture2D,
    array_index: u32,
}

unsafe impl Send for AcquiredGpuFrame {}

/// Thread-safe handle to an encoder's D3D11VA hardware frame pool so the capture thread
/// can acquire pooled GPU surfaces while a dedicated video encoder thread owns `FfmpegHwEncoder`.
pub struct FfmpegHwFramePool {
    raw: *mut ffi::FfHwFramePool,
    uses_bgra_input: bool,
}

unsafe impl Send for FfmpegHwFramePool {}
unsafe impl Sync for FfmpegHwFramePool {}

impl FfmpegHwFramePool {
    pub fn uses_bgra_input(&self) -> bool {
        self.uses_bgra_input
    }

    pub fn acquire_gpu_frame(&self) -> Result<AcquiredGpuFrame> {
        let mut tex_ptr: *mut c_void = std::ptr::null_mut();
        let mut array_idx: u32 = 0;
        let mut err_buf = [0 as c_char; 512];
        let raw = unsafe {
            ffi::ff_frame_pool_acquire_frame(
                self.raw,
                &mut tex_ptr,
                &mut array_idx,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if raw.is_null() || tex_ptr.is_null() {
            return Err(anyhow!("{}", read_err_buf(&err_buf)));
        }
        let texture = unsafe {
            let borrowed = ID3D11Texture2D::from_raw_borrowed(&tex_ptr)
                .ok_or_else(|| anyhow!("Acquired D3D11 texture pointer was null"))?;
            borrowed.clone()
        };
        Ok(AcquiredGpuFrame {
            raw,
            texture,
            array_index: array_idx,
        })
    }
}

impl Drop for FfmpegHwFramePool {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe {
                ffi::ff_frame_pool_destroy(self.raw);
            }
            self.raw = std::ptr::null_mut();
        }
    }
}

impl AcquiredGpuFrame {
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    pub fn array_index(&self) -> u32 {
        self.array_index
    }

    fn into_raw(mut self) -> *mut ffi::FfHwFrame {
        let ptr = self.raw;
        self.raw = std::ptr::null_mut();
        ptr
    }
}

impl Drop for AcquiredGpuFrame {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe {
                ffi::ff_hw_frame_discard(self.raw);
            }
            self.raw = std::ptr::null_mut();
        }
    }
}

/// Owned encoded video or audio packet returned by an encoder.
/// Cloning shares the underlying AVBuffer ref-counted payload (zero data copy).
pub struct EncodedPacket {
    raw: *mut ffi::FfPacket,
    pub pts: i64,
    pub dts: i64,
    pub duration: i64,
    pub is_keyframe: bool,
    pub size_bytes: usize,
}

unsafe impl Send for EncodedPacket {}
unsafe impl Sync for EncodedPacket {}

impl Clone for EncodedPacket {
    fn clone(&self) -> Self {
        let raw = unsafe { ffi::ff_packet_clone(self.raw) };
        assert!(!raw.is_null(), "ff_packet_clone failed (out of memory)");
        Self {
            raw,
            pts: self.pts,
            dts: self.dts,
            duration: self.duration,
            is_keyframe: self.is_keyframe,
            size_bytes: self.size_bytes,
        }
    }
}

impl Drop for EncodedPacket {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe {
                ffi::ff_packet_free(self.raw);
            }
            self.raw = std::ptr::null_mut();
        }
    }
}

/// Clean vendor-agnostic video encoder abstraction so NVIDIA, AMD, Intel, or future GPUs slot in cleanly.
pub trait VideoEncoder {
    fn backend(&self) -> EncoderBackend;
    fn codec(&self) -> VideoCodec;
    fn encoder_name(&self) -> &str;
    fn acquire_gpu_frame(&mut self) -> Result<AcquiredGpuFrame>;
    fn encode_frame(
        &mut self,
        frame: AcquiredGpuFrame,
        pts: i64,
        force_keyframe: bool,
    ) -> Result<Vec<EncodedPacket>>;
    fn flush(&mut self) -> Result<Vec<EncodedPacket>>;
}

pub struct FfmpegHwEncoder {
    raw: *mut ffi::FfEncoder,
    backend: EncoderBackend,
    codec: VideoCodec,
    encoder_name: String,
    uses_bgra_input: bool,
}

unsafe impl Send for FfmpegHwEncoder {}

/// Low-level NVENC tuning parameters for hardware encoder creation and benchmarking.
#[derive(Debug, Clone)]
pub struct HwEncoderTuning {
    pub prefer_bgra_for_nvenc: bool,
    pub preset_override: Option<String>,
    pub tune_name: String,
    pub surfaces: u32,
    pub delay: u32,
}

impl Default for HwEncoderTuning {
    fn default() -> Self {
        Self {
            prefer_bgra_for_nvenc: true,
            preset_override: None,
            tune_name: "hq".to_string(),
            surfaces: 24,
            delay: 6,
        }
    }
}

impl FfmpegHwEncoder {
    pub fn open(hw_device: &FfmpegHwDevice, video: &VideoQualityConfig) -> Result<Self> {
        Self::open_with_tuning(hw_device, video, &HwEncoderTuning::default())
    }

    pub fn open_with_bgra_preference(
        hw_device: &FfmpegHwDevice,
        video: &VideoQualityConfig,
        prefer_bgra_for_nvenc: bool,
    ) -> Result<Self> {
        let mut tuning = HwEncoderTuning::default();
        tuning.prefer_bgra_for_nvenc = prefer_bgra_for_nvenc;
        Self::open_with_tuning(hw_device, video, &tuning)
    }

    pub fn open_with_tuning(
        hw_device: &FfmpegHwDevice,
        video: &VideoQualityConfig,
        tuning: &HwEncoderTuning,
    ) -> Result<Self> {
        video.validate()?;
        let resolved = video.effective_codec();
        if let Some(reason) = &resolved.override_reason {
            tracing::warn!("{}", reason);
        }
        let (backend, effective_codec, encoder_name) = match hw_device
            .select_encoder_name(video.encoder_backend, resolved.codec)
        {
            Ok((b, name)) => (b, resolved.codec, name),
            Err(primary_err)
                if video.encoder_backend == EncoderBackend::Auto
                    && resolved.codec != VideoCodec::H264 =>
            {
                tracing::warn!(
                    "Requested codec {} unavailable ({}); falling back automatically to H.264",
                    resolved.codec,
                    primary_err
                );
                let (b, name) = hw_device
                    .select_encoder_name(EncoderBackend::Auto, VideoCodec::H264)
                    .map_err(|fallback_err| {
                        anyhow!("{}; H.264 fallback failed: {}", primary_err, fallback_err)
                    })?;
                (b, VideoCodec::H264, name)
            }
            Err(e) => return Err(e),
        };

        let preset_str = tuning
            .preset_override
            .as_deref()
            .unwrap_or_else(|| video.preset.nvenc_preset_name());
        let c_name = CString::new(encoder_name)?;
        let c_preset = CString::new(preset_str)?;
        let c_tune = CString::new(tuning.tune_name.as_str())?;

        let (rc_mode, qp_or_cq, target_bitrate_kbps, max_bitrate_kbps) = match video.rate_control {
            RateControl::Cqp { qp } => (ffi::FfRateControlMode::Cqp, qp, 0, 0),
            RateControl::CqVbr {
                cq,
                max_bitrate_kbps,
            } => (
                ffi::FfRateControlMode::CqVbr,
                cq,
                0,
                max_bitrate_kbps.unwrap_or(0),
            ),
            RateControl::Vbr {
                target_kbps,
                max_kbps,
            } => (ffi::FfRateControlMode::Vbr, 0, target_kbps, max_kbps),
            RateControl::Cbr { bitrate_kbps } => {
                (ffi::FfRateControlMode::Cbr, 0, bitrate_kbps, bitrate_kbps)
            }
        };

        let gop_size = (video.fps.saturating_mul(video.keyframe_interval_secs.max(1))).max(1);
        let prefer_bgra = if tuning.prefer_bgra_for_nvenc && backend == EncoderBackend::Nvenc {
            1
        } else {
            0
        };
        let cfg = ffi::FfEncoderConfig {
            encoder_name: c_name.as_ptr(),
            preset_name: c_preset.as_ptr(),
            width: video.width,
            height: video.height,
            fps: video.fps,
            gop_size,
            rc_mode,
            qp_or_cq,
            target_bitrate_kbps,
            max_bitrate_kbps,
            prefer_bgra_input: prefer_bgra,
            tune_name: c_tune.as_ptr(),
            surfaces: tuning.surfaces,
            delay: tuning.delay,
        };

        let mut err_buf = [0 as c_char; 512];
        let raw = unsafe {
            ffi::ff_encoder_open(hw_device.raw, &cfg, err_buf.as_mut_ptr(), err_buf.len())
        };
        if raw.is_null() {
            return Err(anyhow!("{}", read_err_buf(&err_buf)));
        }

        let uses_bgra_input = unsafe { ffi::ff_encoder_uses_bgra_input(raw) != 0 };
        tracing::info!(
            "Opened hardware encoder: {} ({}x{} @ {}fps, preset={}, tune={}, rc={:?}, input={}, spatial_aq=0, multipass=disabled, surfaces={}, delay={})",
            encoder_name,
            video.width,
            video.height,
            video.fps,
            preset_str,
            tuning.tune_name,
            video.rate_control,
            if uses_bgra_input { "D3D11_BGRA" } else { "D3D11_NV12" },
            tuning.surfaces,
            tuning.delay,
        );

        Ok(Self {
            raw,
            backend,
            codec: effective_codec,
            encoder_name: encoder_name.to_string(),
            uses_bgra_input,
        })
    }

    pub fn create_frame_pool(&self) -> Result<FfmpegHwFramePool> {
        let mut err_buf = [0 as c_char; 512];
        let raw = unsafe {
            ffi::ff_encoder_create_frame_pool(self.raw, err_buf.as_mut_ptr(), err_buf.len())
        };
        if raw.is_null() {
            return Err(anyhow!("{}", read_err_buf(&err_buf)));
        }
        Ok(FfmpegHwFramePool {
            raw,
            uses_bgra_input: self.uses_bgra_input,
        })
    }

    pub fn uses_bgra_input(&self) -> bool {
        self.uses_bgra_input
    }

    pub fn open_mkv_muxer(&self, output_path: &Path) -> Result<MkvMuxer> {
        MkvMuxer::open_multi(output_path, "matroska", self, &[], &[])
    }

    pub fn open_mp4_muxer(&self, output_path: &Path) -> Result<MkvMuxer> {
        MkvMuxer::open_multi(output_path, "mp4", self, &[], &[])
    }

    pub fn open_mkv_muxer_with_audio(
        &self,
        output_path: &Path,
        audio_encoders: &[&FfmpegAudioEncoder],
        track_titles: &[&str],
    ) -> Result<MkvMuxer> {
        MkvMuxer::open_multi(output_path, "matroska", self, audio_encoders, track_titles)
    }

    pub fn open_mp4_muxer_with_audio(
        &self,
        output_path: &Path,
        audio_encoders: &[&FfmpegAudioEncoder],
        track_titles: &[&str],
    ) -> Result<MkvMuxer> {
        MkvMuxer::open_multi(output_path, "mp4", self, audio_encoders, track_titles)
    }
}

unsafe extern "C" fn collect_packet_cb(
    owned_pkt: *mut ffi::FfPacket,
    meta: *const ffi::FfPacketMeta,
    user_data: *mut c_void,
) {
    if owned_pkt.is_null() || meta.is_null() || user_data.is_null() {
        return;
    }
    let out = &mut *(user_data as *mut Vec<EncodedPacket>);
    let m = *meta;
    out.push(EncodedPacket {
        raw: owned_pkt,
        pts: m.pts,
        dts: m.dts,
        duration: m.duration,
        is_keyframe: m.is_keyframe != 0,
        size_bytes: m.size_bytes.max(0) as usize,
    });
}

impl VideoEncoder for FfmpegHwEncoder {
    fn backend(&self) -> EncoderBackend {
        self.backend
    }

    fn codec(&self) -> VideoCodec {
        self.codec
    }

    fn encoder_name(&self) -> &str {
        &self.encoder_name
    }

    fn acquire_gpu_frame(&mut self) -> Result<AcquiredGpuFrame> {
        let mut tex_ptr: *mut c_void = std::ptr::null_mut();
        let mut array_idx: u32 = 0;
        let mut err_buf = [0 as c_char; 512];
        let raw = unsafe {
            ffi::ff_encoder_acquire_frame(
                self.raw,
                &mut tex_ptr,
                &mut array_idx,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if raw.is_null() || tex_ptr.is_null() {
            return Err(anyhow!("{}", read_err_buf(&err_buf)));
        }
        let texture = unsafe {
            let borrowed = ID3D11Texture2D::from_raw_borrowed(&tex_ptr)
                .ok_or_else(|| anyhow!("Acquired D3D11 texture pointer was null"))?;
            borrowed.clone()
        };
        Ok(AcquiredGpuFrame {
            raw,
            texture,
            array_index: array_idx,
        })
    }

    fn encode_frame(
        &mut self,
        frame: AcquiredGpuFrame,
        pts: i64,
        force_keyframe: bool,
    ) -> Result<Vec<EncodedPacket>> {
        let mut packets = Vec::new();
        let mut err_buf = [0 as c_char; 512];
        let frame_raw = frame.into_raw();
        let ret = unsafe {
            ffi::ff_encoder_encode_frame(
                self.raw,
                frame_raw,
                pts,
                if force_keyframe { 1 } else { 0 },
                collect_packet_cb,
                &mut packets as *mut Vec<EncodedPacket> as *mut c_void,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if ret < 0 {
            return Err(anyhow!("{}", read_err_buf(&err_buf)));
        }
        Ok(packets)
    }

    fn flush(&mut self) -> Result<Vec<EncodedPacket>> {
        let mut packets = Vec::new();
        let mut err_buf = [0 as c_char; 512];
        let ret = unsafe {
            ffi::ff_encoder_flush(
                self.raw,
                collect_packet_cb,
                &mut packets as *mut Vec<EncodedPacket> as *mut c_void,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if ret < 0 {
            return Err(anyhow!("{}", read_err_buf(&err_buf)));
        }
        Ok(packets)
    }
}

impl Drop for FfmpegHwEncoder {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe {
                ffi::ff_encoder_destroy(self.raw);
            }
            self.raw = std::ptr::null_mut();
        }
    }
}

/// LGPL built-in AAC audio encoder (stereo f32 input -> planar FLTP AAC packets).
pub struct FfmpegAudioEncoder {
    raw: *mut ffi::FfAudioEncoder,
    sample_rate: u32,
    channels: u32,
    frame_size: u32,
}

unsafe impl Send for FfmpegAudioEncoder {}

impl FfmpegAudioEncoder {
    pub fn open_aac(sample_rate: u32, channels: u32, bitrate_kbps: u32) -> Result<Self> {
        init_logging_once();
        let mut err_buf = [0 as c_char; 512];
        let raw = unsafe {
            ffi::ff_audio_encoder_open(
                sample_rate,
                channels,
                bitrate_kbps.saturating_mul(1000),
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if raw.is_null() {
            return Err(anyhow!("{}", read_err_buf(&err_buf)));
        }
        let frame_size = unsafe { ffi::ff_audio_encoder_frame_size(raw) };
        Ok(Self {
            raw,
            sample_rate,
            channels,
            frame_size,
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> u32 {
        self.channels
    }

    pub fn frame_size(&self) -> u32 {
        self.frame_size
    }

    /// Encodes one exact AAC frame (`frame_size` frames * `channels` interleaved f32 samples).
    pub fn encode_interleaved_f32(
        &mut self,
        interleaved: &[f32],
        pts_samples: i64,
    ) -> Result<Vec<EncodedPacket>> {
        let expected_len = (self.frame_size * self.channels) as usize;
        anyhow::ensure!(
            interleaved.len() == expected_len,
            "Expected {} interleaved f32 samples ({} frames x {} ch), got {}",
            expected_len,
            self.frame_size,
            self.channels,
            interleaved.len()
        );
        let mut packets = Vec::new();
        let mut err_buf = [0 as c_char; 512];
        let ret = unsafe {
            ffi::ff_audio_encoder_encode_f32(
                self.raw,
                interleaved.as_ptr(),
                self.frame_size,
                pts_samples,
                collect_packet_cb,
                &mut packets as *mut Vec<EncodedPacket> as *mut c_void,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if ret < 0 {
            return Err(anyhow!("{}", read_err_buf(&err_buf)));
        }
        Ok(packets)
    }

    pub fn flush(&mut self) -> Result<Vec<EncodedPacket>> {
        let mut packets = Vec::new();
        let mut err_buf = [0 as c_char; 512];
        let ret = unsafe {
            ffi::ff_audio_encoder_flush(
                self.raw,
                collect_packet_cb,
                &mut packets as *mut Vec<EncodedPacket> as *mut c_void,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if ret < 0 {
            return Err(anyhow!("{}", read_err_buf(&err_buf)));
        }
        Ok(packets)
    }
}

impl Drop for FfmpegAudioEncoder {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe {
                ffi::ff_audio_encoder_destroy(self.raw);
            }
            self.raw = std::ptr::null_mut();
        }
    }
}

/// Thread-safe immutable snapshot of video & audio codec parameters so a background disk-writer
/// thread can open new MKV/MP4 segment muxers without touching active encoder contexts.
pub struct MuxerTemplate {
    raw: *mut ffi::FfMuxerTemplate,
    audio_track_count: u32,
}

unsafe impl Send for MuxerTemplate {}
unsafe impl Sync for MuxerTemplate {}

impl MuxerTemplate {
    pub fn from_encoders(
        enc: &FfmpegHwEncoder,
        audio_encoders: &[&FfmpegAudioEncoder],
        track_titles: &[&str],
    ) -> Result<Self> {
        let aenc_ptrs: Vec<*const ffi::FfAudioEncoder> =
            audio_encoders.iter().map(|e| e.raw as *const _).collect();
        let c_titles: Vec<CString> = (0..audio_encoders.len())
            .map(|i| {
                let title = track_titles.get(i).copied().unwrap_or("");
                CString::new(title).unwrap_or_else(|_| CString::new("").unwrap())
            })
            .collect();
        let title_ptrs: Vec<*const c_char> = c_titles.iter().map(|s| s.as_ptr()).collect();

        let mut err_buf = [0 as c_char; 512];
        let raw = unsafe {
            ffi::ff_muxer_template_create(
                enc.raw,
                if aenc_ptrs.is_empty() {
                    std::ptr::null()
                } else {
                    aenc_ptrs.as_ptr()
                },
                if title_ptrs.is_empty() {
                    std::ptr::null()
                } else {
                    title_ptrs.as_ptr()
                },
                audio_encoders.len() as u32,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if raw.is_null() {
            return Err(anyhow!(
                "Failed to create muxer template: {}",
                read_err_buf(&err_buf)
            ));
        }
        Ok(Self {
            raw,
            audio_track_count: audio_encoders.len() as u32,
        })
    }

    pub fn audio_track_count(&self) -> u32 {
        self.audio_track_count
    }

    pub fn open_mkv_muxer(&self, output_path: &Path) -> Result<MkvMuxer> {
        MkvMuxer::open_from_template(output_path, "matroska", self)
    }

    pub fn open_mp4_muxer(&self, output_path: &Path) -> Result<MkvMuxer> {
        MkvMuxer::open_from_template(output_path, "mp4", self)
    }
}

impl Drop for MuxerTemplate {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe {
                ffi::ff_muxer_template_destroy(self.raw);
            }
            self.raw = std::ptr::null_mut();
        }
    }
}

pub struct MkvMuxer {
    raw: *mut ffi::FfMuxer,
    path: std::path::PathBuf,
    video_packets_written: u64,
    audio_packets_written: u64,
    bytes_written: u64,
    audio_track_count: u32,
}

unsafe impl Send for MkvMuxer {}

impl MkvMuxer {
    pub fn open_from_template(
        output_path: &Path,
        format_name: &str,
        tmpl: &MuxerTemplate,
    ) -> Result<Self> {
        if let Some(parent) = output_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("Failed to create output directory {}", parent.display())
                })?;
            }
        }
        let path_str = output_path
            .to_str()
            .ok_or_else(|| anyhow!("Output path is not valid UTF-8: {}", output_path.display()))?;
        let c_path = CString::new(path_str)?;
        let c_fmt = CString::new(format_name)?;

        let mut err_buf = [0 as c_char; 512];
        let raw = unsafe {
            ffi::ff_muxer_open_from_template(
                c_path.as_ptr(),
                c_fmt.as_ptr(),
                tmpl.raw,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if raw.is_null() {
            return Err(anyhow!(
                "Failed to open muxer for {}: {}",
                output_path.display(),
                read_err_buf(&err_buf)
            ));
        }
        Ok(Self {
            raw,
            path: output_path.to_path_buf(),
            video_packets_written: 0,
            audio_packets_written: 0,
            bytes_written: 0,
            audio_track_count: tmpl.audio_track_count,
        })
    }

    pub fn open_multi(
        output_path: &Path,
        format_name: &str,
        enc: &FfmpegHwEncoder,
        audio_encoders: &[&FfmpegAudioEncoder],
        track_titles: &[&str],
    ) -> Result<Self> {
        if let Some(parent) = output_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("Failed to create output directory {}", parent.display())
                })?;
            }
        }
        let path_str = output_path
            .to_str()
            .ok_or_else(|| anyhow!("Output path is not valid UTF-8: {}", output_path.display()))?;
        let c_path = CString::new(path_str)?;
        let c_fmt = CString::new(format_name)?;

        let aenc_ptrs: Vec<*const ffi::FfAudioEncoder> =
            audio_encoders.iter().map(|e| e.raw as *const _).collect();
        let c_titles: Vec<CString> = (0..audio_encoders.len())
            .map(|i| {
                let title = track_titles.get(i).copied().unwrap_or("");
                CString::new(title).unwrap_or_else(|_| CString::new("").unwrap())
            })
            .collect();
        let title_ptrs: Vec<*const c_char> = c_titles.iter().map(|s| s.as_ptr()).collect();

        let mut err_buf = [0 as c_char; 512];
        let raw = unsafe {
            ffi::ff_muxer_open_multi(
                c_path.as_ptr(),
                c_fmt.as_ptr(),
                enc.raw,
                if aenc_ptrs.is_empty() {
                    std::ptr::null()
                } else {
                    aenc_ptrs.as_ptr()
                },
                if title_ptrs.is_empty() {
                    std::ptr::null()
                } else {
                    title_ptrs.as_ptr()
                },
                audio_encoders.len() as u32,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if raw.is_null() {
            return Err(anyhow!(
                "Failed to open muxer for {}: {}",
                output_path.display(),
                read_err_buf(&err_buf)
            ));
        }
        Ok(Self {
            raw,
            path: output_path.to_path_buf(),
            video_packets_written: 0,
            audio_packets_written: 0,
            bytes_written: 0,
            audio_track_count: audio_encoders.len() as u32,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn packets_written(&self) -> u64 {
        self.video_packets_written
    }

    pub fn audio_packets_written(&self) -> u64 {
        self.audio_packets_written
    }

    pub fn audio_track_count(&self) -> u32 {
        self.audio_track_count
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    pub fn write_packet(&mut self, pkt: &EncodedPacket, pts_offset: i64) -> Result<()> {
        let mut err_buf = [0 as c_char; 512];
        let ret = unsafe {
            ffi::ff_muxer_write_video_packet(
                self.raw,
                pkt.raw,
                pts_offset,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if ret < 0 {
            return Err(anyhow!("{}", read_err_buf(&err_buf)));
        }
        self.video_packets_written += 1;
        self.bytes_written += pkt.size_bytes as u64;
        Ok(())
    }

    pub fn write_audio_packet(
        &mut self,
        audio_track_index: u32,
        pkt: &EncodedPacket,
        pts_offset_samples: i64,
    ) -> Result<()> {
        let mut err_buf = [0 as c_char; 512];
        let ret = unsafe {
            ffi::ff_muxer_write_audio_packet(
                self.raw,
                audio_track_index,
                pkt.raw,
                pts_offset_samples,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if ret < 0 {
            return Err(anyhow!("{}", read_err_buf(&err_buf)));
        }
        self.audio_packets_written += 1;
        self.bytes_written += pkt.size_bytes as u64;
        Ok(())
    }

    pub fn finish(mut self) -> Result<()> {
        let mut err_buf = [0 as c_char; 512];
        let ret = unsafe { ffi::ff_muxer_close(self.raw, err_buf.as_mut_ptr(), err_buf.len()) };
        self.raw = std::ptr::null_mut();
        if ret < 0 {
            return Err(anyhow!("{}", read_err_buf(&err_buf)));
        }
        Ok(())
    }
}

impl Drop for MkvMuxer {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            let mut err_buf = [0 as c_char; 512];
            unsafe {
                let _ = ffi::ff_muxer_close(self.raw, err_buf.as_mut_ptr(), err_buf.len());
            }
            self.raw = std::ptr::null_mut();
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MediaFileInfo {
    pub duration_secs: f64,
    pub fps: f64,
    pub width: u32,
    pub height: u32,
    pub audio_tracks: u32,
    pub video_codec: String,
    pub audio_titles: Vec<String>,
}

pub fn probe_media_file(path: &Path) -> Result<MediaFileInfo> {
    init_logging_once();
    let path_str = path
        .to_str()
        .ok_or_else(|| anyhow!("Non-UTF8 media path: {}", path.display()))?;
    let c_path = CString::new(path_str)?;
    let mut info: ffi::FfMediaInfo = unsafe { std::mem::zeroed() };
    let mut err_buf = [0 as c_char; 512];
    let ret = unsafe {
        ffi::ff_probe_media_info(
            c_path.as_ptr(),
            &mut info,
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    if ret < 0 {
        return Err(anyhow!("{}", read_err_buf(&err_buf)));
    }
    let video_codec = unsafe {
        CStr::from_ptr(info.video_codec.as_ptr())
            .to_string_lossy()
            .into_owned()
    };
    let count = (info.audio_tracks as usize).min(8);
    let mut audio_titles = Vec::with_capacity(count);
    for i in 0..count {
        let t = unsafe {
            CStr::from_ptr(info.audio_titles[i].as_ptr())
                .to_string_lossy()
                .into_owned()
        };
        audio_titles.push(t);
    }
    Ok(MediaFileInfo {
        duration_secs: info.duration_secs,
        fps: info.fps,
        width: info.width,
        height: info.height,
        audio_tracks: info.audio_tracks,
        video_codec,
        audio_titles,
    })
}

pub fn generate_thumbnail_bmp_at_fraction(
    input_media: &Path,
    output_bmp: &Path,
    width: u32,
    height: u32,
    seek_fraction: f64,
    max_seek_secs: f64,
) -> Result<()> {
    init_logging_once();
    if let Some(parent) = output_bmp.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let in_str = input_media
        .to_str()
        .ok_or_else(|| anyhow!("Non-UTF8 input path: {}", input_media.display()))?;
    let out_str = output_bmp
        .to_str()
        .ok_or_else(|| anyhow!("Non-UTF8 output path: {}", output_bmp.display()))?;
    let c_in = CString::new(in_str)?;
    let c_out = CString::new(out_str)?;
    let mut err_buf = [0 as c_char; 512];
    let ret = unsafe {
        ffi::ff_generate_thumbnail_bmp_ex(
            c_in.as_ptr(),
            c_out.as_ptr(),
            width,
            height,
            seek_fraction,
            max_seek_secs,
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    if ret != 0 {
        return Err(anyhow!("{}", read_err_buf(&err_buf)));
    }
    Ok(())
}

pub fn generate_thumbnail_bmp(
    input_media: &Path,
    output_bmp: &Path,
    width: u32,
    height: u32,
) -> Result<()> {
    generate_thumbnail_bmp_at_fraction(input_media, output_bmp, width, height, 1.0 / 6.0, 3.0)
}

/// Extracts a clip video-frame thumbnail from halfway through the clip (50% of duration),
/// falling back cleanly to near-start when duration is unknown or very short.
pub fn generate_clip_thumbnail_bmp(
    input_media: &Path,
    output_bmp: &Path,
    width: u32,
    height: u32,
) -> Result<()> {
    generate_thumbnail_bmp_at_fraction(input_media, output_bmp, width, height, 0.5, 0.0)
}

/// Frame-accurate trim + multi-track audio mix export into a Discord-compatible H.264/AAC MP4 (`+faststart`).
/// Never modifies the source recording file.
pub fn export_trimmed_mp4<F>(
    input_media: &Path,
    output_mp4: &Path,
    start_secs: f64,
    end_secs: f64,
    audio_track_gains: &[f32],
    mut on_progress: F,
) -> Result<()>
where
    F: FnMut(f32),
{
    init_logging_once();
    if let Some(parent) = output_mp4.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    anyhow::ensure!(
        !input_media.eq(output_mp4),
        "Export output path must not overwrite the original recording"
    );

    let in_str = input_media
        .to_str()
        .ok_or_else(|| anyhow!("Non-UTF8 input path"))?;
    let out_str = output_mp4
        .to_str()
        .ok_or_else(|| anyhow!("Non-UTF8 output path"))?;
    let c_in = CString::new(in_str)?;
    let c_out = CString::new(out_str)?;

    unsafe extern "C" fn progress_trampoline<F: FnMut(f32)>(pct: f32, user_data: *mut c_void) {
        if !user_data.is_null() {
            let cb = &mut *(user_data as *mut F);
            cb(pct);
        }
    }

    let mut err_buf = [0 as c_char; 512];
    let ret = unsafe {
        ffi::ff_export_trimmed_mp4(
            c_in.as_ptr(),
            c_out.as_ptr(),
            start_secs,
            end_secs,
            if audio_track_gains.is_empty() {
                std::ptr::null()
            } else {
                audio_track_gains.as_ptr()
            },
            audio_track_gains.len() as u32,
            Some(progress_trampoline::<F>),
            &mut on_progress as *mut F as *mut c_void,
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };
    if ret != 0 {
        return Err(anyhow!("{}", read_err_buf(&err_buf)));
    }
    Ok(())
}
