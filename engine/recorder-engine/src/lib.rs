pub mod auto_recorder;
pub mod autostart;
pub mod capture_worker;
pub mod db;
pub mod detection;
pub mod game_matcher;
pub mod hotkeys;
pub mod ipc;
pub mod power;
pub mod replay;
pub mod storage;
pub mod tray;

pub use auto_recorder::{
    build_desktop_source_spec, resolve_next_target, AutoRecorder, DesiredTarget,
    EngineStatusSnapshot, GameTarget,
};
pub use autostart::{is_start_with_windows_enabled, set_start_with_windows};
pub use capture_worker::{CaptureWorker, LiveCaptureSnapshot, PreparedClipWrite};
pub use db::{
    compare_recordings_newest_first, parse_timestamp_from_filename_stem, GamePlaytimeStat,
    NewRecordingEntry, PlaySessionRecord, RecorderDb, RecordingEntry, RecordingKind,
};
pub use detection::{WinEventWatcher, WindowEvent, WindowEventKind};
pub use game_matcher::{
    parse_steam_library_folders_vdf, DetectedGame, DiscoveredLibraries, GameMatcher,
};
pub use hotkeys::{
    play_clip_saved_chime, GlobalHotkeyManager, HotkeyRegistrationStatus, HotkeyTrigger,
};
pub use ipc::{send_ipc_request, IpcRequest, IpcResponse, IpcServer, PendingIpcCall, IPC_PIPE_NAME};
pub use power::{SystemEvent, SystemEventWatcher};
pub use replay::{
    prepare_clip_write, write_clip_snapshot, ClipSnapshot, ReplayBuffer, ReplayBufferStats,
    SavedClipInfo, SharedReplayBuffer,
};
pub use storage::{
    enforce_storage_cleanup, enforce_storage_cleanup_with_cap_bytes, ensure_storage_writable,
    inspect_storage_status, query_drive_space, CleanupReport, StorageStatus,
    MIN_REQUIRED_FREE_BYTES,
};
pub use tray::{TrayCommand, TrayController, TrayIconState, TrayVisualState};
