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
    /// Optional DXGI GPU adapter name; None selects the default primary hardware GPU.
    pub gpu_adapter: Option<String>,
    /// Optional preferred capture monitor device name (e.g. `\\.\DISPLAY1`); None selects Primary.
    pub preferred_monitor: Option<String>,
    pub capture_cursor: bool,
    /// Keyframe interval in seconds (default 2s = 120 frames at 60 FPS).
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
            rate_control: RateControl::Vbr {
                target_kbps: 15_000,
                max_kbps: 22_500,
            },
            preset: EncoderPreset::Balanced,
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
    /// Custom save folder. None resolves portably to the user's Videos\Afterimage folder.
    pub output_dir: Option<PathBuf>,
    /// Maximum total storage cap in gigabytes (default 300 GB).
    pub max_storage_gb: u64,
    /// Automatically delete oldest unpinned recordings when exceeding the cap or retention window.
    pub auto_delete_oldest_sessions: bool,
    /// Optional retention window in days for full session recordings (None = keep until cap).
    pub retention_days: Option<u32>,
    /// When true, saved clips count toward `max_storage_gb` and oldest unpinned clips may be
    /// auto-deleted after unpinned sessions if still over cap. Defaults to false.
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

    /// Returns true when saved clips are exempt from automatic storage cleanup.
    pub const fn clips_never_auto_deleted(&self) -> bool {
        !self.include_clips_in_storage_limit
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioCaptureMode {
    /// Capture Game + customizable per-app process loopback sources on separate tracks.
    SplitByProcess,
    /// Capture all PC playback audio from the selected output device (or Windows default).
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
    /// Per-source volume multiplier applied in Full Mix (0.0..=2.0, 1.0 = 100%).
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
    /// When true, records each source on its own isolated audio track alongside Track 1 Full Mix.
    pub multiple_audio_tracks: bool,
    /// Selected render/output device ID or friendly name for All PC Audio mode; None = System Default.
    pub output_device_id: Option<String>,
    /// Output playback gain multiplier in All PC Audio mode (1.0 = 100%).
    pub output_gain: f32,
    /// Selected microphone device ID or friendly name; None = System Default.
    pub mic_device_id: Option<String>,
    /// Customizable per-application sources captured in Split by Process mode.
    pub app_sources: Vec<AudioAppSource>,
    /// Legacy voice app list preserved for backward config migration.
    pub voice_app_executables: Vec<String>,
    /// Always exclude SteelSeriesSonar.exe playback stream to prevent mic echo when Sonar is active.
    pub exclude_sonar_playback: bool,
    pub sample_rate: u32,
    pub bitrate_kbps: u32,
    pub record_mic: bool,
    pub record_game: bool,
    pub record_voice: bool,
    pub record_desktop: bool,
    /// Optional per-track gain multipliers applied in Track 1 Full Mix (1.0 = unity).
    pub mic_gain: f32,
    pub game_gain: f32,
    pub voice_gain: f32,
    pub desktop_gain: f32,
    /// Smooth zero-latency microphone noise gate.
    pub mic_noise_gate_enabled: bool,
    /// Noise gate open threshold in dBFS (-80.0..=-10.0, default -50.0 dB).
    pub mic_noise_gate_threshold_db: f32,
    /// Real-time spectral noise suppression with compensated latency (0 ms net A/V offset).
    pub mic_noise_suppression_enabled: bool,
    /// Fine-tune audio sync offset in milliseconds (-500..=+500 ms, default 0).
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
    /// Returns normalized per-application sources for Split by Process mode, preserving
    /// any executables from legacy `voice_app_executables` not already present.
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
    /// Hard RAM cap for the in-memory GOP replay buffer (default 768 MB).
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct KeyboardOverlayConfig {
    /// Show the transparent click-through overlay live on screen (excluded from capture via WDA_EXCLUDEFROMCAPTURE).
    pub show_on_screen: bool,
    /// Composite the keyboard overlay directly into recorded frames in the GPU pipeline.
    pub burn_into_recording: bool,
    /// Hide the keyboard overlay while recording desktop mode so typed passwords never appear.
    pub disable_in_desktop_mode: bool,
    pub style: KeyboardOverlayStyle,
    /// Horizontal anchor as fraction of screen width (0.0..1.0).
    pub position_x_pct: f32,
    /// Vertical anchor as fraction of screen height (0.0..1.0).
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
            RateControl::Vbr {
                target_kbps: 15_000,
                max_kbps: 22_500,
            }
        );
        assert_eq!(cfg.video.quality_preset, VideoQualityPreset::High);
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
