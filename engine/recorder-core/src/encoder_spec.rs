use serde::{Deserialize, Serialize};
use std::fmt;

/// H.264 hardware encoders top out at 4096 px wide/tall on consumer GPUs (including NVENC).
pub const H264_MAX_DIMENSION: u32 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
}

impl Default for VideoCodec {
    fn default() -> Self {
        Self::Hevc
    }
}

impl VideoCodec {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC (H.265)",
            Self::Av1 => "AV1",
        }
    }

    pub fn ffmpeg_encoder_name(self, backend: EncoderBackend) -> Option<&'static str> {
        match (self, backend) {
            (Self::H264, EncoderBackend::Nvenc) => Some("h264_nvenc"),
            (Self::Hevc, EncoderBackend::Nvenc) => Some("hevc_nvenc"),
            (Self::Av1, EncoderBackend::Nvenc) => Some("av1_nvenc"),
            (Self::H264, EncoderBackend::Amf) => Some("h264_amf"),
            (Self::Hevc, EncoderBackend::Amf) => Some("hevc_amf"),
            (Self::Av1, EncoderBackend::Amf) => Some("av1_amf"),
            (Self::H264, EncoderBackend::Qsv) => Some("h264_qsv"),
            (Self::Hevc, EncoderBackend::Qsv) => Some("hevc_qsv"),
            (Self::Av1, EncoderBackend::Qsv) => Some("av1_qsv"),
            (Self::H264, EncoderBackend::MediaFoundation) => Some("h264_mf"),
            (Self::Hevc, EncoderBackend::MediaFoundation) => Some("hevc_mf"),
            (Self::Av1, EncoderBackend::MediaFoundation) => Some("av1_mf"),
            (_, EncoderBackend::Auto) => None,
        }
    }
}

impl fmt::Display for VideoCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.display_name())
    }
}

/// Hardware encoder backend abstraction. Auto probes available GPU hardware in priority order
/// so NVIDIA, AMD, Intel, and future GPUs work cleanly without code changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncoderBackend {
    Auto,
    Nvenc,
    Amf,
    Qsv,
    MediaFoundation,
}

impl Default for EncoderBackend {
    fn default() -> Self {
        Self::Auto
    }
}

impl EncoderBackend {
    /// Concrete hardware backends in preferred probe order for Auto selection.
    pub const PROBE_ORDER: [EncoderBackend; 4] = [
        EncoderBackend::Nvenc,
        EncoderBackend::Amf,
        EncoderBackend::Qsv,
        EncoderBackend::MediaFoundation,
    ];

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Auto => "Auto (Best Hardware)",
            Self::Nvenc => "NVIDIA NVENC",
            Self::Amf => "AMD AMF",
            Self::Qsv => "Intel Quick Sync",
            Self::MediaFoundation => "Windows Media Foundation",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum RateControl {
    /// Constant Quantization Parameter (NVENC constqp).
    Cqp { qp: u32 },
    /// Constant Quality VBR (target quality with optional peak bitrate cap).
    CqVbr {
        cq: u32,
        max_bitrate_kbps: Option<u32>,
    },
    /// Variable bitrate with target and max kbps. Portable default is 15 Mbps target / 22.5 Mbps peak.
    Vbr { target_kbps: u32, max_kbps: u32 },
    /// Constant bitrate in kbps.
    Cbr { bitrate_kbps: u32 },
}

impl Default for RateControl {
    fn default() -> Self {
        Self::Vbr {
            target_kbps: 15_000,
            max_kbps: 22_500,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoQualityPreset {
    Low,
    Medium,
    High,
    Ultra,
    Custom,
}

impl Default for VideoQualityPreset {
    fn default() -> Self {
        Self::High
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMethod {
    /// Uses DXGI Desktop Duplication for monitors & overlay-included foreground games,
    /// and zero-starvation WGC for overlay-excluded windows (with DXGI fullscreen fallback).
    Auto,
    /// Always use Windows Graphics Capture (WGC).
    Wgc,
    /// Always use DXGI Desktop Duplication on the target monitor (cropped for windowed games).
    DxgiDesktopDuplication,
}

impl Default for CaptureMethod {
    fn default() -> Self {
        Self::Auto
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpuAdapterInfo {
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub dedicated_vram_mb: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncoderPreset {
    Fast,
    Balanced,
    Quality,
}

impl Default for EncoderPreset {
    fn default() -> Self {
        Self::Balanced
    }
}

impl EncoderPreset {
    pub fn nvenc_preset_name(self) -> &'static str {
        match self {
            Self::Fast => "p2",
            Self::Balanced => "p4",
            Self::Quality => "p6",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncoderCapability {
    pub backend: EncoderBackend,
    pub codec: VideoCodec,
    pub ffmpeg_name: String,
    pub available: bool,
    pub zero_copy_d3d11: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedVideoCodec {
    pub codec: VideoCodec,
    pub override_reason: Option<String>,
}

/// Resolves the effective codec for the requested output dimensions.
/// Enforces HEVC when H.264 is selected and width or height exceeds 4096 px (e.g., triple-monitor capture).
pub fn resolve_effective_codec(
    requested: VideoCodec,
    output_width: u32,
    output_height: u32,
) -> ResolvedVideoCodec {
    if requested == VideoCodec::H264
        && (output_width > H264_MAX_DIMENSION || output_height > H264_MAX_DIMENSION)
    {
        ResolvedVideoCodec {
            codec: VideoCodec::Hevc,
            override_reason: Some(format!(
                "Output size {}x{} exceeds H.264 limit of {} px; switched automatically to HEVC",
                output_width, output_height, H264_MAX_DIMENSION
            )),
        }
    } else {
        ResolvedVideoCodec {
            codec: requested,
            override_reason: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_hevc_over_4096_width() {
        let r = resolve_effective_codec(VideoCodec::H264, 5760, 1080);
        assert_eq!(r.codec, VideoCodec::Hevc);
        assert!(r.override_reason.is_some());
    }

    #[test]
    fn keeps_h264_at_1080p() {
        let r = resolve_effective_codec(VideoCodec::H264, 1920, 1080);
        assert_eq!(r.codec, VideoCodec::H264);
        assert!(r.override_reason.is_none());
    }

    #[test]
    fn keeps_av1_over_4096_width() {
        let r = resolve_effective_codec(VideoCodec::Av1, 5760, 1080);
        assert_eq!(r.codec, VideoCodec::Av1);
        assert!(r.override_reason.is_none());
    }
}
