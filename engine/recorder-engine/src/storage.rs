use crate::db::{RecorderDb, RecordingKind};
use anyhow::{anyhow, Result};
use chrono::{DateTime, Duration as ChronoDuration, Local};
use recorder_core::{clips_dir, sessions_dir, StorageConfig};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows_core::HSTRING;

/// Minimum free disk space required on the target drive before opening a new recording segment (512 MB).
pub const MIN_REQUIRED_FREE_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageStatus {
    pub output_dir: String,
    pub drive_available: bool,
    pub drive_free_bytes: u64,
    pub drive_total_bytes: u64,
    pub sessions_bytes: u64,
    pub clips_bytes: u64,
    pub total_used_bytes: u64,
    pub cap_bytes: u64,
    pub session_count: usize,
    pub clip_count: usize,
    pub warning: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct CleanupReport {
    pub deleted_files: Vec<PathBuf>,
    pub freed_bytes: u64,
}

/// Checks if the drive/volume hosting `dir` is mounted and queries its free/total bytes.
pub fn query_drive_space(dir: &Path) -> Option<(u64, u64)> {
    // Walk up to the first existing ancestor (or drive root like `A:\`).
    let mut probe = dir.to_path_buf();
    while !probe.exists() {
        if let Some(parent) = probe.parent() {
            if parent == probe {
                break;
            }
            probe = parent.to_path_buf();
        } else {
            break;
        }
    }
    if !probe.exists() {
        return None;
    }
    let hpath = HSTRING::from(probe.to_string_lossy().as_ref());
    let mut avail = 0u64;
    let mut total = 0u64;
    let mut total_free = 0u64;
    unsafe {
        if GetDiskFreeSpaceExW(
            &hpath,
            Some(&mut avail),
            Some(&mut total),
            Some(&mut total_free),
        )
        .is_ok()
        {
            Some((avail, total))
        } else {
            None
        }
    }
}

/// Verifies the target storage root exists (or can be created) and has at least `min_free_bytes`.
pub fn ensure_storage_writable(base_dir: &Path, min_free_bytes: u64) -> Result<(u64, u64)> {
    let Some((free, total)) = query_drive_space(base_dir) else {
        return Err(anyhow!(
            "Storage drive for '{}' is unavailable (unplugged or disconnected)",
            base_dir.display()
        ));
    };
    if free < min_free_bytes {
        return Err(anyhow!(
            "Low disk space on '{}': {:.1} MB free (minimum {:.0} MB required)",
            base_dir.display(),
            free as f64 / (1024.0 * 1024.0),
            min_free_bytes as f64 / (1024.0 * 1024.0)
        ));
    }
    fs::create_dir_all(sessions_dir(base_dir))?;
    fs::create_dir_all(clips_dir(base_dir))?;
    Ok((free, total))
}

fn dir_media_usage(dir: &Path) -> (u64, usize) {
    let mut bytes = 0u64;
    let mut count = 0usize;
    let Ok(entries) = fs::read_dir(dir) else {
        return (0, 0);
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if matches!(ext.as_str(), "mkv" | "mp4") {
            if let Ok(meta) = entry.metadata() {
                bytes = bytes.saturating_add(meta.len());
                count += 1;
            }
        }
    }
    (bytes, count)
}

pub fn inspect_storage_status(cfg: &StorageConfig) -> StorageStatus {
    let base = cfg.resolved_output_dir();
    let cap_bytes = cfg.max_storage_gb.saturating_mul(1024 * 1024 * 1024);
    let drive = query_drive_space(&base);
    let (drive_available, drive_free_bytes, drive_total_bytes) = match drive {
        Some((f, t)) => (true, f, t),
        None => (false, 0, 0),
    };

    let (sess_bytes, sess_count) = dir_media_usage(&sessions_dir(&base));
    let (clip_bytes, clip_count) = dir_media_usage(&clips_dir(&base));
    // Also count legacy top-level session MKVs if present.
    let (root_bytes, root_count) = dir_media_usage(&base);
    let sessions_bytes = sess_bytes.saturating_add(root_bytes);
    let session_count = sess_count + root_count;
    let total_used_bytes = sessions_bytes.saturating_add(clip_bytes);

    let warning = if !drive_available {
        Some(format!(
            "Recording folder '{}' is offline or unplugged.",
            base.display()
        ))
    } else if drive_free_bytes < MIN_REQUIRED_FREE_BYTES {
        Some(format!(
            "Low free disk space ({:.1} MB remaining).",
            drive_free_bytes as f64 / (1024.0 * 1024.0)
        ))
    } else if !cfg.auto_delete_oldest_sessions && cap_bytes > 0 && total_used_bytes > cap_bytes {
        Some("Storage cap reached and auto-delete is disabled.".to_string())
    } else {
        None
    };

    StorageStatus {
        output_dir: base.to_string_lossy().into_owned(),
        drive_available,
        drive_free_bytes,
        drive_total_bytes,
        sessions_bytes,
        clips_bytes: clip_bytes,
        total_used_bytes,
        cap_bytes,
        session_count,
        clip_count,
        warning,
    }
}

fn is_protected_clip_path(path: &Path, clips_root: &Path) -> bool {
    let p = path.to_string_lossy().to_ascii_lowercase();
    let c = clips_root.to_string_lossy().to_ascii_lowercase();
    if !c.is_empty() && p.starts_with(&c) {
        return true;
    }
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        if name.to_ascii_lowercase().contains("_clip_") {
            return true;
        }
    }
    false
}

/// Enforces `max_storage_gb` and optional `retention_days` when `auto_delete_oldest_sessions` is enabled.
/// IRONCLAD RULE: Clips are NEVER automatically deleted. Active recording files and pinned sessions are also preserved.
pub fn enforce_storage_cleanup(
    cfg: &StorageConfig,
    db: &RecorderDb,
    active_recording_path: Option<&Path>,
) -> Result<CleanupReport> {
    enforce_storage_cleanup_with_cap_bytes(
        cfg,
        db,
        active_recording_path,
        cfg.max_storage_gb.saturating_mul(1024 * 1024 * 1024),
    )
}

/// Core cleanup implementation parameterized by `cap_bytes` so unit tests can verify exact byte thresholds cleanly.
pub fn enforce_storage_cleanup_with_cap_bytes(
    cfg: &StorageConfig,
    db: &RecorderDb,
    active_recording_path: Option<&Path>,
    cap_bytes: u64,
) -> Result<CleanupReport> {
    let mut report = CleanupReport::default();
    if !cfg.auto_delete_oldest_sessions {
        return Ok(report);
    }

    let base = cfg.resolved_output_dir();
    if !base.exists() {
        return Ok(report);
    }
    let clips_root = clips_dir(&base);
    let active_lower = active_recording_path
        .map(|p| p.to_string_lossy().to_ascii_lowercase());

    // Build candidate list of deletable full sessions (oldest first) from DB AND Sessions directory.
    let mut candidates: Vec<(Option<i64>, PathBuf, i64, u64, Option<String>)> = Vec::new();
    for rec in db.list_prunable_sessions_oldest_first()? {
        if rec.kind != RecordingKind::Session || rec.pinned {
            continue;
        }
        let path = PathBuf::from(&rec.file_path);
        if is_protected_clip_path(&path, &clips_root) {
            continue;
        }
        if active_lower.as_deref() == Some(path.to_string_lossy().to_ascii_lowercase().as_str()) {
            continue;
        }
        let ts = DateTime::parse_from_rfc3339(&rec.started_at)
            .map(|dt| dt.timestamp())
            .unwrap_or(0);
        let size = fs::metadata(&path)
            .map(|m| m.len())
            .unwrap_or(rec.file_size_bytes.max(0) as u64);
        candidates.push((Some(rec.id), path, ts, size, rec.thumbnail_path));
    }

    // Also pick up any untracked full session MKV files inside `Sessions\`.
    if let Ok(entries) = fs::read_dir(sessions_dir(&base)) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .unwrap_or_default();
            if ext != "mkv" || is_protected_clip_path(&path, &clips_root) {
                continue;
            }
            let p_lower = path.to_string_lossy().to_ascii_lowercase();
            if active_lower.as_deref() == Some(p_lower.as_str()) {
                continue;
            }
            if candidates
                .iter()
                .any(|c| c.1.to_string_lossy().to_ascii_lowercase() == p_lower)
            {
                continue;
            }
            if let Ok(meta) = entry.metadata() {
                let ts = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                candidates.push((None, path, ts, meta.len(), None));
            }
        }
    }

    candidates.sort_by_key(|c| c.2);

    let mut current_total = inspect_storage_status(cfg).total_used_bytes;
    let retention_cutoff = cfg
        .retention_days
        .filter(|&d| d > 0)
        .map(|days| (Local::now() - ChronoDuration::days(days as i64)).timestamp());

    for (rec_id, path, ts, size, thumb) in candidates {
        let expired = retention_cutoff.is_some_and(|cutoff| ts > 0 && ts < cutoff);
        let over_cap = cap_bytes > 0 && current_total > cap_bytes;
        if !expired && !over_cap {
            break;
        }
        if is_protected_clip_path(&path, &clips_root) {
            continue;
        }
        if path.exists() {
            if let Err(e) = fs::remove_file(&path) {
                tracing::warn!("Failed to prune old session {}: {}", path.display(), e);
                continue;
            }
        }
        if let Some(tp) = thumb {
            let _ = fs::remove_file(tp);
        }
        if let Some(id) = rec_id {
            let _ = db.delete_recording_by_id(id);
        } else {
            let _ = db.delete_recording_by_path(&path);
        }
        current_total = current_total.saturating_sub(size);
        report.freed_bytes = report.freed_bytes.saturating_add(size);
        report.deleted_files.push(path);
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::NewRecordingEntry;

    #[test]
    fn cleanup_deletes_oldest_sessions_only_and_never_deletes_clips() {
        let tmp = std::env::temp_dir().join(format!(
            "pgr_storage_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(sessions_dir(&tmp)).unwrap();
        fs::create_dir_all(clips_dir(&tmp)).unwrap();

        let s1 = sessions_dir(&tmp).join("Game_2026-12-20_10-00-00.mkv");
        let s2 = sessions_dir(&tmp).join("Game_2026-12-21_10-00-00.mkv");
        let s3 = sessions_dir(&tmp).join("Game_2026-12-22_10-00-00.mkv");
        let c1 = clips_dir(&tmp).join("Game_clip_30s_2026-12-19_10-00-00.mp4");

        fs::write(&s1, vec![1u8; 4000]).unwrap();
        fs::write(&s2, vec![2u8; 4000]).unwrap();
        fs::write(&s3, vec![3u8; 4000]).unwrap();
        fs::write(&c1, vec![4u8; 5000]).unwrap();

        let db = RecorderDb::open_in_memory().unwrap();
        for (p, kind, ts, sz) in [
            (&s1, RecordingKind::Session, "2026-12-20T10:00:00+00:00", 4000),
            (&s2, RecordingKind::Session, "2026-12-21T10:00:00+00:00", 4000),
            (&s3, RecordingKind::Session, "2026-12-22T10:00:00+00:00", 4000),
            (&c1, RecordingKind::Clip, "2026-12-19T10:00:00+00:00", 5000),
        ] {
            db.upsert_recording(&NewRecordingEntry {
                file_path: p.clone(),
                kind,
                game_name: "Game".into(),
                started_at: ts.into(),
                ended_at: None,
                duration_secs: 60.0,
                file_size_bytes: sz,
                width: 1920,
                height: 1080,
                fps: 60,
                codec: "h264_nvenc".into(),
                audio_tracks: 5,
                thumbnail_path: None,
            })
            .unwrap();
        }

        let cfg = StorageConfig {
            output_dir: Some(tmp.clone()),
            max_storage_gb: 1,
            auto_delete_oldest_sessions: true,
            retention_days: None,
        };

        // Total is 17000 bytes (12000 sessions + 5000 clip). Cap at 9500 bytes, with s3 active.
        // Should delete s1 and s2 (leaving s3 + c1 = 9000 bytes), NEVER touching c1 or active s3!
        let report =
            enforce_storage_cleanup_with_cap_bytes(&cfg, &db, Some(&s3), 9500).unwrap();
        assert_eq!(report.deleted_files.len(), 2);
        assert!(!s1.exists());
        assert!(!s2.exists());
        assert!(s3.exists(), "active session must never be deleted");
        assert!(c1.exists(), "clips must NEVER be auto-deleted");

        // Now even if cap is 1000 bytes (smaller than clip alone!), clip still MUST survive!
        let report2 =
            enforce_storage_cleanup_with_cap_bytes(&cfg, &db, None, 1000).unwrap();
        assert_eq!(report2.deleted_files.len(), 1); // deletes s3
        assert!(!s3.exists());
        assert!(c1.exists(), "clips must STILL survive even below cap");

        // Verify toggle OFF deletes nothing.
        fs::write(&s1, vec![1u8; 4000]).unwrap();
        let cfg_off = StorageConfig {
            auto_delete_oldest_sessions: false,
            ..cfg
        };
        let report3 =
            enforce_storage_cleanup_with_cap_bytes(&cfg_off, &db, None, 1000).unwrap();
        assert!(report3.deleted_files.is_empty());
        assert!(s1.exists());

        let _ = fs::remove_dir_all(&tmp);
    }
}
