use crate::encoder_spec::{
    resolve_effective_codec, EncoderBackend, EncoderPreset, RateControl, ResolvedVideoCodec,
    VideoCodec,
};
use crate::paths::{default_config_path, default_recordings_dir};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AltTabBehavior {
    /// Keep recording the game until the game closes or is minimized.
    StayUntilClosedOrMinimized,
    /// Switch to the desktop as soon as the game loses focus.
    SwitchOnFocusLoss,
}

impl Default for AltTabBehavior {
    fn default() -> Self {
        Self::StayUntilClosedOrMinimized
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum DesktopTarget {
    Primary,
    ActiveMonitor,
    SpecificMonitor { device_name: String },
    AllMonitors,
}

impl Default for DesktopTarget {
    fn default() -> Self {
        Self::Primary
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayIncludeStrategy {
    /// Use Windows 24H2 IncludeSecondaryWindows where sufficient, or cropped-monitor when full external overlays are required.
    Auto,
    /// Window capture with GraphicsCaptureSession.IncludeSecondaryWindows = true.
    SecondaryWindowsOnly,
    /// Monitor capture cropped to the target window while it is in the foreground (falls back to window capture when covered).
    CroppedMonitorFallback,
}

impl Default for OverlayIncludeStrategy {
    fn default() -> Self {
        Self::Auto
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordingConfig {
    /// Save full sessions automatically.
    pub save_full_sessions: bool,
    /// Keep replay buffer active for hotkey clips.
    pub enable_hotkey_clips: bool,
    /// Always start a new MKV file when switching between a game and the desktop.
    pub split_file_on_source_switch: bool,
    /// Record desktop when no game is running.
    pub desktop_fallback_enabled: bool,
    /// Behavior when alt-tabbing out of a game with desktop mode enabled.
    pub alt_tab_behavior: AltTabBehavior,
    /// Which monitor(s) represent "the desktop".
    pub desktop_target: DesktopTarget,
    /// Preset clip lengths in seconds (Phase 4).
    pub clip_lengths_seconds: Vec<u32>,
}

impl Default for RecordingConfig {
    fn default() -> Self {
        Self {
            save_full_sessions: true,
            enable_hotkey_clips: true,
            split_file_on_source_switch: true,
            desktop_fallback_enabled: false,
            alt_tab_behavior: AltTabBehavior::StayUntilClosedOrMinimized,
            desktop_target: DesktopTarget::Primary,
            clip_lengths_seconds: vec![15, 30, 60, 120, 300],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlayCaptureConfig {
    /// Exclude other applications' separate-window overlays by default; toggle true to include them.
    pub include_third_party_overlays: bool,
    /// Method used when include_third_party_overlays is enabled.
    pub include_strategy: OverlayIncludeStrategy,
    /// Disable the Windows yellow capture border when supported.
    pub hide_capture_border: bool,
}

impl Default for OverlayCaptureConfig {
    fn default() -> Self {
        Self {
            include_third_party_overlays: false,
            include_strategy: OverlayIncludeStrategy::Auto,
            hide_capture_border: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoQualityConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: VideoCodec,
    pub encoder_backend: EncoderBackend,
    pub rate_control: RateControl,
    pub preset: EncoderPreset,
    pub capture_cursor: bool,
    /// Keyframe interval in seconds (default 2s = 120 frames at 60 FPS).
    pub keyframe_interval_secs: u32,
}

impl Default for VideoQualityConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps: 60,
            codec: VideoCodec::H264,
            encoder_backend: EncoderBackend::Auto,
            rate_control: RateControl::Cqp { qp: 23 },
            preset: EncoderPreset::Balanced,
            capture_cursor: true,
            keyframe_interval_secs: 2,
        }
    }
}

impl VideoQualityConfig {
    pub fn effective_codec(&self) -> ResolvedVideoCodec {
        resolve_effective_codec(self.codec, self.width, self.height)
    }

    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            self.width >= 320 && self.width % 2 == 0,
            "Video width must be an even number >= 320 (got {})",
            self.width
        );
        anyhow::ensure!(
            self.height >= 240 && self.height % 2 == 0,
            "Video height must be an even number >= 240 (got {})",
            self.height
        );
        anyhow::ensure!(
            (15..=240).contains(&self.fps),
            "Video FPS must be between 15 and 240 (got {})",
            self.fps
        );
        match self.rate_control {
            RateControl::Cqp { qp } => {
                anyhow::ensure!(qp <= 51, "CQP must be 0..=51 (got {})", qp);
            }
            RateControl::CqVbr { cq, .. } => {
                anyhow::ensure!(cq <= 51, "CQ must be 0..=51 (got {})", cq);
            }
            RateControl::Vbr {
                target_kbps,
                max_kbps,
            } => {
                anyhow::ensure!(target_kbps >= 500, "VBR target bitrate too low");
                anyhow::ensure!(max_kbps >= target_kbps, "VBR max must be >= target");
            }
            RateControl::Cbr { bitrate_kbps } => {
                anyhow::ensure!(bitrate_kbps >= 500, "CBR bitrate too low");
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    /// Custom save folder. None resolves portably to the user's Videos\GameRecorder folder.
    pub output_dir: Option<PathBuf>,
    /// Maximum total storage cap in gigabytes (default 300 GB).
    pub max_storage_gb: u64,
    /// Automatically delete the oldest full session recordings when exceeding the cap.
    /// Saved clips are never automatically deleted.
    pub auto_delete_oldest_sessions: bool,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            output_dir: None,
            max_storage_gb: 300,
            auto_delete_oldest_sessions: true,
        }
    }
}

impl StorageConfig {
    pub fn resolved_output_dir(&self) -> PathBuf {
        self.output_dir
            .clone()
            .unwrap_or_else(default_recordings_dir)
    }

    /// Saved clips are always exempt from automatic storage cleanup.
    pub const fn clips_never_auto_deleted(&self) -> bool {
        true
    }
}

/// Placeholder settings for Phase 2 multi-track audio so config files stay forward-compatible.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    pub enabled: bool,
    pub mic_device_id: Option<String>,
    pub voice_app_executables: Vec<String>,
    /// Always exclude SteelSeriesSonar.exe playback stream to prevent mic echo when Sonar is active.
    pub exclude_sonar_playback: bool,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mic_device_id: None,
            voice_app_executables: vec!["Discord.exe".to_string()],
            exclude_sonar_playback: true,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RecorderConfig {
    pub recording: RecordingConfig,
    pub overlays: OverlayCaptureConfig,
    pub video: VideoQualityConfig,
    pub storage: StorageConfig,
    pub audio: AudioConfig,
}

impl RecorderConfig {
    pub fn load_default() -> Result<Self> {
        let path = default_config_path();
        if path.exists() {
            Self::load_from(&path)
        } else {
            Ok(Self::default())
        }
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file {}", path.display()))?;
        let cfg: Self = toml::from_str(&text)
            .with_context(|| format!("Failed to parse TOML config {}", path.display()))?;
        cfg.video.validate()?;
        Ok(cfg)
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        self.video.validate()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("Failed to create config directory {}", parent.display())
            })?;
        }
        let text = toml::to_string_pretty(self).context("Failed to serialize config to TOML")?;
        fs::write(path, text)
            .with_context(|| format!("Failed to write config file {}", path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_locked_decisions() {
        let cfg = RecorderConfig::default();
        assert!(cfg.recording.save_full_sessions);
        assert!(cfg.recording.enable_hotkey_clips);
        assert!(cfg.recording.split_file_on_source_switch);
        assert_eq!(
            cfg.recording.alt_tab_behavior,
            AltTabBehavior::StayUntilClosedOrMinimized
        );
        assert_eq!(cfg.recording.desktop_target, DesktopTarget::Primary);
        assert!(!cfg.overlays.include_third_party_overlays);
        assert_eq!(cfg.video.width, 1920);
        assert_eq!(cfg.video.height, 1080);
        assert_eq!(cfg.video.fps, 60);
        assert_eq!(cfg.video.codec, VideoCodec::H264);
        assert_eq!(cfg.video.rate_control, RateControl::Cqp { qp: 23 });
        assert_eq!(cfg.storage.max_storage_gb, 300);
        assert!(cfg.storage.auto_delete_oldest_sessions);
        assert!(cfg.storage.clips_never_auto_deleted());
        assert!(cfg.audio.exclude_sonar_playback);
    }

    #[test]
    fn round_trips_toml() {
        let cfg = RecorderConfig::default();
        let text = toml::to_string_pretty(&cfg).unwrap();
        let parsed: RecorderConfig = toml::from_str(&text).unwrap();
        assert_eq!(parsed.video.width, 1920);
        assert_eq!(parsed.storage.max_storage_gb, 300);
    }
}
