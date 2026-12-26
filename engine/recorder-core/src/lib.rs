pub mod config;
pub mod display;
pub mod encoder_spec;
pub mod paths;

pub use config::{
    AltTabBehavior, AudioConfig, DesktopTarget, OverlayCaptureConfig, OverlayIncludeStrategy,
    RecorderConfig, RecordingConfig, StorageConfig, VideoQualityConfig,
};
pub use display::{
    enumerate_monitors, enumerate_windows, find_monitor_for_window, find_window_by_title_substring,
    get_foreground_window_monitor, get_window_extended_bounds, is_window_minimized, MonitorInfo,
    Rect, WindowInfo,
};
pub use encoder_spec::{
    EncoderBackend, EncoderCapability, EncoderPreset, RateControl, ResolvedVideoCodec, VideoCodec,
    H264_MAX_DIMENSION,
};
pub use paths::{
    default_config_path, default_recordings_dir, format_session_filename, sanitize_filename,
};
