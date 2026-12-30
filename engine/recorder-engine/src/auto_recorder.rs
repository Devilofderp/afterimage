use crate::capture_worker::{CaptureWorker, PreparedClipWrite};
use crate::db::{NewRecordingEntry, RecorderDb, RecordingKind};
use crate::detection::{WinEventWatcher, WindowEventKind};
use crate::game_matcher::{DetectedGame, GameMatcher};
use crate::replay::SharedReplayBuffer;
use crate::storage::{
    enforce_storage_cleanup, ensure_storage_writable, inspect_storage_status, StorageStatus,
    MIN_REQUIRED_FREE_BYTES,
};
use anyhow::{anyhow, Result};
use chrono::Local;
use recorder_audio::AudioTrackLevels;
use recorder_capture::{CaptureSourceSpec, CompletedSegment, PacketObserver};
use recorder_core::display::virtual_desktop_bounds;
use recorder_core::{
    enumerate_monitors, find_monitor_for_window, format_session_filename,
    get_foreground_window_monitor, get_window_info, is_window_minimized, is_window_valid,
    sessions_dir, AltTabBehavior, DesktopTarget, KeyboardOverlayStyle, RecorderConfig,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesiredTarget {
    Idle,
    Game(GameTarget),
    Desktop { monitor_device: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameTarget {
    pub hwnd_raw: isize,
    pub pid: u32,
    pub game_name: String,
    pub exe_name: String,
    pub exe_path: PathBuf,
    pub folder_path: PathBuf,
}

impl From<&DetectedGame> for GameTarget {
    fn from(g: &DetectedGame) -> Self {
        Self {
            hwnd_raw: g.hwnd_raw,
            pid: g.pid,
            game_name: g.game_name.clone(),
            exe_name: g.exe_name.clone(),
            exe_path: g.exe_path.clone(),
            folder_path: g.folder_path.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineStatusSnapshot {
    pub state: String,
    pub is_recording: bool,
    pub active_source_label: Option<String>,
    pub active_game_name: Option<String>,
    pub active_file_path: Option<String>,
    pub elapsed_secs: f64,
    pub encoder_name: Option<String>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub audio_tracks: u32,
    pub audio_levels: AudioTrackLevels,
    pub replay_buffer_secs: f64,
    pub replay_buffer_mb: f64,
    pub replay_buffer_cap_mb: u32,
    pub desktop_fallback_enabled: bool,
    pub include_third_party_overlays: bool,
    pub keyboard_on_screen: bool,
    pub keyboard_burn_in: bool,
    pub keyboard_style: KeyboardOverlayStyle,
    pub storage: StorageStatus,
    pub last_warning: Option<String>,
    pub last_notification: Option<String>,
}

/// Pure alt-tab & game/desktop decision function (thoroughly unit-tested).
pub fn resolve_next_target(
    current: &DesiredTarget,
    foreground_game: Option<&DetectedGame>,
    current_game_alive_and_not_minimized: bool,
    current_game_is_foreground: bool,
    alt_tab_behavior: AltTabBehavior,
    desktop_fallback_enabled: bool,
    desktop_monitor_device: Option<String>,
) -> DesiredTarget {
    // If a recognized game is currently foreground, always prefer it!
    if let Some(fg_game) = foreground_game {
        return DesiredTarget::Game(GameTarget::from(fg_game));
    }

    // No game is foreground: check if we already have an active game running.
    if let DesiredTarget::Game(active_game) = current {
        if current_game_alive_and_not_minimized {
            match alt_tab_behavior {
                AltTabBehavior::StayUntilClosedOrMinimized => {
                    return DesiredTarget::Game(active_game.clone());
                }
                AltTabBehavior::SwitchOnFocusLoss => {
                    if current_game_is_foreground {
                        return DesiredTarget::Game(active_game.clone());
                    }
                }
            }
        }
    }

    if desktop_fallback_enabled {
        DesiredTarget::Desktop {
            monitor_device: desktop_monitor_device,
        }
    } else {
        DesiredTarget::Idle
    }
}

/// Builds a `CaptureSourceSpec` for the configured `DesktopTarget`.
pub fn build_desktop_source_spec(target: &DesktopTarget) -> Result<(CaptureSourceSpec, Option<String>)> {
    let monitors = enumerate_monitors()?;
    if monitors.is_empty() {
        return Err(anyhow!("No active display monitors found"));
    }

    match target {
        DesktopTarget::Primary => {
            let mon = monitors
                .iter()
                .find(|m| m.is_primary)
                .or_else(|| monitors.first())
                .cloned()
                .unwrap();
            let dev = mon.device_name.clone();
            Ok((
                CaptureSourceSpec::Monitor {
                    monitor: mon,
                    label: "Desktop".to_string(),
                },
                Some(dev),
            ))
        }
        DesktopTarget::ActiveMonitor => {
            let mon = get_foreground_window_monitor().unwrap_or_else(|_| {
                monitors
                    .iter()
                    .find(|m| m.is_primary)
                    .or_else(|| monitors.first())
                    .cloned()
                    .unwrap()
            });
            let dev = mon.device_name.clone();
            Ok((
                CaptureSourceSpec::Monitor {
                    monitor: mon,
                    label: "Desktop".to_string(),
                },
                Some(dev),
            ))
        }
        DesktopTarget::SpecificMonitor { device_name } => {
            let mon = monitors
                .iter()
                .find(|m| m.device_name.eq_ignore_ascii_case(device_name))
                .or_else(|| monitors.iter().find(|m| m.is_primary))
                .or_else(|| monitors.first())
                .cloned()
                .unwrap();
            let dev = mon.device_name.clone();
            Ok((
                CaptureSourceSpec::Monitor {
                    monitor: mon,
                    label: "Desktop".to_string(),
                },
                Some(dev),
            ))
        }
        DesktopTarget::AllMonitors => Ok((
            CaptureSourceSpec::AllMonitors {
                monitors,
                label: "Desktop_AllMonitors".to_string(),
            },
            Some("ALL_MONITORS".to_string()),
        )),
    }
}

struct ActivePlaySession {
    game_id: i64,
    session_id: i64,
    game_name: String,
    hwnd_raw: isize,
    last_tick: Instant,
    pending_total_secs: i64,
    pending_focused_secs: i64,
    last_db_flush: Instant,
}

/// Core Phase 3 automatic recorder coordinator managing event-driven game detection,
/// single-encoder seamless switching, playtime tracking, and storage cleanup.
pub struct AutoRecorder {
    cfg: RecorderConfig,
    matcher: GameMatcher,
    watcher: WinEventWatcher,
    db: RecorderDb,
    worker: Option<CaptureWorker>,
    current_target: DesiredTarget,
    active_file_path: Option<PathBuf>,
    active_segment_started_at: Option<String>,
    active_segment_start_instant: Option<Instant>,
    segment_start_times: HashMap<String, String>,
    play_session: Option<ActivePlaySession>,
    manual_override_desktop: bool,
    paused_for_system: bool,
    paused_for_storage: bool,
    last_warning: Option<String>,
    last_notification: Option<String>,
    last_sanity_check: Instant,
    last_cleanup_check: Instant,
    last_drive_check: Instant,
    retry_after: Option<Instant>,
    consecutive_errors: u32,
    file_seq_counter: u32,
}

impl AutoRecorder {
    pub fn new(cfg: RecorderConfig, db: RecorderDb) -> Self {
        let matcher = GameMatcher::new(cfg.detection.clone());
        let watcher = WinEventWatcher::start();
        Self {
            cfg,
            matcher,
            watcher,
            db,
            worker: None,
            current_target: DesiredTarget::Idle,
            active_file_path: None,
            active_segment_started_at: None,
            active_segment_start_instant: None,
            segment_start_times: HashMap::new(),
            play_session: None,
            manual_override_desktop: false,
            paused_for_system: false,
            paused_for_storage: false,
            last_warning: None,
            last_notification: None,
            last_sanity_check: Instant::now(),
            last_cleanup_check: Instant::now(),
            last_drive_check: Instant::now(),
            retry_after: None,
            consecutive_errors: 0,
            file_seq_counter: 0,
        }
    }

    pub fn handle_display_change(&mut self) {
        if self.worker.is_some() {
            tracing::info!("Display configuration changed; gracefully splitting and rebuilding capture");
            let _ = self.stop_pipeline();
            self.current_target = DesiredTarget::Idle;
            self.retry_after = Some(Instant::now() + Duration::from_millis(600));
        }
    }

    pub fn handle_storage_device_change(&mut self) {
        let base = self.cfg.storage.resolved_output_dir();
        match ensure_storage_writable(&base, MIN_REQUIRED_FREE_BYTES) {
            Ok(_) => {
                if self.paused_for_storage {
                    tracing::info!("Storage drive '{}' is back online; resuming recording", base.display());
                    self.paused_for_storage = false;
                    self.last_warning = None;
                    self.last_notification = Some(format!("Storage drive '{}' reconnected.", base.display()));
                }
            }
            Err(e) => {
                if self.active_file_path.is_some() {
                    tracing::warn!("Storage drive removed or full mid-recording ({}); closing segment cleanly", e);
                    let _ = self.stop_pipeline();
                    self.current_target = DesiredTarget::Idle;
                }
                self.paused_for_storage = true;
                self.last_warning = Some(e.to_string());
            }
        }
    }

    pub fn config(&self) -> &RecorderConfig {
        &self.cfg
    }

    pub fn db(&self) -> &RecorderDb {
        &self.db
    }

    pub fn is_recording(&self) -> bool {
        self.worker.is_some()
    }

    pub fn active_file_path(&self) -> Option<&Path> {
        self.active_file_path.as_deref()
    }

    pub fn prepare_clip(
        &self,
        replay: &SharedReplayBuffer,
        duration_secs: u32,
        output_path: &Path,
    ) -> Result<PreparedClipWrite> {
        let worker = self
            .worker
            .as_ref()
            .ok_or_else(|| anyhow!("No active recording or replay buffer running yet"))?;
        worker.prepare_clip_write(replay, duration_secs, output_path)
    }

    pub fn current_target(&self) -> &DesiredTarget {
        &self.current_target
    }

    pub fn set_warning(&mut self, msg: Option<String>) {
        self.last_warning = msg;
    }

    pub fn set_notification(&mut self, msg: Option<String>) {
        self.last_notification = msg;
    }

    pub fn update_config(&mut self, new_cfg: RecorderConfig) {
        let pipeline_changed = new_cfg.video.width != self.cfg.video.width
            || new_cfg.video.height != self.cfg.video.height
            || new_cfg.video.native_resolution != self.cfg.video.native_resolution
            || new_cfg.video.fps != self.cfg.video.fps
            || new_cfg.video.codec != self.cfg.video.codec
            || new_cfg.video.encoder_backend != self.cfg.video.encoder_backend
            || new_cfg.video.rate_control != self.cfg.video.rate_control
            || new_cfg.video.preset != self.cfg.video.preset
            || new_cfg.video.capture_method != self.cfg.video.capture_method
            || new_cfg.video.gpu_adapter != self.cfg.video.gpu_adapter
            || new_cfg.video.preferred_monitor != self.cfg.video.preferred_monitor
            || new_cfg.video.capture_cursor != self.cfg.video.capture_cursor
            || new_cfg.video.keyframe_interval_secs != self.cfg.video.keyframe_interval_secs
            || new_cfg.audio.enabled != self.cfg.audio.enabled
            || new_cfg.audio.capture_mode != self.cfg.audio.capture_mode
            || new_cfg.audio.multiple_audio_tracks != self.cfg.audio.multiple_audio_tracks
            || new_cfg.audio.output_device_id != self.cfg.audio.output_device_id
            || (new_cfg.audio.output_gain - self.cfg.audio.output_gain).abs() > 0.001
            || new_cfg.audio.mic_device_id != self.cfg.audio.mic_device_id
            || new_cfg.audio.app_sources != self.cfg.audio.app_sources
            || new_cfg.audio.voice_app_executables != self.cfg.audio.voice_app_executables
            || new_cfg.audio.exclude_sonar_playback != self.cfg.audio.exclude_sonar_playback
            || new_cfg.audio.bitrate_kbps != self.cfg.audio.bitrate_kbps
            || new_cfg.audio.record_mic != self.cfg.audio.record_mic
            || new_cfg.audio.record_game != self.cfg.audio.record_game
            || new_cfg.audio.record_voice != self.cfg.audio.record_voice
            || new_cfg.audio.record_desktop != self.cfg.audio.record_desktop
            || (new_cfg.audio.mic_gain - self.cfg.audio.mic_gain).abs() > 0.001
            || (new_cfg.audio.game_gain - self.cfg.audio.game_gain).abs() > 0.001
            || (new_cfg.audio.voice_gain - self.cfg.audio.voice_gain).abs() > 0.001
            || (new_cfg.audio.desktop_gain - self.cfg.audio.desktop_gain).abs() > 0.001
            || new_cfg.audio.mic_noise_gate_enabled != self.cfg.audio.mic_noise_gate_enabled
            || (new_cfg.audio.mic_noise_gate_threshold_db - self.cfg.audio.mic_noise_gate_threshold_db).abs() > 0.05
            || new_cfg.audio.mic_noise_suppression_enabled != self.cfg.audio.mic_noise_suppression_enabled
            || new_cfg.audio.sync_offset_ms != self.cfg.audio.sync_offset_ms;

        self.matcher.reload(new_cfg.detection.clone());
        self.cfg = new_cfg;

        if let Some(worker) = self.worker.as_ref() {
            worker.set_keyboard_overlay_config(self.cfg.keyboard_overlay.clone());
        }

        if pipeline_changed && self.worker.is_some() {
            let _ = self.stop_pipeline();
        }
    }

    pub fn start_manual_desktop(&mut self) {
        self.manual_override_desktop = true;
        self.paused_for_storage = false;
    }

    pub fn stop_all_recording(&mut self) -> Result<()> {
        self.manual_override_desktop = false;
        self.stop_pipeline()?;
        self.end_active_play_session();
        self.current_target = DesiredTarget::Idle;
        Ok(())
    }

    pub fn pause_for_system_event(&mut self, reason: &str) {
        self.paused_for_system = true;
        self.last_warning = Some(reason.to_string());
        let _ = self.stop_pipeline();
        self.end_active_play_session();
        self.current_target = DesiredTarget::Idle;
    }

    pub fn resume_from_system_event(&mut self) {
        self.paused_for_system = false;
        self.paused_for_storage = false;
        self.last_warning = None;
    }

    /// Evaluates window events, updates playtime, handles automatic start/switch/stop,
    /// and steps one video/audio frame when active.
    pub fn tick(&mut self, observer_factory: Option<&dyn Fn() -> Box<dyn PacketObserver>>) -> Result<()> {
        if self.paused_for_system {
            std::thread::sleep(Duration::from_millis(50));
            return Ok(());
        }
        if let Some(until) = self.retry_after {
            if Instant::now() < until {
                std::thread::sleep(Duration::from_millis(25));
                return Ok(());
            }
            self.retry_after = None;
        }

        let events = self.watcher.drain_events();
        let mut need_eval = !events.is_empty()
            || self.last_sanity_check.elapsed() >= Duration::from_secs(1)
            || self.worker.is_none();

        // Check if active window closed/minimized right away from events.
        for ev in &events {
            if matches!(
                ev.kind,
                WindowEventKind::ForegroundChanged
                    | WindowEventKind::MinimizeStart
                    | WindowEventKind::MinimizeEnd
                    | WindowEventKind::WindowDestroyed
            ) {
                need_eval = true;
            }
        }

        if need_eval {
            self.last_sanity_check = Instant::now();
            self.evaluate_target_transition(observer_factory)?;
        }

        // Update live playtime counters (total + focused).
        self.tick_playtime();

        // Drain completed segments & check worker health without blocking the dedicated capture thread.
        let worker_poll = self
            .worker
            .as_ref()
            .map(|w| (w.take_completed_segments(), w.fatal_error()));
        if let Some((completed, fatal_err)) = worker_poll {
            if !completed.is_empty() {
                self.record_completed_segments(completed);
            }
            if let Some(err_msg) = fatal_err {
                self.consecutive_errors = self.consecutive_errors.saturating_add(1);
                let backoff_ms = (500u64 << self.consecutive_errors.min(4)).min(5000);
                tracing::warn!(
                    "Capture worker error ({}); recovering cleanly after {} ms",
                    err_msg,
                    backoff_ms
                );
                self.last_warning = Some(format!("Capture interrupted ({}); recovering...", err_msg));
                let _ = self.stop_pipeline();
                self.current_target = DesiredTarget::Idle;
                self.retry_after = Some(Instant::now() + Duration::from_millis(backoff_ms));
            } else {
                self.consecutive_errors = 0;
            }
        }
        // Control thread sleeps lightly (~20ms) while dedicated capture thread runs uninterrupted at full FPS.
        std::thread::sleep(Duration::from_millis(20));

        // Mid-recording disk health check every 10s (detects full disk or unplugged USB drive before corruption).
        if self.last_drive_check.elapsed() >= Duration::from_secs(10) {
            self.last_drive_check = Instant::now();
            if self.active_file_path.is_some() || self.paused_for_storage {
                let base = self.cfg.storage.resolved_output_dir();
                if let Err(e) = ensure_storage_writable(&base, MIN_REQUIRED_FREE_BYTES) {
                    // Attempt automatic oldest-session cleanup once before pausing.
                    let _ = enforce_storage_cleanup(
                        &self.cfg.storage,
                        &self.db,
                        self.active_file_path.as_deref(),
                    );
                    if let Err(e2) = ensure_storage_writable(&base, MIN_REQUIRED_FREE_BYTES) {
                        if self.active_file_path.is_some() {
                            tracing::warn!("Disk full or drive unplugged ({}); finalizing segment safely", e2);
                            let _ = self.stop_pipeline();
                            self.current_target = DesiredTarget::Idle;
                        }
                        self.paused_for_storage = true;
                        self.last_warning = Some(e.to_string());
                    }
                } else if self.paused_for_storage {
                    self.paused_for_storage = false;
                    self.last_warning = None;
                }
            }
        }

        // Periodic storage cleanup every 30s.
        if self.last_cleanup_check.elapsed() >= Duration::from_secs(30) {
            self.last_cleanup_check = Instant::now();
            let _ = enforce_storage_cleanup(
                &self.cfg.storage,
                &self.db,
                self.active_file_path.as_deref(),
            );
        }

        Ok(())
    }

    fn evaluate_target_transition(
        &mut self,
        observer_factory: Option<&dyn Fn() -> Box<dyn PacketObserver>>,
    ) -> Result<()> {
        let fg_hwnd = unsafe { GetForegroundWindow() };
        let fg_info = get_window_info(fg_hwnd);
        let fg_game = fg_info.as_ref().and_then(|w| self.matcher.match_window(w));

        // When alt-tab mode is StayUntilClosedOrMinimized and no game is foreground yet,
        // also detect a newly launched visible non-minimized game (e.g., launched while user is on Discord).
        let candidate_game = if fg_game.is_some() {
            fg_game
        } else if !matches!(self.current_target, DesiredTarget::Game(_))
            && self.cfg.recording.alt_tab_behavior == AltTabBehavior::StayUntilClosedOrMinimized
        {
            self.matcher.find_running_game(None)
        } else {
            None
        };

        let (curr_alive, curr_fg) = match &self.current_target {
            DesiredTarget::Game(g) => {
                let hwnd = HWND(g.hwnd_raw as *mut _);
                let alive = is_window_valid(hwnd) && !is_window_minimized(hwnd);
                let is_fg = fg_hwnd == hwnd;
                (alive, is_fg)
            }
            _ => (false, false),
        };

        let desktop_fallback = self.cfg.recording.desktop_fallback_enabled || self.manual_override_desktop;
        let desktop_mon_dev = if desktop_fallback {
            build_desktop_source_spec(&self.cfg.recording.desktop_target)
                .ok()
                .and_then(|(_, d)| d)
        } else {
            None
        };

        let mut next = resolve_next_target(
            &self.current_target,
            candidate_game.as_ref(),
            curr_alive,
            curr_fg,
            self.cfg.recording.alt_tab_behavior,
            desktop_fallback,
            desktop_mon_dev.clone(),
        );

        // If game exited or minimized and desktop fallback is off, see if another game window is still running.
        if matches!(next, DesiredTarget::Idle) && matches!(self.current_target, DesiredTarget::Game(_)) {
            if let Some(other_game) = self.matcher.find_running_game(None) {
                next = DesiredTarget::Game(GameTarget::from(&other_game));
            }
        }

        if next == self.current_target {
            // Even when target didn't change, ensure capture worker is running if it should be.
            if !matches!(next, DesiredTarget::Idle) && self.worker.is_none() {
                self.apply_target_change(next, observer_factory)?;
            }
            return Ok(());
        }

        self.apply_target_change(next, observer_factory)
    }

    fn apply_target_change(
        &mut self,
        next: DesiredTarget,
        observer_factory: Option<&dyn Fn() -> Box<dyn PacketObserver>>,
    ) -> Result<()> {
        // Update playtime session whenever game identity changes.
        match &next {
            DesiredTarget::Game(g) => {
                let same_game = self
                    .play_session
                    .as_ref()
                    .is_some_and(|ps| ps.game_name == g.game_name);
                if !same_game {
                    self.end_active_play_session();
                    if let Ok((gid, sid)) = self.db.start_play_session(
                        &g.game_name,
                        &g.exe_name,
                        &g.exe_path,
                        &g.folder_path,
                    ) {
                        self.play_session = Some(ActivePlaySession {
                            game_id: gid,
                            session_id: sid,
                            game_name: g.game_name.clone(),
                            hwnd_raw: g.hwnd_raw,
                            last_tick: Instant::now(),
                            pending_total_secs: 0,
                            pending_focused_secs: 0,
                            last_db_flush: Instant::now(),
                        });
                    }
                } else if let Some(ps) = self.play_session.as_mut() {
                    ps.hwnd_raw = g.hwnd_raw;
                }
            }
            DesiredTarget::Idle | DesiredTarget::Desktop { .. } => {
                self.end_active_play_session();
            }
        }

        if matches!(next, DesiredTarget::Idle) {
            self.stop_pipeline()?;
            self.current_target = DesiredTarget::Idle;
            return Ok(());
        }

        // Check drive health before writing full sessions.
        let save_file = self.cfg.recording.save_full_sessions;
        let output_path = if save_file {
            let base = self.cfg.storage.resolved_output_dir();
            if let Err(e) = ensure_storage_writable(&base, MIN_REQUIRED_FREE_BYTES) {
                self.paused_for_storage = true;
                self.last_warning = Some(e.to_string());
                tracing::warn!("Storage unavailable; recording to disk paused: {}", e);
                None
            } else {
                self.paused_for_storage = false;
                let _ = enforce_storage_cleanup(
                    &self.cfg.storage,
                    &self.db,
                    self.active_file_path.as_deref(),
                );
                let label = match &next {
                    DesiredTarget::Game(g) => g.game_name.as_str(),
                    DesiredTarget::Desktop { .. } => "Desktop",
                    DesiredTarget::Idle => "Desktop",
                };
                self.file_seq_counter = self.file_seq_counter.wrapping_add(1);
                let fname = format_session_filename(label, Some(self.file_seq_counter % 100));
                Some(sessions_dir(&base).join(fname))
            }
        } else {
            None
        };

        let (spec, effective_video_cfg) = self.build_capture_spec_for_target(&next)?;

        // If capture worker is already running with matching video dimensions, do a seamless hot-swap!
        let can_hot_swap = self.worker.as_ref().is_some_and(|w| {
            let snap = w.snapshot();
            snap.fatal_error.is_none()
                && snap.width == effective_video_cfg.width
                && snap.height == effective_video_cfg.height
                && snap.fps == effective_video_cfg.fps
        });

        let is_game_target = matches!(next, DesiredTarget::Game(_));

        if can_hot_swap {
            let worker = self.worker.as_ref().unwrap();
            let switch_res = worker.switch_source_optional_file(
                spec.clone(),
                output_path.clone(),
                Duration::from_secs(2),
                self.cfg.keyboard_overlay.clone(),
                is_game_target,
            );
            match switch_res {
                Ok(_) => {
                    let completed = worker.take_completed_segments();
                    self.record_completed_segments(completed);
                    let started_at = Local::now().to_rfc3339();
                    self.remember_segment_start(output_path.as_deref(), &started_at);
                    self.active_file_path = output_path;
                    self.active_segment_started_at = Some(started_at);
                    self.active_segment_start_instant = Some(Instant::now());
                    self.current_target = next;
                    return Ok(());
                }
                Err(e) => {
                    if let DesiredTarget::Game(ref g) = next {
                        if let Ok(mon) = find_monitor_for_window(HWND(g.hwnd_raw as *mut _)) {
                            let fallback_spec = CaptureSourceSpec::Monitor {
                                monitor: mon,
                                label: g.game_name.clone(),
                            };
                            if worker
                                .switch_source_optional_file(
                                    fallback_spec,
                                    output_path.clone(),
                                    Duration::from_secs(2),
                                    self.cfg.keyboard_overlay.clone(),
                                    true,
                                )
                                .is_ok()
                            {
                                self.last_warning = Some(format!(
                                    "{} did not deliver window frames (exclusive fullscreen?); capturing monitor instead.",
                                    g.game_name
                                ));
                                let completed = worker.take_completed_segments();
                                self.record_completed_segments(completed);
                                let started_at = Local::now().to_rfc3339();
                                self.remember_segment_start(output_path.as_deref(), &started_at);
                                self.active_file_path = output_path;
                                self.active_segment_started_at = Some(started_at);
                                self.active_segment_start_instant = Some(Instant::now());
                                self.current_target = next;
                                return Ok(());
                            }
                        }
                    }
                    tracing::warn!("Hot-swap failed ({}); restarting capture worker cleanly", e);
                    let _ = self.stop_pipeline();
                }
            }
        } else if self.worker.is_some() {
            let _ = self.stop_pipeline();
        }

        // Start a fresh dedicated CaptureWorker for `next`.
        let obs1 = observer_factory.map(|f| f());
        let started = CaptureWorker::start(
            effective_video_cfg.clone(),
            self.cfg.audio.clone(),
            spec,
            output_path.clone(),
            self.cfg.overlays.hide_capture_border,
            Duration::from_secs(2),
            obs1,
            self.cfg.keyboard_overlay.clone(),
            is_game_target,
        );

        let worker = match started {
            Ok(w) => w,
            Err(e) => {
                if let DesiredTarget::Game(ref g) = next {
                    if let Ok(mon) = find_monitor_for_window(HWND(g.hwnd_raw as *mut _)) {
                        let fallback_spec = CaptureSourceSpec::Monitor {
                            monitor: mon,
                            label: g.game_name.clone(),
                        };
                        let obs2 = observer_factory.map(|f| f());
                        let w = CaptureWorker::start(
                            effective_video_cfg,
                            self.cfg.audio.clone(),
                            fallback_spec,
                            output_path.clone(),
                            self.cfg.overlays.hide_capture_border,
                            Duration::from_secs(2),
                            obs2,
                            self.cfg.keyboard_overlay.clone(),
                            true,
                        )?;
                        self.last_warning = Some(format!(
                            "{} did not deliver window frames (exclusive fullscreen?); capturing monitor instead.",
                            g.game_name
                        ));
                        w
                    } else {
                        return Err(e);
                    }
                } else {
                    return Err(e);
                }
            }
        };

        self.worker = Some(worker);
        let started_at = Local::now().to_rfc3339();
        self.remember_segment_start(output_path.as_deref(), &started_at);
        self.active_file_path = output_path;
        self.active_segment_started_at = Some(started_at);
        self.active_segment_start_instant = Some(Instant::now());
        self.current_target = next;
        Ok(())
    }

    fn build_capture_spec_for_target(
        &self,
        target: &DesiredTarget,
    ) -> Result<(CaptureSourceSpec, recorder_core::VideoQualityConfig)> {
        let mut video_cfg = self.cfg.video.clone();
        match target {
            DesiredTarget::Game(g) => {
                let spec = CaptureSourceSpec::Window {
                    hwnd_raw: g.hwnd_raw,
                    label: g.game_name.clone(),
                    include_overlays: self.cfg.overlays.include_third_party_overlays,
                    strategy: self.cfg.overlays.include_strategy,
                };
                Ok((spec, video_cfg))
            }
            DesiredTarget::Desktop { .. } => {
                let effective_target = match (&self.cfg.recording.desktop_target, &self.cfg.video.preferred_monitor) {
                    (DesktopTarget::Primary, Some(dev)) if !dev.trim().is_empty() => {
                        DesktopTarget::SpecificMonitor {
                            device_name: dev.clone(),
                        }
                    }
                    (other, _) => other.clone(),
                };
                let (spec, _) = build_desktop_source_spec(&effective_target)?;
                if matches!(effective_target, DesktopTarget::AllMonitors) {
                    if let Ok(mons) = enumerate_monitors() {
                        let vb = virtual_desktop_bounds(&mons);
                        video_cfg.width = (vb.width().max(320) as u32) & !1;
                        video_cfg.height = (vb.height().max(240) as u32) & !1;
                    }
                }
                Ok((spec, video_cfg))
            }
            DesiredTarget::Idle => Err(anyhow!("Cannot build capture spec for Idle")),
        }
    }

    fn stop_pipeline(&mut self) -> Result<()> {
        if let Some(worker) = self.worker.take() {
            let mut segments = worker.take_completed_segments();
            if let Ok(summary) = worker.stop() {
                segments.extend(summary.segments);
            }
            if !segments.is_empty() {
                self.record_completed_segments(segments);
            }
        }
        self.active_file_path = None;
        self.active_segment_started_at = None;
        self.active_segment_start_instant = None;
        Ok(())
    }

    fn remember_segment_start(&mut self, path: Option<&Path>, started_at: &str) {
        if let Some(p) = path {
            if self.segment_start_times.len() > 64 {
                self.segment_start_times.clear();
            }
            self.segment_start_times.insert(
                p.to_string_lossy().to_ascii_lowercase(),
                started_at.to_string(),
            );
        }
    }

    fn record_completed_segments(&mut self, segments: Vec<CompletedSegment>) {
        let fps = self.cfg.video.fps.max(1) as f64;
        let ended_at = Local::now().to_rfc3339();
        let codec = self
            .worker
            .as_ref()
            .map(|w| w.snapshot().encoder_name)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.cfg.video.effective_codec().codec.display_name().to_string());

        for seg in segments {
            if !seg.path.exists() {
                continue;
            }
            let meta = std::fs::metadata(&seg.path).ok();
            let file_size = meta
                .as_ref()
                .map(|m| m.len())
                .unwrap_or(seg.bytes_written);
            let duration_secs = if seg.duration_secs > 0.0 {
                seg.duration_secs
            } else {
                seg.packets_written as f64 / fps
            };
            let path_key = seg.path.to_string_lossy().to_ascii_lowercase();
            let started_at = self
                .segment_start_times
                .remove(&path_key)
                .or_else(|| {
                    seg.path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .and_then(crate::db::parse_timestamp_from_filename_stem)
                })
                .or_else(|| {
                    meta.as_ref()
                        .and_then(|m| m.created().ok())
                        .map(|t| {
                            let dt: chrono::DateTime<Local> = t.into();
                            dt.to_rfc3339()
                        })
                })
                .or_else(|| self.active_segment_started_at.clone())
                .unwrap_or_else(|| ended_at.clone());
            let _ = self.db.upsert_recording(&NewRecordingEntry {
                file_path: seg.path.clone(),
                kind: RecordingKind::Session,
                game_name: seg.source_label.clone(),
                started_at,
                ended_at: Some(ended_at.clone()),
                duration_secs,
                file_size_bytes: file_size,
                width: self.cfg.video.width,
                height: self.cfg.video.height,
                fps: self.cfg.video.fps,
                codec: codec.clone(),
                audio_tracks: seg.audio_track_count,
                thumbnail_path: None,
            });
        }
        let _ = enforce_storage_cleanup(
            &self.cfg.storage,
            &self.db,
            self.active_file_path.as_deref(),
        );
    }

    fn tick_playtime(&mut self) {
        let Some(ps) = self.play_session.as_mut() else {
            return;
        };
        let elapsed = ps.last_tick.elapsed();
        if elapsed < Duration::from_secs(1) {
            return;
        }
        let secs = elapsed.as_secs() as i64;
        ps.last_tick += Duration::from_secs(secs as u64);
        ps.pending_total_secs += secs;
        let fg = unsafe { GetForegroundWindow() };
        if fg.0 as isize == ps.hwnd_raw {
            ps.pending_focused_secs += secs;
        }

        if ps.last_db_flush.elapsed() >= Duration::from_secs(10) {
            let dt = std::mem::take(&mut ps.pending_total_secs);
            let df = std::mem::take(&mut ps.pending_focused_secs);
            let _ = self.db.add_playtime_delta(ps.game_id, ps.session_id, dt, df);
            ps.last_db_flush = Instant::now();
        }
    }

    fn end_active_play_session(&mut self) {
        if let Some(ps) = self.play_session.take() {
            let extra = ps.last_tick.elapsed().as_secs() as i64;
            let dt = ps.pending_total_secs + extra;
            let df = ps.pending_focused_secs;
            let _ = self.db.add_playtime_delta(ps.game_id, ps.session_id, dt, df);
            let _ = self.db.end_play_session(ps.session_id);
        }
    }

    pub fn status_snapshot(
        &self,
        replay_buffer_secs: f64,
        replay_buffer_mb: f64,
    ) -> EngineStatusSnapshot {
        let state = if self.paused_for_system {
            "paused_system"
        } else if self.paused_for_storage {
            "paused_storage"
        } else {
            match &self.current_target {
                DesiredTarget::Idle => "idle",
                DesiredTarget::Game(_) => "recording_game",
                DesiredTarget::Desktop { .. } => "recording_desktop",
            }
        };

        let active_game_name = match &self.current_target {
            DesiredTarget::Game(g) => Some(g.game_name.clone()),
            _ => None,
        };

        let (active_source_label, encoder_name, width, height, fps, audio_tracks, audio_levels) =
            if let Some(w) = &self.worker {
                let s = w.snapshot();
                (
                    Some(s.active_source_label),
                    if s.encoder_name.is_empty() {
                        None
                    } else {
                        Some(s.encoder_name)
                    },
                    s.width,
                    s.height,
                    s.fps,
                    s.audio_tracks,
                    s.audio_levels,
                )
            } else {
                (
                    None,
                    None,
                    self.cfg.video.width,
                    self.cfg.video.height,
                    self.cfg.video.fps,
                    0,
                    AudioTrackLevels::default(),
                )
            };

        let elapsed_secs = self
            .active_segment_start_instant
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or(0.0);

        EngineStatusSnapshot {
            state: state.to_string(),
            is_recording: self.worker.is_some(),
            active_source_label,
            active_game_name,
            active_file_path: self
                .active_file_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            elapsed_secs,
            encoder_name,
            width,
            height,
            fps,
            audio_tracks,
            audio_levels,
            replay_buffer_secs,
            replay_buffer_mb,
            replay_buffer_cap_mb: self.cfg.hotkeys.replay_buffer_max_mb,
            desktop_fallback_enabled: self.cfg.recording.desktop_fallback_enabled,
            include_third_party_overlays: self.cfg.overlays.include_third_party_overlays,
            keyboard_on_screen: self.cfg.keyboard_overlay.show_on_screen,
            keyboard_burn_in: self.cfg.keyboard_overlay.burn_into_recording,
            keyboard_style: self.cfg.keyboard_overlay.style,
            storage: inspect_storage_status(&self.cfg.storage),
            last_warning: self.last_warning.clone(),
            last_notification: self.last_notification.clone(),
        }
    }
}

impl Drop for AutoRecorder {
    fn drop(&mut self) {
        let _ = self.stop_pipeline();
        self.end_active_play_session();
    }
}

/// Ensures active recording file path is preserved when querying external callers.
pub fn active_recording_path(recorder: &AutoRecorder) -> Option<&Path> {
    recorder.active_file_path.as_deref()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_game(name: &str, hwnd: isize) -> DetectedGame {
        DetectedGame {
            hwnd_raw: hwnd,
            pid: 1234,
            game_name: name.into(),
            exe_name: format!("{}.exe", name),
            exe_path: PathBuf::from(format!(r"X:\Games\{}\{}.exe", name, name)),
            folder_path: PathBuf::from(format!(r"X:\Games\{}", name)),
            window_title: name.into(),
            reason: "test".into(),
        }
    }

    #[test]
    fn alt_tab_stays_on_game_until_closed_or_minimized() {
        let g = sample_game("Valorant", 42);
        let cur = DesiredTarget::Game(GameTarget::from(&g));

        // User alt-tabs to Discord (foreground_game = None), game still open & not minimized:
        let next = resolve_next_target(
            &cur,
            None,
            true,
            false,
            AltTabBehavior::StayUntilClosedOrMinimized,
            true,
            Some(r"\\.\DISPLAY1".into()),
        );
        assert_eq!(next, cur, "Must stay on game during alt-tab");

        // Now user minimizes the game: must fall back to Desktop!
        let next_min = resolve_next_target(
            &cur,
            None,
            false,
            false,
            AltTabBehavior::StayUntilClosedOrMinimized,
            true,
            Some(r"\\.\DISPLAY1".into()),
        );
        assert!(matches!(next_min, DesiredTarget::Desktop { .. }));

        // With desktop fallback OFF and game minimized: must go Idle!
        let next_idle = resolve_next_target(
            &cur,
            None,
            false,
            false,
            AltTabBehavior::StayUntilClosedOrMinimized,
            false,
            None,
        );
        assert_eq!(next_idle, DesiredTarget::Idle);
    }

    #[test]
    fn alt_tab_switches_on_focus_loss_when_configured() {
        let g = sample_game("Valorant", 42);
        let cur = DesiredTarget::Game(GameTarget::from(&g));
        let next = resolve_next_target(
            &cur,
            None,
            true,
            false,
            AltTabBehavior::SwitchOnFocusLoss,
            true,
            Some(r"\\.\DISPLAY1".into()),
        );
        assert!(matches!(next, DesiredTarget::Desktop { .. }));
    }
}
