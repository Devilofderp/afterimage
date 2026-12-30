use crate::encoder_spec::{
    resolve_effective_codec, CaptureMethod, EncoderBackend, EncoderPreset, RateControl,
    ResolvedVideoCodec, VideoCodec, VideoQualityPreset,
};
use crate::paths::{default_config_path, default_recordings_dir};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AltTabBehavior {
    StayUntilClosedOrMinimized,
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
    Auto,
    SecondaryWindowsOnly,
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
    pub save_full_sessions: bool,
    pub enable_hotkey_clips: bool,
    pub split_file_on_source_switch: bool,
    pub desktop_fallback_enabled: bool,
    pub alt_tab_behavior: AltTabBehavior,
    pub desktop_target: DesktopTarget,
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
    pub include_third_party_overlays: bool,
    pub include_strategy: OverlayIncludeStrategy,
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
    pub quality_preset: VideoQualityPreset,
    pub native_resolution: bool,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: VideoCodec,
    pub encoder_backend: EncoderBackend,
    pub rate_control: RateControl,
    pub preset: EncoderPreset,
    pub capture_method: CaptureMethod,
    pub gpu_adapter: Option<String>,
    pub preferred_monitor: Option<String>,
    pub capture_cursor: bool,
    pub keyframe_interval_secs: u32,
}

impl Default for VideoQualityConfig {
    fn default() -> Self {
        Self {
            quality_preset: VideoQualityPreset::High,
            native_resolution: false,
            width: 1920,
            height: 1080,
            fps: 60,
            codec: VideoCodec::Hevc,
            encoder_backend: EncoderBackend::Auto,
            rate_control: RateControl::default(),
            preset: EncoderPreset::Quality,
            capture_method: CaptureMethod::Auto,
            gpu_adapter: None,
            preferred_monitor: None,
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
    pub output_dir: Option<PathBuf>,
    pub max_storage_gb: u64,
    pub auto_delete_oldest_sessions: bool,
    pub retention_days: Option<u32>,
    #[serde(default)]
    pub include_clips_in_storage_limit: bool,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            output_dir: None,
            max_storage_gb: 300,
            auto_delete_oldest_sessions: true,
            retention_days: None,
            include_clips_in_storage_limit: false,
        }
    }
}

impl StorageConfig {
    pub fn resolved_output_dir(&self) -> PathBuf {
        self.output_dir
            .clone()
            .unwrap_or_else(default_recordings_dir)
    }

    pub const fn clips_never_auto_deleted(&self) -> bool {
        !self.include_clips_in_storage_limit
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioCaptureMode {
    SplitByProcess,
    AllPcAudio,
}

impl Default for AudioCaptureMode {
    fn default() -> Self {
        Self::SplitByProcess
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioAppSource {
    pub executable: String,
    pub enabled: bool,
    pub volume: f32,
}

impl Default for AudioAppSource {
    fn default() -> Self {
        Self {
            executable: String::new(),
            enabled: true,
            volume: 1.0,
        }
    }
}

impl AudioAppSource {
    pub fn display_title(&self) -> String {
        let trimmed = self.executable.trim();
        let stem = trimmed
            .strip_suffix(".exe")
            .or_else(|| trimmed.strip_suffix(".EXE"))
            .unwrap_or(trimmed);
        if stem.is_empty() {
            "App".to_string()
        } else {
            stem.to_string()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    pub enabled: bool,
    pub capture_mode: AudioCaptureMode,
    pub multiple_audio_tracks: bool,
    pub output_device_id: Option<String>,
    pub output_gain: f32,
    pub mic_device_id: Option<String>,
    pub app_sources: Vec<AudioAppSource>,
    pub voice_app_executables: Vec<String>,
    pub exclude_sonar_playback: bool,
    pub sample_rate: u32,
    pub bitrate_kbps: u32,
    pub record_mic: bool,
    pub record_game: bool,
    pub record_voice: bool,
    pub record_desktop: bool,
    pub mic_gain: f32,
    pub game_gain: f32,
    pub voice_gain: f32,
    pub desktop_gain: f32,
    pub mic_noise_gate_enabled: bool,
    pub mic_noise_gate_threshold_db: f32,
    pub mic_noise_suppression_enabled: bool,
    pub sync_offset_ms: i32,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            capture_mode: AudioCaptureMode::SplitByProcess,
            multiple_audio_tracks: true,
            output_device_id: None,
            output_gain: 1.0,
            mic_device_id: None,
            app_sources: vec![
                AudioAppSource {
                    executable: "Discord.exe".to_string(),
                    enabled: true,
                    volume: 1.0,
                },
                AudioAppSource {
                    executable: "Spotify.exe".to_string(),
                    enabled: true,
                    volume: 1.0,
                },
            ],
            voice_app_executables: vec!["Discord.exe".to_string()],
            exclude_sonar_playback: true,
            sample_rate: 48_000,
            bitrate_kbps: 192,
            record_mic: true,
            record_game: true,
            record_voice: true,
            record_desktop: true,
            mic_gain: 1.0,
            game_gain: 1.0,
            voice_gain: 1.0,
            desktop_gain: 1.0,
            mic_noise_gate_enabled: false,
            mic_noise_gate_threshold_db: -50.0,
            mic_noise_suppression_enabled: false,
            sync_offset_ms: 0,
        }
    }
}

impl AudioConfig {
    pub fn effective_app_sources(&self) -> Vec<AudioAppSource> {
        let mut out: Vec<AudioAppSource> = self
            .app_sources
            .iter()
            .filter(|s| !s.executable.trim().is_empty())
            .cloned()
            .collect();
        for legacy in &self.voice_app_executables {
            let trimmed = legacy.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !out
                .iter()
                .any(|s| s.executable.eq_ignore_ascii_case(trimmed))
            {
                out.push(AudioAppSource {
                    executable: trimmed.to_string(),
                    enabled: self.record_voice,
                    volume: self.voice_gain.clamp(0.0, 2.0),
                });
            }
        }
        out
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DetectionConfig {
    pub scan_steam_libraries: bool,
    pub scan_riot_games: bool,
    pub scan_epic_games: bool,
    pub custom_game_folders: Vec<PathBuf>,
    pub always_record: Vec<String>,
    pub never_record: Vec<String>,
}

impl Default for DetectionConfig {
    fn default() -> Self {
        Self {
            scan_steam_libraries: true,
            scan_riot_games: true,
            scan_epic_games: true,
            custom_game_folders: Vec::new(),
            always_record: Vec::new(),
            never_record: Vec::new(),
        }
    }
}

/// Win32 modifier bitmask compatible with RegisterHotKey (MOD_ALT=1, MOD_CONTROL=2, MOD_SHIFT=4, MOD_WIN=8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipHotkeyBinding {
    pub duration_secs: u32,
    pub modifiers: u32,
    pub vk_code: u32,
    pub display: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeysConfig {
    pub bindings: Vec<ClipHotkeyBinding>,
    pub replay_buffer_max_mb: u32,
    pub sound_confirmation: bool,
    pub toast_confirmation: bool,
}

impl Default for HotkeysConfig {
    fn default() -> Self {
        // MOD_ALT = 0x0001; VK_F6 = 0x75 .. VK_F10 = 0x79
        Self {
            bindings: vec![
                ClipHotkeyBinding {
                    duration_secs: 15,
                    modifiers: 0x0001,
                    vk_code: 0x75,
                    display: "Alt+F6".to_string(),
                    enabled: true,
                },
                ClipHotkeyBinding {
                    duration_secs: 30,
                    modifiers: 0x0001,
                    vk_code: 0x76,
                    display: "Alt+F7".to_string(),
                    enabled: true,
                },
                ClipHotkeyBinding {
                    duration_secs: 60,
                    modifiers: 0x0001,
                    vk_code: 0x77,
                    display: "Alt+F8".to_string(),
                    enabled: true,
                },
                ClipHotkeyBinding {
                    duration_secs: 120,
                    modifiers: 0x0001,
                    vk_code: 0x78,
                    display: "Alt+F9".to_string(),
                    enabled: true,
                },
                ClipHotkeyBinding {
                    duration_secs: 300,
                    modifiers: 0x0001,
                    vk_code: 0x79,
                    display: "Alt+F10".to_string(),
                    enabled: true,
                },
            ],
            replay_buffer_max_mb: 768,
            sound_confirmation: true,
            toast_confirmation: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyboardOverlayStyle {
    ObsidianCrimson,
    MinimalGlass,
    CompactKeys,
}

impl Default for KeyboardOverlayStyle {
    fn default() -> Self {
        Self::ObsidianCrimson
    }
}

impl KeyboardOverlayStyle {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::ObsidianCrimson => "Obsidian Crimson",
            Self::MinimalGlass => "Minimal Glass",
            Self::CompactKeys => "Compact Keys",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeyboardOverlayConfig {
    pub show_on_screen: bool,
    pub burn_into_recording: bool,
    pub disable_in_desktop_mode: bool,
    pub style: KeyboardOverlayStyle,
    pub position_x_pct: f32,
    pub position_y_pct: f32,
    pub scale: f32,
    pub opacity: f32,
}

impl Default for KeyboardOverlayConfig {
    fn default() -> Self {
        Self {
            show_on_screen: false,
            burn_into_recording: false,
            disable_in_desktop_mode: true,
            style: KeyboardOverlayStyle::ObsidianCrimson,
            position_x_pct: 0.03,
            position_y_pct: 0.78,
            scale: 1.0,
            opacity: 0.92,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub start_with_windows: bool,
    pub minimize_to_tray: bool,
    pub show_tray_notifications: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            start_with_windows: false,
            minimize_to_tray: true,
            show_tray_notifications: true,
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
    pub detection: DetectionConfig,
    pub hotkeys: HotkeysConfig,
    pub keyboard_overlay: KeyboardOverlayConfig,
    pub general: GeneralConfig,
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

    pub fn save_default(&self) -> Result<PathBuf> {
        let path = default_config_path();
        self.save_to(&path)?;
        Ok(path)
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
        assert_eq!(cfg.video.codec, VideoCodec::Hevc);
        assert_eq!(
            cfg.video.rate_control,
            RateControl::CqVbr {
                cq: 19,
                max_bitrate_kbps: Some(50_000),
            }
        );
        assert_eq!(cfg.video.quality_preset, VideoQualityPreset::High);
        assert_eq!(cfg.video.preset, EncoderPreset::Quality);
        assert_eq!(cfg.video.preset.nvenc_preset_name(), "p6");
        assert_eq!(cfg.video.capture_method, CaptureMethod::Auto);
        assert_eq!(cfg.storage.max_storage_gb, 300);
        assert!(cfg.storage.auto_delete_oldest_sessions);
        assert!(!cfg.storage.include_clips_in_storage_limit);
        assert!(cfg.storage.clips_never_auto_deleted());
        assert!(cfg.audio.enabled);
        assert_eq!(cfg.audio.capture_mode, AudioCaptureMode::SplitByProcess);
        assert!(cfg.audio.multiple_audio_tracks);
        assert_eq!(cfg.audio.app_sources.len(), 2);
        assert_eq!(cfg.audio.sync_offset_ms, 0);
        assert!(cfg.audio.exclude_sonar_playback);
        assert_eq!(cfg.hotkeys.bindings.len(), 5);
        assert_eq!(cfg.hotkeys.replay_buffer_max_mb, 768);
        assert!(cfg.keyboard_overlay.disable_in_desktop_mode);
        assert!(!cfg.general.start_with_windows);
    }

    #[test]
    fn migrates_legacy_toml_without_new_fields() {
        let legacy = r#"
[video]
width = 1920
height = 1080
fps = 60
codec = "h264"
[video.rate_control]
mode = "cqp"
qp = 23

[audio]
enabled = true
voice_app_executables = ["Discord.exe", "TeamSpeak.exe"]
"#;
        let parsed: RecorderConfig = toml::from_str(legacy).unwrap();
        assert_eq!(parsed.video.codec, VideoCodec::H264);
        assert_eq!(parsed.video.capture_method, CaptureMethod::Auto);
        assert_eq!(parsed.audio.capture_mode, AudioCaptureMode::SplitByProcess);
        assert!(parsed.audio.multiple_audio_tracks);
        let eff = parsed.audio.effective_app_sources();
        assert!(eff.iter().any(|s| s.executable == "Discord.exe"));
        assert!(eff.iter().any(|s| s.executable == "TeamSpeak.exe"));
    }

    #[test]
    fn round_trips_toml() {
        let cfg = RecorderConfig::default();
        let text = toml::to_string_pretty(&cfg).unwrap();
        let parsed: RecorderConfig = toml::from_str(&text).unwrap();
        assert_eq!(parsed.video.width, 1920);
        assert_eq!(parsed.storage.max_storage_gb, 300);
        assert_eq!(parsed.hotkeys.bindings.len(), 5);
        assert_eq!(parsed.keyboard_overlay.style, KeyboardOverlayStyle::ObsidianCrimson);
    }
}
