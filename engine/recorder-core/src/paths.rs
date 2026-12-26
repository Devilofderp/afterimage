use chrono::Local;
use std::path::PathBuf;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{
    FOLDERID_LocalAppData, FOLDERID_Videos, SHGetKnownFolderPath, KF_FLAG_DEFAULT,
};
use windows_core::GUID;

const APP_FOLDER_NAME: &str = "GameRecorder";

fn known_folder_path(folder_id: &GUID) -> Option<PathBuf> {
    unsafe {
        let raw = SHGetKnownFolderPath(folder_id, KF_FLAG_DEFAULT, None).ok()?;
        let s = raw.to_string().ok();
        CoTaskMemFree(Some(raw.0 as *const _));
        s.map(PathBuf::from)
    }
}

/// Resolves the portable default recordings directory:
/// `%USERPROFILE%\Videos\GameRecorder`, falling back to `.\Recordings` next to the executable.
pub fn default_recordings_dir() -> PathBuf {
    if let Some(videos) = known_folder_path(&FOLDERID_Videos) {
        return videos.join(APP_FOLDER_NAME);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join("Recordings");
        }
    }
    PathBuf::from("Recordings")
}

/// Resolves the configuration file path.
/// If a `config.toml` exists next to the executable (portable install), it takes precedence;
/// otherwise `%LOCALAPPDATA%\GameRecorder\config.toml` is used.
pub fn default_config_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let portable = dir.join("config.toml");
            if portable.exists() {
                return portable;
            }
        }
    }
    if let Some(local_app_data) = known_folder_path(&FOLDERID_LocalAppData) {
        return local_app_data.join(APP_FOLDER_NAME).join("config.toml");
    }
    PathBuf::from("config.toml")
}

/// Sanitizes a game or source label for safe Windows filenames.
pub fn sanitize_filename(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    for ch in label.chars() {
        let invalid = matches!(
            ch,
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\0'..='\x1f'
        );
        if invalid {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim().trim_matches('.').trim();
    if trimmed.is_empty() {
        "Recording".to_string()
    } else {
        trimmed.chars().take(64).collect()
    }
}

/// Builds a timestamped MKV session filename, e.g. `Desktop_2026-12-25_16-45-00.mkv`.
pub fn format_session_filename(source_label: &str, sequence_suffix: Option<u32>) -> String {
    let safe = sanitize_filename(source_label);
    let stamp = Local::now().format("%Y-%m-%d_%H-%M-%S");
    match sequence_suffix {
        Some(n) if n > 0 => format!("{}_{}_{:02}.mkv", safe, stamp, n),
        _ => format!("{}_{}.mkv", safe, stamp),
    }
}
