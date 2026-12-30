use chrono::Local;
use std::path::{Path, PathBuf};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{
    FOLDERID_LocalAppData, FOLDERID_Videos, SHGetKnownFolderPath, KF_FLAG_DEFAULT,
};
use windows_core::GUID;

const APP_FOLDER_NAME: &str = "Afterimage";
const LEGACY_APP_FOLDER_NAME: &str = "GameRecorder";

fn known_folder_path(folder_id: &GUID) -> Option<PathBuf> {
    unsafe {
        let raw = SHGetKnownFolderPath(folder_id, KF_FLAG_DEFAULT, None).ok()?;
        let s = raw.to_string().ok();
        CoTaskMemFree(Some(raw.0 as *const _));
        s.map(PathBuf::from)
    }
}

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

pub fn default_data_dir() -> PathBuf {
    if is_portable_data_mode() {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                return dir.to_path_buf();
            }
        }
    }
    if let Some(local_app_data) = known_folder_path(&FOLDERID_LocalAppData) {
        return local_app_data.join(APP_FOLDER_NAME);
    }
    PathBuf::from(".")
}

fn is_portable_data_mode() -> bool {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join("config.toml").exists() || dir.join("portable.flag").exists();
        }
    }
    false
}

pub fn migrate_legacy_data_dir_if_needed() -> bool {
    if is_portable_data_mode() {
        return false;
    }
    let Some(local_app_data) = known_folder_path(&FOLDERID_LocalAppData) else {
        return false;
    };
    let legacy_dir = local_app_data.join(LEGACY_APP_FOLDER_NAME);
    let target_dir = local_app_data.join(APP_FOLDER_NAME);
    migrate_legacy_dir(&legacy_dir, &target_dir).unwrap_or(false)
}

pub fn migrate_legacy_dir(legacy_dir: &Path, target_dir: &Path) -> std::io::Result<bool> {
    if target_dir.exists() || !legacy_dir.is_dir() {
        return Ok(false);
    }

    let files_to_copy = [
        "config.toml",
        "recorder.db",
        "recorder.db-wal",
        "recorder.db-shm",
    ];
    let has_any = files_to_copy.iter().any(|name| legacy_dir.join(name).is_file());
    if !has_any {
        return Ok(false);
    }

    std::fs::create_dir_all(target_dir)?;
    let mut copied_any = false;
    for name in files_to_copy {
        let src = legacy_dir.join(name);
        if src.is_file() {
            let dst = target_dir.join(name);
            std::fs::copy(&src, &dst)?;
            copied_any = true;
        }
    }
    Ok(copied_any)
}

pub fn default_config_path() -> PathBuf {
    default_data_dir().join("config.toml")
}

pub fn default_database_path() -> PathBuf {
    default_data_dir().join("recorder.db")
}

pub fn default_thumbnails_dir() -> PathBuf {
    default_data_dir().join("thumbnails")
}

pub fn default_engine_log_path() -> PathBuf {
    default_data_dir().join("engine.log")
}

pub fn sessions_dir(base: &Path) -> PathBuf {
    base.join("Sessions")
}

pub fn clips_dir(base: &Path) -> PathBuf {
    base.join("Clips")
}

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

pub fn format_session_filename(source_label: &str, sequence_suffix: Option<u32>) -> String {
    let safe = sanitize_filename(source_label);
    let stamp = Local::now().format("%Y-%m-%d_%H-%M-%S");
    match sequence_suffix {
        Some(n) if n > 0 => format!("{}_{}_{:02}.mkv", safe, stamp, n),
        _ => format!("{}_{}.mkv", safe, stamp),
    }
}

pub fn format_clip_filename(source_label: &str, duration_secs: u32) -> String {
    let safe = sanitize_filename(source_label);
    let stamp = Local::now().format("%Y-%m-%d_%H-%M-%S");
    format!("{}_clip_{}s_{}.mp4", safe, duration_secs, stamp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_legacy_config_and_db_once() {
        let root = std::env::temp_dir().join(format!(
            "afterimage_mig_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let legacy = root.join("GameRecorder");
        let target = root.join("Afterimage");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("config.toml"), "max_storage_gb = 300\n").unwrap();
        std::fs::write(legacy.join("recorder.db"), b"sqlite-placeholder").unwrap();

        assert!(migrate_legacy_dir(&legacy, &target).unwrap());
        assert_eq!(
            std::fs::read_to_string(target.join("config.toml")).unwrap(),
            "max_storage_gb = 300\n"
        );
        assert_eq!(
            std::fs::read(target.join("recorder.db")).unwrap(),
            b"sqlite-placeholder"
        );

        std::fs::write(target.join("config.toml"), "max_storage_gb = 500\n").unwrap();
        assert!(!migrate_legacy_dir(&legacy, &target).unwrap());
        assert_eq!(
            std::fs::read_to_string(target.join("config.toml")).unwrap(),
            "max_storage_gb = 500\n"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
