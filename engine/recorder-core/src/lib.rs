pub mod clock;
pub mod config;
pub mod display;
pub mod encoder_spec;
pub mod paths;

pub use clock::{
    qpc_delta_100ns, qpc_delta_samples, qpc_delta_secs, qpc_frequency, qpc_now, qpc_now_100ns,
    qpc_to_100ns,
};
pub use config::{
    AltTabBehavior, AudioAppSource, AudioCaptureMode, AudioConfig, ClipHotkeyBinding,
    DesktopTarget, DetectionConfig, GeneralConfig, HotkeysConfig, KeyboardOverlayConfig,
    KeyboardOverlayStyle, OverlayCaptureConfig, OverlayIncludeStrategy, RecorderConfig,
    RecordingConfig, StorageConfig, VideoQualityConfig,
};
pub use display::{
    enumerate_monitors, enumerate_windows, find_monitor_for_window, find_window_by_title_substring,
    get_foreground_window_info, get_foreground_window_monitor, get_window_extended_bounds,
    get_window_info, is_window_minimized, is_window_valid, query_process_exe_name,
    query_process_exe_path, MonitorInfo, Rect, WindowInfo,
};
pub use encoder_spec::{
    CaptureMethod, EncoderBackend, EncoderCapability, EncoderPreset, GpuAdapterInfo, RateControl,
    ResolvedVideoCodec, VideoCodec, VideoQualityPreset, H264_MAX_DIMENSION,
};
pub use paths::{
    clips_dir, default_config_path, default_data_dir, default_database_path,
    default_engine_log_path, default_recordings_dir, default_thumbnails_dir, format_clip_filename,
    format_session_filename, migrate_legacy_data_dir_if_needed, migrate_legacy_dir,
    sanitize_filename, sessions_dir,
};
