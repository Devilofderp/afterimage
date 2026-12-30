#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use anyhow::Result;
use chrono::Local;
use parking_lot::Mutex;
use recorder_audio::{enumerate_capture_devices, enumerate_render_devices};
use recorder_capture::{
    current_pressed_key_mask, ensure_winrt_initialized, enumerate_gpu_adapters, GpuContext,
    OnScreenKeyboardWindow, RawInputKeyTracker,
};
use recorder_core::{
    clips_dir, default_database_path, default_engine_log_path, default_thumbnails_dir,
    enumerate_monitors, enumerate_windows, format_clip_filename, migrate_legacy_data_dir_if_needed,
    sessions_dir, KeyboardOverlayStyle, RecorderConfig,
};
use recorder_engine::{
    enforce_storage_cleanup, ensure_storage_writable, is_start_with_windows_enabled,
    play_clip_saved_chime, set_start_with_windows, write_clip_snapshot, AutoRecorder,
    GlobalHotkeyManager, IpcResponse, IpcServer, NewRecordingEntry, PendingIpcCall, RecorderDb,
    RecordingKind, SharedReplayBuffer, SystemEvent, SystemEventWatcher, TrayCommand,
    TrayController, TrayIconState, TrayVisualState, MIN_REQUIRED_FREE_BYTES,
};
use recorder_ffmpeg::{
    export_trimmed_mp4, generate_clip_thumbnail_bmp, generate_thumbnail_bmp, probe_media_file,
    FfmpegHwDevice, MediaFileInfo,
};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing_subscriber::EnvFilter;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, OpenEventW, SetEvent, SetPriorityClass,
    ABOVE_NORMAL_PRIORITY_CLASS, EVENT_MODIFY_STATE,
};
use windows_core::HSTRING;

const ENGINE_LOG_MAX_STARTUP_BYTES: u64 = 5 * 1024 * 1024;

struct SharedLogFile(Arc<Mutex<std::fs::File>>);

impl std::io::Write for SharedLogFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut f = self.0.lock();
        f.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let mut f = self.0.lock();
        f.flush()
    }
}

fn open_bounded_engine_log(path: &Path, max_startup_bytes: u64) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let truncate = std::fs::metadata(path)
        .map(|m| m.len() > max_startup_bytes)
        .unwrap_or(false);
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true);
    if truncate {
        opts.truncate(true);
    } else {
        opts.append(true);
    }
    opts.open(path)
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let log_path = default_engine_log_path();
    match open_bounded_engine_log(&log_path, ENGINE_LOG_MAX_STARTUP_BYTES) {
        Ok(file) => {
            let shared = Arc::new(Mutex::new(file));
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_target(false)
                .with_ansi(false)
                .with_writer(move || SharedLogFile(Arc::clone(&shared)))
                .try_init();
            tracing::info!("=== Afterimage engine started (log={}) ===", log_path.display());
        }
        Err(_) => {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_target(false)
                .try_init();
        }
    }
}

struct ClipCompletedMsg {
    entry: NewRecordingEntry,
    toast_title: String,
    toast_body: String,
}

#[derive(Debug, Clone, serde::Serialize)]
struct ExportJobState {
    job_id: u64,
    active: bool,
    percent: f32,
    output_path: Option<String>,
    error: Option<String>,
}

fn hash_path_for_thumb(path: &Path, kind: RecordingKind) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    path.to_string_lossy().to_ascii_lowercase().hash(&mut h);
    match kind {
        RecordingKind::Clip => format!("thumb_clip_mid_v2_{:016x}.bmp", h.finish()),
        RecordingKind::Session => format!("thumb_{:016x}.bmp", h.finish()),
    }
}

fn generate_thumb_for_kind(media_path: &Path, out: &Path, kind: RecordingKind) -> Result<()> {
    match kind {
        RecordingKind::Clip => generate_clip_thumbnail_bmp(media_path, out, 320, 180),
        RecordingKind::Session => generate_thumbnail_bmp(media_path, out, 320, 180),
    }
}

fn spawn_thumbnail_job(
    media_path: PathBuf,
    kind: RecordingKind,
    thumb_dir: PathBuf,
    tx_done: Sender<(PathBuf, PathBuf)>,
) {
    let _ = std::thread::Builder::new()
        .name("thumb-gen".to_string())
        .spawn(move || {
            let out = thumb_dir.join(hash_path_for_thumb(&media_path, kind));
            if out.exists() {
                let _ = tx_done.send((media_path, out));
                return;
            }
            if generate_thumb_for_kind(&media_path, &out, kind).is_ok() && out.exists() {
                let _ = tx_done.send((media_path, out));
            }
        });
}

fn normalize_path_key(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('/', "\\");
    raw.strip_prefix(r"\\?\")
        .unwrap_or(&raw)
        .to_ascii_lowercase()
}

fn sync_disk_folder_into_db(
    db: &RecorderDb,
    output_base: &Path,
    active_file_path: Option<&Path>,
) {
    sync_disk_folder_into_db_with_probe(db, output_base, active_file_path, probe_media_file);
}

fn sync_disk_folder_into_db_with_probe<F>(
    db: &RecorderDb,
    output_base: &Path,
    active_file_path: Option<&Path>,
    mut probe_fn: F,
) where
    F: FnMut(&Path) -> Result<MediaFileInfo>,
{
    let _ = db.prune_missing_files();
    let active_key = active_file_path.map(normalize_path_key);
    let existing: HashSet<String> = db
        .list_recordings(None)
        .unwrap_or_default()
        .into_iter()
        .map(|r| normalize_path_key(Path::new(&r.file_path)))
        .collect();

    let scan_dirs = [
        (sessions_dir(output_base), RecordingKind::Session),
        (clips_dir(output_base), RecordingKind::Clip),
    ];

    for (dir, kind) in scan_dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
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
            if !matches!(ext.as_str(), "mkv" | "mp4") {
                continue;
            }
            let key = normalize_path_key(&path);
            if active_key.as_deref() == Some(key.as_str()) {
                continue;
            }
            if existing.contains(&key) {
                continue;
            }
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.len() < 4096 {
                continue;
            }
            let Ok(info) = probe_fn(&path) else {
                continue;
            };
            let stem = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "Recording".to_string());
            let game_name = stem
                .split("_clip_")
                .next()
                .unwrap_or(&stem)
                .split("_20")
                .next()
                .unwrap_or(&stem)
                .replace('_', " ")
                .trim()
                .to_string();
            let started_at = recorder_engine::parse_timestamp_from_filename_stem(&stem)
                .or_else(|| {
                    meta.created().ok().map(|t| {
                        let dt: chrono::DateTime<Local> = t.into();
                        dt.to_rfc3339()
                    })
                })
                .or_else(|| {
                    meta.modified().ok().map(|t| {
                        let dt: chrono::DateTime<Local> = t.into();
                        dt.to_rfc3339()
                    })
                })
                .unwrap_or_else(|| Local::now().to_rfc3339());
            let _ = db.upsert_recording(&NewRecordingEntry {
                file_path: path,
                kind,
                game_name: if game_name.is_empty() {
                    "Recording".to_string()
                } else {
                    game_name
                },
                started_at,
                ended_at: None,
                duration_secs: info.duration_secs,
                file_size_bytes: meta.len(),
                width: info.width,
                height: info.height,
                fps: info.fps.round().max(1.0) as u32,
                codec: info.video_codec,
                audio_tracks: info.audio_tracks,
                thumbnail_path: None,
            });
        }
    }
}

fn signal_desktop_app_shutdown() {
    let event_name = HSTRING::from("Local\\Afterimage_DesktopApp_ShutdownEvent_v1");
    unsafe {
        if let Ok(handle) = OpenEventW(EVENT_MODIFY_STATE, false, &event_name) {
            let _ = SetEvent(handle);
            let _ = CloseHandle(handle);
        }
    }
}

fn launch_desktop_app() {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidates = [
                dir.join("Afterimage.exe"),
                dir.join("..\\..\\app\\GameRecorder.App\\bin\\Release\\net10.0-windows\\Afterimage.exe"),
                dir.join("..\\..\\app\\GameRecorder.App\\bin\\Debug\\net10.0-windows\\Afterimage.exe"),
            ];
            for c in candidates {
                if c.is_file() {
                    let _ = std::process::Command::new(c).spawn();
                    return;
                }
            }
        }
    }
}

fn probe_hardware_json(preferred_gpu: Option<&str>) -> Value {
    let adapters = enumerate_gpu_adapters();
    let gpu_res = GpuContext::new_for_adapter(preferred_gpu);
    let monitors = enumerate_monitors().unwrap_or_default();
    let mon_json: Vec<Value> = monitors
        .iter()
        .map(|m| {
            json!({
                "device_name": m.device_name,
                "is_primary": m.is_primary,
                "width": m.width(),
                "height": m.height(),
                "refresh_hz": m.refresh_hz,
                "left": m.bounds.left,
                "top": m.bounds.top,
            })
        })
        .collect();

    match gpu_res {
        Ok(gpu) => {
            let encoders = FfmpegHwDevice::from_d3d11_device(&gpu.device)
                .map(|hw| hw.probe_encoders())
                .unwrap_or_default();
            json!({
                "adapter_name": gpu.adapter_name,
                "dedicated_vram_mb": gpu.dedicated_vram_mb,
                "adapters": adapters,
                "encoders": encoders,
                "monitors": mon_json,
            })
        }
        Err(e) => json!({
            "adapter_name": format!("GPU probe error: {}", e),
            "dedicated_vram_mb": 0,
            "adapters": adapters,
            "encoders": [],
            "monitors": mon_json,
        }),
    }
}

fn trigger_save_clip(
    auto: &mut AutoRecorder,
    replay: &SharedReplayBuffer,
    duration_secs: u32,
    clip_done_tx: &Sender<ClipCompletedMsg>,
    tray: &TrayController,
) -> Result<String> {
    let cfg = auto.config().clone();
    if !cfg.recording.enable_hotkey_clips {
        anyhow::bail!("Hotkey clips / replay buffer is disabled in Settings");
    }
    if !auto.is_recording() {
        anyhow::bail!("No active recording or replay buffer running yet");
    }

    let base_dir = cfg.storage.resolved_output_dir();
    ensure_storage_writable(&base_dir, MIN_REQUIRED_FREE_BYTES)?;

    let status_snap = auto.status_snapshot(0.0, 0.0);
    let initial_label = status_snap
        .active_source_label
        .unwrap_or_else(|| "Clip".to_string());
    let fname = format_clip_filename(&initial_label, duration_secs);
    let out_path = clips_dir(&base_dir).join(fname);

    let prepared = auto.prepare_clip(replay, duration_secs, &out_path)?;
    let active_label = prepared.active_label;
    let muxer = prepared.muxer;
    let snap = prepared.snap;
    let snap_ms = prepared.snapshot_ms;
    let width = prepared.width;
    let height = prepared.height;
    let fps = prepared.fps;
    let codec = prepared.encoder_name;
    let play_chime = cfg.hotkeys.sound_confirmation;
    let show_toast = cfg.hotkeys.toast_confirmation;
    let tx = clip_done_tx.clone();

    if play_chime {
        play_clip_saved_chime();
    }

    let out_display = out_path.to_string_lossy().into_owned();
    let _ = std::thread::Builder::new()
        .name("clip-writer".to_string())
        .spawn(move || {
            match write_clip_snapshot(muxer, snap, snap_ms) {
                Ok(info) => {
                    let now = Local::now().to_rfc3339();
                    let thumb_dir = default_thumbnails_dir();
                    let thumb_out = thumb_dir.join(hash_path_for_thumb(&info.path, RecordingKind::Clip));
                    let thumb = if generate_clip_thumbnail_bmp(&info.path, &thumb_out, 320, 180).is_ok()
                    {
                        Some(thumb_out)
                    } else {
                        None
                    };
                    let entry = NewRecordingEntry {
                        file_path: info.path.clone(),
                        kind: RecordingKind::Clip,
                        game_name: info.source_label.clone(),
                        started_at: now.clone(),
                        ended_at: Some(now),
                        duration_secs: info.duration_secs,
                        file_size_bytes: info.file_size_bytes,
                        width,
                        height,
                        fps,
                        codec,
                        audio_tracks: info.audio_tracks,
                        thumbnail_path: thumb,
                    };
                    let body = format!(
                        "Saved {:.0}s clip for {} ({:.1} MB)",
                        info.duration_secs,
                        info.source_label,
                        info.file_size_bytes as f64 / (1024.0 * 1024.0)
                    );
                    let _ = tx.send(ClipCompletedMsg {
                        entry,
                        toast_title: if show_toast {
                            "Clip Saved".to_string()
                        } else {
                            String::new()
                        },
                        toast_body: body,
                    });
                }
                Err(e) => {
                    tracing::error!("Failed to write clip MP4: {}", e);
                }
            }
        });

    if show_toast {
        tray.show_balloon("Saving Clip...", &format!("Capturing last {}s of {}", duration_secs, active_label));
    }
    auto.set_notification(Some(format!("Saving {}s clip ({})...", duration_secs, active_label)));
    Ok(out_display)
}

fn handle_ipc_call(
    call: PendingIpcCall,
    auto: &mut AutoRecorder,
    replay: &SharedReplayBuffer,
    hotkeys: &GlobalHotkeyManager,
    tray: &TrayController,
    clip_done_tx: &Sender<ClipCompletedMsg>,
    thumb_done_tx: &Sender<(PathBuf, PathBuf)>,
    thumbs_in_flight: &mut HashSet<String>,
    cached_hw: &mut Option<Value>,
    export_state: &Arc<Mutex<ExportJobState>>,
    clip_flash_until: &mut Option<Instant>,
    should_exit: &mut bool,
) {
    let id = call.req.id;
    let params = call.req.params;
    let resp = match call.req.method.as_str() {
        "GetStatus" => {
            let rb = replay.stats();
            let snap = auto.status_snapshot(rb.buffered_secs, rb.used_bytes as f64 / (1024.0 * 1024.0));
            IpcResponse::ok(id, serde_json::to_value(snap).unwrap_or(Value::Null))
        }
        "GetConfig" => {
            let mut cfg = auto.config().clone();
            cfg.general.start_with_windows = is_start_with_windows_enabled();
            IpcResponse::ok(id, serde_json::to_value(cfg).unwrap_or(Value::Null))
        }
        "UpdateConfig" => match serde_json::from_value::<RecorderConfig>(params) {
            Ok(new_cfg) => {
                if let Err(e) = new_cfg.video.validate() {
                    IpcResponse::err(id, e.to_string())
                } else {
                    if let Err(e) = new_cfg.save_default() {
                        IpcResponse::err(id, format!("Failed to save config: {}", e))
                    } else {
                        if let Ok(exe) = std::env::current_exe() {
                            let _ = set_start_with_windows(new_cfg.general.start_with_windows, &exe);
                        }
                        hotkeys.update_bindings(new_cfg.hotkeys.bindings.clone());
                        replay.set_limits(
                            new_cfg.video.fps,
                            300,
                            (new_cfg.hotkeys.replay_buffer_max_mb as usize) * 1024 * 1024,
                        );
                        auto.update_config(new_cfg.clone());
                        IpcResponse::ok(id, serde_json::to_value(new_cfg).unwrap_or(Value::Null))
                    }
                }
            }
            Err(e) => IpcResponse::err(id, format!("Invalid config JSON: {}", e)),
        },
        "ProbeHardware" => {
            let refresh = params
                .get("refresh")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if refresh || cached_hw.is_none() {
                *cached_hw = Some(probe_hardware_json(
                    auto.config().video.gpu_adapter.as_deref(),
                ));
            }
            IpcResponse::ok(id, cached_hw.clone().unwrap_or(Value::Null))
        }
        "ListAudioDevices" => {
            let capture = enumerate_capture_devices().unwrap_or_default();
            let render = enumerate_render_devices().unwrap_or_default();
            IpcResponse::ok(id, json!({ "capture": capture, "render": render }))
        }
        "ListWindows" => {
            let wins = enumerate_windows().unwrap_or_default();
            let list: Vec<Value> = wins
                .into_iter()
                .map(|w| {
                    json!({
                        "hwnd": w.hwnd_raw,
                        "pid": w.pid,
                        "title": w.title,
                        "exe_name": w.exe_name,
                        "width": w.bounds.width(),
                        "height": w.bounds.height(),
                        "is_minimized": w.is_minimized,
                    })
                })
                .collect();
            IpcResponse::ok(id, json!(list))
        }
        "ListRecordings" => {
            let scan_disk = params
                .get("scan_disk")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let active_path = auto.active_file_path().map(Path::to_path_buf);
            if scan_disk {
                sync_disk_folder_into_db(
                    auto.db(),
                    &auto.config().storage.resolved_output_dir(),
                    active_path.as_deref(),
                );
            }
            let active_key = active_path.as_deref().map(normalize_path_key);
            let kind_filter = params.get("kind").and_then(|v| v.as_str()).map(RecordingKind::parse);
            match auto.db().list_recordings(kind_filter) {
                Ok(recs) => {
                    let thumb_dir = default_thumbnails_dir();
                    for rec in &recs {
                        if active_key.as_deref()
                            == Some(normalize_path_key(Path::new(&rec.file_path)).as_str())
                        {
                            continue;
                        }
                        let expected_name = hash_path_for_thumb(Path::new(&rec.file_path), rec.kind);
                        let needs_thumb = match rec.thumbnail_path.as_ref() {
                            Some(p) => {
                                let p_path = Path::new(p);
                                !p_path.exists()
                                    || (rec.kind == RecordingKind::Clip
                                        && p_path.file_name().and_then(|n| n.to_str())
                                            != Some(expected_name.as_str()))
                            }
                            None => true,
                        };
                        if needs_thumb && thumbs_in_flight.insert(rec.file_path.clone()) {
                            spawn_thumbnail_job(
                                PathBuf::from(&rec.file_path),
                                rec.kind,
                                thumb_dir.clone(),
                                thumb_done_tx.clone(),
                            );
                        }
                    }
                    IpcResponse::ok(id, serde_json::to_value(recs).unwrap_or(Value::Null))
                }
                Err(e) => IpcResponse::err(id, e.to_string()),
            }
        }
        "ProbeMedia" => {
            let path = params
                .get("file_path")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            match probe_media_file(Path::new(path)) {
                Ok(info) => IpcResponse::ok(id, serde_json::to_value(info).unwrap_or(Value::Null)),
                Err(e) => IpcResponse::err(id, e.to_string()),
            }
        }
        "DeleteRecording" => {
            let rec_id = params.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
            let delete_file = params
                .get("delete_file")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            match auto.db().delete_recording_by_id(rec_id) {
                Ok(Some(rec)) => {
                    if delete_file {
                        let _ = std::fs::remove_file(&rec.file_path);
                    }
                    if let Some(tp) = rec.thumbnail_path {
                        let _ = std::fs::remove_file(tp);
                    }
                    IpcResponse::ok(id, json!({ "deleted": true }))
                }
                Ok(None) => IpcResponse::err(id, "Recording not found"),
                Err(e) => IpcResponse::err(id, e.to_string()),
            }
        }
        "TogglePinRecording" => {
            let rec_id = params.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
            let pinned = params
                .get("pinned")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            match auto.db().set_recording_pinned(rec_id, pinned) {
                Ok(()) => IpcResponse::ok(id, json!({ "pinned": pinned })),
                Err(e) => IpcResponse::err(id, e.to_string()),
            }
        }
        "GetPlaytimeStats" => {
            let games = auto.db().list_game_playtime().unwrap_or_default();
            let recent = auto.db().list_recent_play_sessions(40).unwrap_or_default();
            IpcResponse::ok(id, json!({ "games": games, "recent_sessions": recent }))
        }
        "StartDesktopRecording" => {
            auto.start_manual_desktop();
            IpcResponse::ok(id, json!({ "started": true }))
        }
        "StopRecording" => match auto.stop_all_recording() {
            Ok(()) => IpcResponse::ok(id, json!({ "stopped": true })),
            Err(e) => IpcResponse::err(id, e.to_string()),
        },
        "SaveClip" => {
            let dur = params
                .get("duration_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(30) as u32;
            match trigger_save_clip(auto, replay, dur, clip_done_tx, tray) {
                Ok(path) => {
                    *clip_flash_until = Some(Instant::now() + Duration::from_secs(2));
                    IpcResponse::ok(id, json!({ "path": path, "duration_secs": dur }))
                }
                Err(e) => IpcResponse::err(id, e.to_string()),
            }
        }
        "ToggleDesktopMode" => {
            let mut cfg = auto.config().clone();
            cfg.recording.desktop_fallback_enabled = !cfg.recording.desktop_fallback_enabled;
            let _ = cfg.save_default();
            let val = cfg.recording.desktop_fallback_enabled;
            auto.update_config(cfg);
            IpcResponse::ok(id, json!({ "desktop_fallback_enabled": val }))
        }
        "ToggleOverlays" => {
            let mut cfg = auto.config().clone();
            cfg.overlays.include_third_party_overlays = !cfg.overlays.include_third_party_overlays;
            let _ = cfg.save_default();
            let val = cfg.overlays.include_third_party_overlays;
            auto.update_config(cfg);
            IpcResponse::ok(id, json!({ "include_third_party_overlays": val }))
        }
        "ToggleKeyboardOnScreen" => {
            let mut cfg = auto.config().clone();
            cfg.keyboard_overlay.show_on_screen = !cfg.keyboard_overlay.show_on_screen;
            let _ = cfg.save_default();
            let val = cfg.keyboard_overlay.show_on_screen;
            auto.update_config(cfg);
            IpcResponse::ok(id, json!({ "show_on_screen": val }))
        }
        "ToggleKeyboardBurnIn" => {
            let mut cfg = auto.config().clone();
            cfg.keyboard_overlay.burn_into_recording = !cfg.keyboard_overlay.burn_into_recording;
            let _ = cfg.save_default();
            let val = cfg.keyboard_overlay.burn_into_recording;
            auto.update_config(cfg);
            IpcResponse::ok(id, json!({ "burn_into_recording": val }))
        }
        "SetKeyboardStyle" => {
            let style_str = params
                .get("style")
                .and_then(|v| v.as_str())
                .unwrap_or("obsidian_crimson");
            let style = match style_str {
                "minimal_glass" => KeyboardOverlayStyle::MinimalGlass,
                "compact_keys" => KeyboardOverlayStyle::CompactKeys,
                _ => KeyboardOverlayStyle::ObsidianCrimson,
            };
            let mut cfg = auto.config().clone();
            cfg.keyboard_overlay.style = style;
            let _ = cfg.save_default();
            auto.update_config(cfg);
            IpcResponse::ok(id, json!({ "style": style }))
        }
        "TriggerCleanup" => match enforce_storage_cleanup(&auto.config().storage, auto.db(), None) {
            Ok(rep) => IpcResponse::ok(
                id,
                json!({
                    "deleted_count": rep.deleted_files.len(),
                    "freed_bytes": rep.freed_bytes,
                }),
            ),
            Err(e) => IpcResponse::err(id, e.to_string()),
        },
        "ExportTrimmedClip" => {
            let source_path = params
                .get("source_path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let start_secs = params
                .get("start_secs")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let end_secs = params
                .get("end_secs")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let game_name = params
                .get("game_name")
                .and_then(|v| v.as_str())
                .unwrap_or("Export")
                .to_string();
            let gains: Vec<f32> = params
                .get("audio_track_gains")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .map(|x| x.as_f64().unwrap_or(0.0) as f32)
                        .collect()
                })
                .unwrap_or_default();

            let custom_out = params
                .get("output_path")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from);

            let out_path = match custom_out {
                Some(p) => p,
                None => {
                    let base_dir = auto.config().storage.resolved_output_dir();
                    let dur_u = (end_secs - start_secs).max(1.0).round() as u32;
                    clips_dir(&base_dir).join(format_clip_filename(&format!("{}_edit", game_name), dur_u))
                }
            };

            if source_path.is_empty() || !Path::new(&source_path).exists() {
                IpcResponse::err(id, "Source recording file does not exist")
            } else if end_secs <= start_secs + 0.05 {
                IpcResponse::err(id, "Invalid trim range: end must be greater than start")
            } else {
                let job_id = {
                    let mut st = export_state.lock();
                    if st.active {
                        0
                    } else {
                        st.job_id += 1;
                        st.active = true;
                        st.percent = 0.0;
                        st.output_path = Some(out_path.to_string_lossy().into_owned());
                        st.error = None;
                        st.job_id
                    }
                };
                if job_id == 0 {
                    IpcResponse::err(id, "Another export is already in progress")
                } else {
                    let st_bg = Arc::clone(export_state);
                    let tx_bg = clip_done_tx.clone();
                    let out_ret = out_path.to_string_lossy().into_owned();
                    let _ = std::thread::Builder::new()
                        .name("clip-exporter".to_string())
                        .spawn(move || {
                            let st_prog = Arc::clone(&st_bg);
                            let res = export_trimmed_mp4(
                                Path::new(&source_path),
                                &out_path,
                                start_secs,
                                end_secs,
                                &gains,
                                move |pct| {
                                    st_prog.lock().percent = pct;
                                },
                            );
                            match res {
                                Ok(()) => {
                                    let meta_size = std::fs::metadata(&out_path)
                                        .map(|m| m.len())
                                        .unwrap_or(0);
                                    let info = probe_media_file(&out_path).ok();
                                    let thumb_dir = default_thumbnails_dir();
                                    let thumb_out = thumb_dir.join(hash_path_for_thumb(&out_path, RecordingKind::Clip));
                                    let thumb = if generate_clip_thumbnail_bmp(&out_path, &thumb_out, 320, 180).is_ok() {
                                        Some(thumb_out)
                                    } else {
                                        None
                                    };
                                    let now = Local::now().to_rfc3339();
                                    let entry = NewRecordingEntry {
                                        file_path: out_path.clone(),
                                        kind: RecordingKind::Clip,
                                        game_name: game_name.clone(),
                                        started_at: now.clone(),
                                        ended_at: Some(now),
                                        duration_secs: info
                                            .as_ref()
                                            .map(|i| i.duration_secs)
                                            .unwrap_or(end_secs - start_secs),
                                        file_size_bytes: meta_size,
                                        width: info.as_ref().map(|i| i.width).unwrap_or(1920),
                                        height: info.as_ref().map(|i| i.height).unwrap_or(1080),
                                        fps: info
                                            .as_ref()
                                            .map(|i| i.fps.round().max(1.0) as u32)
                                            .unwrap_or(60),
                                        codec: info
                                            .as_ref()
                                            .map(|i| i.video_codec.clone())
                                            .unwrap_or_else(|| "h264".to_string()),
                                        audio_tracks: info.as_ref().map(|i| i.audio_tracks).unwrap_or(1),
                                        thumbnail_path: thumb,
                                    };
                                    let _ = tx_bg.send(ClipCompletedMsg {
                                        entry,
                                        toast_title: "Export Complete".to_string(),
                                        toast_body: format!(
                                            "Exported trimmed clip ({:.1} MB)",
                                            meta_size as f64 / (1024.0 * 1024.0)
                                        ),
                                    });
                                    let mut st = st_bg.lock();
                                    st.percent = 100.0;
                                    st.active = false;
                                }
                                Err(e) => {
                                    let mut st = st_bg.lock();
                                    st.error = Some(e.to_string());
                                    st.active = false;
                                }
                            }
                        });
                    IpcResponse::ok(id, json!({ "job_id": job_id, "output_path": out_ret }))
                }
            }
        }
        "GetExportStatus" => {
            let st = export_state.lock().clone();
            IpcResponse::ok(id, serde_json::to_value(st).unwrap_or(Value::Null))
        }
        "ShutdownEngine" => {
            *should_exit = true;
            IpcResponse::ok(id, json!({ "shutting_down": true }))
        }
        other => IpcResponse::err(id, format!("Unknown IPC method '{}'", other)),
    };
    let _ = call.reply_tx.send(resp);
}

fn main() -> Result<()> {
    init_tracing();
    ensure_winrt_initialized();
    unsafe {
        if SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS).is_ok() {
            tracing::info!("Process priority set to ABOVE_NORMAL_PRIORITY_CLASS");
        }
    }

    // Ensure only one background recorder engine runs per user session.
    let mutex_name = HSTRING::from("Local\\AfterimageEngineSingleton_v1");
    let single_mutex = unsafe { CreateMutexW(None, false, &mutex_name) };
    if let Ok(handle) = single_mutex {
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Ok(());
        }
    }

    if migrate_legacy_data_dir_if_needed() {
        tracing::info!("Migrated existing config and database from legacy GameRecorder folder to Afterimage");
    }

    let cfg = RecorderConfig::load_default().unwrap_or_default();
    let db = RecorderDb::open(&default_database_path())?;
    sync_disk_folder_into_db(&db, &cfg.storage.resolved_output_dir(), None);

    let replay = SharedReplayBuffer::new(
        cfg.video.fps,
        300,
        (cfg.hotkeys.replay_buffer_max_mb as usize) * 1024 * 1024,
    );
    let hotkeys = GlobalHotkeyManager::start(cfg.hotkeys.bindings.clone());
    let _raw_input_tracker = RawInputKeyTracker::start();
    let keyboard_hud = OnScreenKeyboardWindow::start(cfg.keyboard_overlay.clone());
    let system_events = SystemEventWatcher::start();
    let tray = TrayController::start();
    let fast_status: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let ipc = IpcServer::start(Arc::clone(&fast_status));

    let mut auto = AutoRecorder::new(cfg, db);
    let mut last_hud_key_mask = u64::MAX;
    let mut last_hud_game_active = false;
    let mut last_hud_master = false;
    let mut last_hud_show = false;
    let mut last_hud_style = auto.config().keyboard_overlay.style;
    let mut last_hud_disable_desk = auto.config().keyboard_overlay.disable_in_desktop_mode;
    let mut last_hud_pos_x = auto.config().keyboard_overlay.position_x_pct.to_bits();
    let mut last_hud_pos_y = auto.config().keyboard_overlay.position_y_pct.to_bits();
    let mut last_hud_scale = auto.config().keyboard_overlay.scale.to_bits();
    let mut last_hud_opacity = auto.config().keyboard_overlay.opacity.to_bits();
    let (clip_done_tx, clip_done_rx): (Sender<ClipCompletedMsg>, Receiver<ClipCompletedMsg>) =
        mpsc::channel();
    let (thumb_done_tx, thumb_done_rx): (Sender<(PathBuf, PathBuf)>, Receiver<(PathBuf, PathBuf)>) =
        mpsc::channel();
    let mut thumbs_in_flight: HashSet<String> = HashSet::new();
    let mut cached_hw: Option<Value> = None;
    let export_state = Arc::new(Mutex::new(ExportJobState {
        job_id: 0,
        active: false,
        percent: 0.0,
        output_path: None,
        error: None,
    }));

    let mut should_exit = false;
    let mut last_status_pub = Instant::now() - Duration::from_secs(1);
    let mut last_tray_state: Option<TrayVisualState> = None;
    let mut clip_flash_until: Option<Instant> = None;

    while !should_exit {
        // Handle Windows sleep/resume, screen lock/unlock, monitor/display changes, and USB drive disconnect/arrival.
        for sev in system_events.drain_events() {
            match sev {
                SystemEvent::SleepSuspend => {
                    tracing::info!("System suspending to sleep; finalizing active recording");
                    auto.pause_for_system_event("Paused while PC is asleep");
                }
                SystemEvent::SleepResume => {
                    tracing::info!("System resumed from sleep; restoring automatic capture");
                    cached_hw = None;
                    auto.resume_from_system_event();
                }
                SystemEvent::SessionLocked => {
                    tracing::info!("Windows session locked; finalizing active recording");
                    auto.pause_for_system_event("Paused while screen is locked");
                }
                SystemEvent::SessionUnlocked => {
                    tracing::info!("Windows session unlocked; resuming automatic capture");
                    auto.resume_from_system_event();
                }
                SystemEvent::DisplayChanged => {
                    cached_hw = None;
                    auto.handle_display_change();
                }
                SystemEvent::DeviceRemoved | SystemEvent::DeviceArrived => {
                    auto.handle_storage_device_change();
                }
            }
        }

        let obs_factory = || replay.make_observer();
        if let Err(e) = auto.tick(Some(&obs_factory)) {
            tracing::warn!("Engine tick warning: {}", e);
        }

        // Drain completed clip writes from background threads.
        while let Ok(done) = clip_done_rx.try_recv() {
            let _ = auto.db().upsert_recording(&done.entry);
            auto.set_notification(Some(done.toast_body.clone()));
            if !done.toast_title.is_empty() && auto.config().general.show_tray_notifications {
                tray.show_balloon(&done.toast_title, &done.toast_body);
            }
        }

        // Drain completed thumbnail jobs and persist paths to SQLite.
        while let Ok((media_path, thumb_path)) = thumb_done_rx.try_recv() {
            let key = media_path.to_string_lossy().into_owned();
            thumbs_in_flight.remove(&key);
            if let Ok(recs) = auto.db().list_recordings(None) {
                if let Some(r) = recs.iter().find(|r| r.file_path.eq_ignore_ascii_case(&key)) {
                    let _ = auto.db().set_recording_thumbnail(r.id, &thumb_path);
                }
            }
        }

        // Handle global clip hotkeys.
        for trig in hotkeys.drain_triggers() {
            match trigger_save_clip(&mut auto, &replay, trig.duration_secs, &clip_done_tx, &tray) {
                Ok(_) => {
                    clip_flash_until = Some(Instant::now() + Duration::from_secs(2));
                }
                Err(e) => {
                    tracing::warn!("Clip hotkey ({}) failed: {}", trig.display, e);
                    auto.set_warning(Some(e.to_string()));
                }
            }
        }

        // Handle system tray commands.
        for cmd in tray.drain_commands() {
            match cmd {
                TrayCommand::OpenApp => launch_desktop_app(),
                TrayCommand::ToggleRecording => {
                    if auto.is_recording() {
                        let _ = auto.stop_all_recording();
                    } else {
                        auto.start_manual_desktop();
                    }
                }
                TrayCommand::SaveClip(secs) => {
                    if trigger_save_clip(&mut auto, &replay, secs, &clip_done_tx, &tray).is_ok() {
                        clip_flash_until = Some(Instant::now() + Duration::from_secs(2));
                    }
                }
                TrayCommand::ToggleDesktopMode => {
                    let mut c = auto.config().clone();
                    c.recording.desktop_fallback_enabled = !c.recording.desktop_fallback_enabled;
                    let _ = c.save_default();
                    auto.update_config(c);
                }
                TrayCommand::ToggleOverlays => {
                    let mut c = auto.config().clone();
                    c.overlays.include_third_party_overlays = !c.overlays.include_third_party_overlays;
                    let _ = c.save_default();
                    auto.update_config(c);
                }
                TrayCommand::ToggleKeyboardOverlay => {
                    let mut c = auto.config().clone();
                    c.keyboard_overlay.burn_into_recording = !c.keyboard_overlay.burn_into_recording;
                    let _ = c.save_default();
                    auto.update_config(c);
                }
                TrayCommand::ToggleKeyboardOnScreen => {
                    let mut c = auto.config().clone();
                    if c.keyboard_overlay.burn_into_recording {
                        c.keyboard_overlay.show_on_screen = !c.keyboard_overlay.show_on_screen;
                        let _ = c.save_default();
                        auto.update_config(c);
                    }
                }
                TrayCommand::ExitApp => {
                    signal_desktop_app_shutdown();
                    should_exit = true;
                }
            }
        }

        // Handle Named Pipe IPC requests from WPF desktop app.
        for call in ipc.drain_calls() {
            handle_ipc_call(
                call,
                &mut auto,
                &replay,
                &hotkeys,
                &tray,
                &clip_done_tx,
                &thumb_done_tx,
                &mut thumbs_in_flight,
                &mut cached_hw,
                &export_state,
                &mut clip_flash_until,
                &mut should_exit,
            );
        }

        // Refresh on-screen keyboard overlay (WDA_EXCLUDEFROMCAPTURE) instantaneously on key or config changes.
        {
            let kcfg = &auto.config().keyboard_overlay;
            let key_mask = current_pressed_key_mask();
            let is_game = matches!(auto.current_target(), recorder_engine::DesiredTarget::Game(_));
            let pos_x = kcfg.position_x_pct.to_bits();
            let pos_y = kcfg.position_y_pct.to_bits();
            let scale = kcfg.scale.to_bits();
            let opacity = kcfg.opacity.to_bits();
            if key_mask != last_hud_key_mask
                || is_game != last_hud_game_active
                || kcfg.burn_into_recording != last_hud_master
                || kcfg.show_on_screen != last_hud_show
                || kcfg.style != last_hud_style
                || kcfg.disable_in_desktop_mode != last_hud_disable_desk
                || pos_x != last_hud_pos_x
                || pos_y != last_hud_pos_y
                || scale != last_hud_scale
                || opacity != last_hud_opacity
            {
                last_hud_key_mask = key_mask;
                last_hud_game_active = is_game;
                last_hud_master = kcfg.burn_into_recording;
                last_hud_show = kcfg.show_on_screen;
                last_hud_style = kcfg.style;
                last_hud_disable_desk = kcfg.disable_in_desktop_mode;
                last_hud_pos_x = pos_x;
                last_hud_pos_y = pos_y;
                last_hud_scale = scale;
                last_hud_opacity = opacity;
                keyboard_hud.update(kcfg, is_game);
            }
        }

        // Refresh fast status snapshot & tray visual state every ~100ms.
        if last_status_pub.elapsed() >= Duration::from_millis(100) {
            last_status_pub = Instant::now();
            let rb = replay.stats();
            let snap = auto.status_snapshot(
                rb.buffered_secs,
                rb.used_bytes as f64 / (1024.0 * 1024.0),
            );
            let is_rec = snap.is_recording;
            let is_clipping = clip_flash_until
                .map(|until| Instant::now() < until)
                .unwrap_or(false);
            if !is_clipping {
                clip_flash_until = None;
            }
            let icon_state = if is_clipping {
                TrayIconState::Clipping
            } else if is_rec {
                TrayIconState::Recording
            } else {
                TrayIconState::Idle
            };
            let tooltip = if is_clipping {
                "Afterimage — Saving Clip...".to_string()
            } else if let Some(src) = &snap.active_source_label {
                format!("Afterimage — Recording {}", src)
            } else {
                "Afterimage — Ready".to_string()
            };
            let next_tray_state = TrayVisualState {
                is_recording: is_rec,
                icon_state,
                tooltip,
                desktop_fallback_enabled: snap.desktop_fallback_enabled,
                include_overlays: snap.include_third_party_overlays,
                kb_overlay_enabled: snap.keyboard_burn_in,
                kb_show_on_screen: snap.keyboard_on_screen,
            };
            if last_tray_state.as_ref() != Some(&next_tray_state) {
                tray.update_state(next_tray_state.clone());
                last_tray_state = Some(next_tray_state);
            }
            *fast_status.lock() = serde_json::to_value(snap).ok();
        }
    }

    let _ = auto.stop_all_recording();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn sync_disk_folder_skips_active_file_path_case_insensitively() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_root = std::env::temp_dir().join(format!("afterimage_sync_test_{}", nanos));
        let sess_dir = sessions_dir(&tmp_root);
        std::fs::create_dir_all(&sess_dir).unwrap();

        let db_path = tmp_root.join("test.db");
        let db = RecorderDb::open(&db_path).unwrap();

        let active_path = sess_dir.join("Desktop_2026-12-30_10-00-00_01.mkv");
        let finished_path = sess_dir.join("RimWorld_2026-12-30_09-50-00_01.mkv");
        std::fs::write(&active_path, vec![0u8; 8192]).unwrap();
        std::fs::write(&finished_path, vec![0u8; 8192]).unwrap();

        // Pass active path with altered ASCII casing to verify case-insensitive matching.
        let active_upper = PathBuf::from(active_path.to_string_lossy().to_ascii_uppercase());
        let mut probed: Vec<PathBuf> = Vec::new();

        sync_disk_folder_into_db_with_probe(
            &db,
            &tmp_root,
            Some(active_upper.as_path()),
            |p| {
                probed.push(p.to_path_buf());
                Ok(MediaFileInfo {
                    duration_secs: 12.5,
                    fps: 60.0,
                    width: 1920,
                    height: 1080,
                    audio_tracks: 2,
                    video_codec: "hevc".to_string(),
                    audio_titles: vec!["Master Mix".to_string(), "Game".to_string()],
                })
            },
        );

        let rows = db.list_recordings(None).unwrap();
        assert_eq!(rows.len(), 1, "Only the finished recording should be synced into DB");
        assert!(
            rows[0]
                .file_path
                .eq_ignore_ascii_case(&finished_path.to_string_lossy()),
            "Unexpected synced path: {}",
            rows[0].file_path
        );
        assert_eq!(probed.len(), 1, "Active file must never be probed while recording");
        assert!(
            probed[0]
                .to_string_lossy()
                .eq_ignore_ascii_case(&finished_path.to_string_lossy())
        );

        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn engine_log_truncates_on_startup_only_when_above_limit() {
        use std::io::Write;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_dir = std::env::temp_dir().join(format!("afterimage_log_test_{}", nanos));
        let log_path = tmp_dir.join("engine.log");

        // Small file <= limit should append cleanly.
        {
            let mut f = open_bounded_engine_log(&log_path, 1024).unwrap();
            writeln!(f, "line1").unwrap();
        }
        {
            let mut f = open_bounded_engine_log(&log_path, 1024).unwrap();
            writeln!(f, "line2").unwrap();
        }
        let content = std::fs::read_to_string(&log_path).unwrap();
        assert!(content.contains("line1") && content.contains("line2"));

        // Oversized file > limit should truncate on startup.
        std::fs::write(&log_path, vec![b'X'; 2048]).unwrap();
        {
            let mut f = open_bounded_engine_log(&log_path, 1024).unwrap();
            writeln!(f, "fresh").unwrap();
        }
        let after = std::fs::read_to_string(&log_path).unwrap();
        assert_eq!(after.trim(), "fresh");

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
