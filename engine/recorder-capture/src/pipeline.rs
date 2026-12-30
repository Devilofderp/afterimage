use crate::async_encoder::AsyncVideoEncoder;
use crate::async_muxer::{
    AsyncMuxerWriter, SegmentFinishMeta, DEFAULT_MUXER_QUEUE_CAPACITY,
};
pub use crate::async_muxer::CompletedSegment;
use crate::d3d11::{GpuContext, GpuScaler};
use crate::keyboard_overlay::{
    current_pressed_key_mask, should_burn_in_overlay, GpuOverlayCompositor,
};
use crate::metrics::{MetricsTracker, SessionMetricsReport, TickStageBreakdown};
use crate::source::{ActiveSource, CaptureSourceSpec};
use crate::wgc::WgcSessionDiagnostics;
use anyhow::{anyhow, Context, Result};
use recorder_audio::{
    engine::resolve_audio_track_titles, AudioEngine, AudioTrackId, AudioTrackLevels,
    MultiTrackAudioEncoders, TimedPcmBuffer, AUDIO_SAMPLE_RATE,
};
use recorder_core::{
    enumerate_monitors, find_monitor_for_window, qpc_delta_secs, qpc_frequency, qpc_now,
    AudioConfig, KeyboardOverlayConfig, VideoQualityConfig,
};
use recorder_ffmpeg::{
    EncodedPacket, FfmpegAudioEncoder, FfmpegHwDevice, FfmpegHwEncoder, MkvMuxer, MuxerTemplate,
};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::Threading::{
    CreateWaitableTimerExW, SetWaitableTimer, WaitForSingleObject,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS,
};
use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

struct TimerPeriodGuard;

impl TimerPeriodGuard {
    fn new() -> Self {
        unsafe {
            timeBeginPeriod(1);
        }
        Self
    }
}

impl Drop for TimerPeriodGuard {
    fn drop(&mut self) {
        unsafe {
            timeEndPeriod(1);
        }
    }
}

/// Result of a single QPC-anchored frame pacing decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TickDecision {
    /// Presentation timestamp in `1/fps` ticks strictly anchored to `origin_qpc`.
    pub pts: i64,
    /// Target QPC counter to sleep until before sampling/encoding (equal to `now_qpc` when already due).
    pub wait_until_qpc: i64,
    /// Number of missed `1/fps` frame slots skipped because the previous tick overran wall-clock time.
    pub skipped_slots: u64,
}

/// Pure QPC-anchored video frame slot clock (separated from OS sleep primitives for deterministic testing).
///
/// Maps monotonic Windows QPC time onto the `1/fps` presentation grid anchored to `origin_qpc`:
/// - On time (`now < target_qpc(last_slot + 1)`): sleeps to exact grid `last_slot + 1` (jitter-free CFR).
/// - Overrun (`now >= target_qpc(last_slot + 1)`): snaps `last_slot` forward to the real QPC wall-clock
///   slot `floor((now - origin_qpc) * fps / qpc_freq)` (clamped `>= last_slot + 1`) so video never
///   compresses time (no speed-up), never burst-spins past real time (no slow-motion catch-up), and
///   never accumulates drift against QPC-anchored audio tracks.
#[derive(Debug, Clone)]
pub struct QpcFrameClock {
    fps: u32,
    qpc_freq: i64,
    origin_qpc: i64,
    has_emitted: bool,
    last_slot: i64,
    dropped_slots: u64,
}

impl QpcFrameClock {
    pub fn new(fps: u32, qpc_freq: i64, origin_qpc: i64) -> Self {
        Self {
            fps: fps.max(1),
            qpc_freq: qpc_freq.max(1),
            origin_qpc,
            has_emitted: false,
            last_slot: 0,
            dropped_slots: 0,
        }
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }

    pub fn dropped_slots(&self) -> u64 {
        self.dropped_slots
    }

    pub fn last_slot(&self) -> i64 {
        self.last_slot
    }

    #[inline]
    pub fn slot_to_qpc(&self, slot: i64) -> i64 {
        self.origin_qpc
            + ((slot as i128 * self.qpc_freq as i128) / self.fps as i128) as i64
    }

    #[inline]
    pub fn qpc_to_slot(&self, now_qpc: i64) -> i64 {
        let delta = now_qpc.saturating_sub(self.origin_qpc).max(0) as i128;
        ((delta * self.fps as i128) / self.qpc_freq as i128) as i64
    }

    pub fn plan_next_tick(&mut self, now_qpc: i64) -> TickDecision {
        if !self.has_emitted {
            let wall_slot = self.qpc_to_slot(now_qpc);
            let skipped = wall_slot.max(0) as u64;
            self.has_emitted = true;
            self.last_slot = wall_slot;
            self.dropped_slots = self.dropped_slots.saturating_add(skipped);
            return TickDecision {
                pts: wall_slot,
                wait_until_qpc: now_qpc,
                skipped_slots: skipped,
            };
        }

        let next_slot = self.last_slot + 1;
        let target_qpc = self.slot_to_qpc(next_slot);
        if now_qpc < target_qpc {
            self.last_slot = next_slot;
            TickDecision {
                pts: next_slot,
                wait_until_qpc: target_qpc,
                skipped_slots: 0,
            }
        } else {
            let wall_slot = self.qpc_to_slot(now_qpc).max(next_slot);
            let skipped = (wall_slot - next_slot) as u64;
            self.last_slot = wall_slot;
            self.dropped_slots = self.dropped_slots.saturating_add(skipped);
            TickDecision {
                pts: wall_slot,
                wait_until_qpc: now_qpc,
                skipped_slots: skipped,
            }
        }
    }

    /// Reconciles `pts` after sleeping in case the OS scheduler woke the thread >= 1 frame late.
    pub fn reconcile_after_wait(&mut self, planned_pts: i64, woke_qpc: i64) -> (i64, u64) {
        let woke_slot = self.qpc_to_slot(woke_qpc);
        if woke_slot > planned_pts {
            let extra_skipped = (woke_slot - planned_pts) as u64;
            self.last_slot = woke_slot;
            self.dropped_slots = self.dropped_slots.saturating_add(extra_skipped);
            (woke_slot, extra_skipped)
        } else {
            (planned_pts, 0)
        }
    }
}

/// Steady high-resolution pacer anchored directly to the shared Windows QPC clock.
struct HighResPacer {
    _period_guard: TimerPeriodGuard,
    timer: Option<HANDLE>,
    qpc_freq: i64,
    clock: QpcFrameClock,
}

impl HighResPacer {
    fn new(fps: u32, origin_qpc: i64) -> Self {
        let guard = TimerPeriodGuard::new();
        let timer = unsafe {
            CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
            .ok()
        };
        let qpc_freq = qpc_frequency();
        Self {
            _period_guard: guard,
            timer,
            qpc_freq,
            clock: QpcFrameClock::new(fps, qpc_freq, origin_qpc),
        }
    }

    /// Waits (if ahead of wall-clock) and returns `(qpc_anchored_pts, skipped_slots)`.
    fn wait_next_tick(&mut self) -> (i64, u64) {
        let now = qpc_now();
        let decision = self.clock.plan_next_tick(now);
        if decision.wait_until_qpc <= now {
            return (decision.pts, decision.skipped_slots);
        }

        let target_qpc = decision.wait_until_qpc;
        let wait_secs = (target_qpc - now) as f64 / self.qpc_freq as f64;
        let wait_ns = (wait_secs * 1_000_000_000.0) as u64;
        if let Some(handle) = self.timer {
            if wait_ns > 500_000 {
                let wait_100ns = -(((wait_ns - 250_000) / 100) as i64);
                unsafe {
                    if SetWaitableTimer(handle, &wait_100ns, 0, None, None, false).is_ok() {
                        WaitForSingleObject(handle, 1000);
                    }
                }
            }
        } else if wait_ns > 2_000_000 {
            std::thread::sleep(Duration::from_nanos(wait_ns - 1_000_000));
        }
        while qpc_now() < target_qpc {
            std::hint::spin_loop();
        }

        let woke = qpc_now();
        let (final_pts, extra_skipped) = self.clock.reconcile_after_wait(decision.pts, woke);
        (final_pts, decision.skipped_slots + extra_skipped)
    }
}

impl Drop for HighResPacer {
    fn drop(&mut self) {
        if let Some(handle) = self.timer.take() {
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
    }
}

/// Optional observer notified of every encoded video & audio packet (used by the Phase 4 replay buffer).
pub trait PacketObserver: Send {
    fn on_video_packet(&mut self, pkt: &EncodedPacket, source_label: &str);
    fn on_audio_packet(&mut self, track_idx: u32, pkt: &EncodedPacket);
}

struct PendingSplit {
    trigger_pts: i64,
    output_path: Option<PathBuf>,
    source_label: String,
}

struct DrainingSegment {
    seg_id: u64,
    source_label: String,
    video_start_pts: i64,
    video_end_pts: i64,
    audio_start_pts: i64,
    audio_end_pts: i64,
    first_packet_is_keyframe: bool,
}

#[derive(Debug, Clone)]
pub struct SwitchResult {
    pub new_source_label: String,
    pub wait_for_first_frame_ms: f64,
    pub split_trigger_pts: i64,
    pub new_file_path: Option<PathBuf>,
    pub diagnostics: Option<WgcSessionDiagnostics>,
}

#[derive(Debug, Clone)]
pub struct PipelineSummary {
    pub adapter_name: String,
    pub encoder_name: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub audio_tracks: u32,
    pub segments: Vec<CompletedSegment>,
    pub metrics: SessionMetricsReport,
}

fn resolve_native_dimensions(spec: &CaptureSourceSpec) -> Option<(u32, u32)> {
    match spec {
        CaptureSourceSpec::Monitor { monitor, .. } => Some((monitor.width(), monitor.height())),
        CaptureSourceSpec::Window { hwnd_raw, .. } => {
            let hwnd = HWND(*hwnd_raw as *mut _);
            find_monitor_for_window(hwnd)
                .ok()
                .map(|m| (m.width(), m.height()))
        }
        CaptureSourceSpec::AllMonitors { monitors, .. } => {
            if monitors.is_empty() {
                None
            } else {
                let vb = recorder_core::display::virtual_desktop_bounds(monitors);
                Some((vb.width().max(320) as u32, vb.height().max(240) as u32))
            }
        }
    }
    .or_else(|| {
        enumerate_monitors().ok().and_then(|mons| {
            mons.iter()
                .find(|m| m.is_primary)
                .or_else(|| mons.first())
                .map(|m| (m.width(), m.height()))
        })
    })
}

fn source_game_pid(spec: &CaptureSourceSpec) -> Option<u32> {
    match spec {
        CaptureSourceSpec::Window { hwnd_raw, .. } => {
            let hwnd = HWND(*hwnd_raw as *mut _);
            let mut pid = 0u32;
            unsafe {
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
            }
            if pid != 0 {
                Some(pid)
            } else {
                None
            }
        }
        CaptureSourceSpec::Monitor { .. } | CaptureSourceSpec::AllMonitors { .. } => None,
    }
}

/// Steady-clock zero-copy GPU capture -> D3D11 scaling -> async NVENC + 5-track WASAPI AAC -> MKV pipeline
/// with seamless single-encoder hot-swapping between window and desktop sources.
pub struct CapturePipeline {
    active_source: ActiveSource,
    overlay_compositor: Option<GpuOverlayCompositor>,
    scaler: GpuScaler,
    video_encoder: AsyncVideoEncoder,
    clip_muxer_template: MuxerTemplate,
    hw_device: FfmpegHwDevice,
    gpu: GpuContext,
    video_cfg: VideoQualityConfig,
    capture_cursor: bool,
    hide_capture_border: bool,
    mux_writer: AsyncMuxerWriter,
    active_segment_id: Option<u64>,
    draining_segments: VecDeque<DrainingSegment>,
    active_segment_label: String,
    active_segment_start_pts: i64,
    active_segment_last_pts: Option<i64>,
    active_segment_audio_start_pts: i64,
    active_segment_first_keyframe: Option<bool>,
    pending_splits: VecDeque<PendingSplit>,
    pending_audio_for_split: VecDeque<(u32, EncodedPacket)>,
    completed_segments: Vec<CompletedSegment>,
    next_pts: i64,
    has_submitted_first_frame: bool,
    last_source_frame_seq: u64,
    origin_qpc: i64,
    pacer: HighResPacer,
    metrics: MetricsTracker,
    audio_engine: Option<AudioEngine>,
    audio_encoders: Option<MultiTrackAudioEncoders>,
    last_audio_pts_samples: i64,
    observer: Option<Box<dyn PacketObserver>>,
    keyboard_overlay_cfg: KeyboardOverlayConfig,
    active_source_is_game: bool,
}

impl CapturePipeline {
    /// Starts a video-only capture pipeline (Phase 1 compatibility wrapper).
    pub fn start(
        video_cfg: VideoQualityConfig,
        initial_source: &CaptureSourceSpec,
        initial_output_path: &Path,
        hide_capture_border: bool,
        first_frame_timeout: Duration,
    ) -> Result<Self> {
        let mut audio_cfg = AudioConfig::default();
        audio_cfg.enabled = false;
        Self::start_with_audio(
            video_cfg,
            audio_cfg,
            initial_source,
            Some(initial_output_path),
            hide_capture_border,
            first_frame_timeout,
        )
    }

    /// Starts the full zero-copy video + optional multi-track WASAPI audio capture pipeline.
    /// `initial_output_path` may be `None` when running in replay-buffer-only mode (`save_full_sessions = false`).
    pub fn start_with_audio(
        mut video_cfg: VideoQualityConfig,
        audio_cfg: AudioConfig,
        initial_source: &CaptureSourceSpec,
        initial_output_path: Option<&Path>,
        hide_capture_border: bool,
        first_frame_timeout: Duration,
    ) -> Result<Self> {
        if video_cfg.native_resolution {
            if let Some((nw, nh)) = resolve_native_dimensions(initial_source) {
                video_cfg.width = (nw & !1).max(320);
                video_cfg.height = (nh & !1).max(240);
            }
        }
        video_cfg.validate()?;
        let gpu = GpuContext::new_for_adapter(video_cfg.gpu_adapter.as_deref())?;
        let hw_device = FfmpegHwDevice::from_d3d11_device(&gpu.device)?;
        // Dedicated sibling D3D11 device for the async video encoder thread so NVENC never
        // lock-contends with `afterimage-capture` on `ID3D11Multithread` during 99% game bursts.
        let enc_gpu = gpu.new_sibling_on_same_adapter()?;
        let enc_hw_device = FfmpegHwDevice::from_d3d11_device(&enc_gpu.device)?;
        let encoder = FfmpegHwEncoder::open(&enc_hw_device, &video_cfg)?;
        let scaler = GpuScaler::new(video_cfg.width, video_cfg.height, video_cfg.fps);

        let active_source = ActiveSource::open(
            &gpu,
            initial_source,
            video_cfg.capture_cursor,
            hide_capture_border,
            video_cfg.capture_method,
            video_cfg.fps,
        )?;

        let wait_start = Instant::now();
        while !active_source.has_real_frame() {
            if wait_start.elapsed() >= first_frame_timeout {
                return Err(anyhow!(
                    "Timed out after {:?} waiting for first frame from '{}'",
                    first_frame_timeout,
                    active_source.label()
                ));
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        // Open AAC encoders and initial MKV muxer BEFORE anchoring `origin_qpc` so startup I/O
        // never introduces catch-up duplicate frames or initial A/V offset!
        let audio_encoders = if audio_cfg.enabled {
            let titles = resolve_audio_track_titles(&audio_cfg);
            if titles.is_empty() {
                None
            } else {
                Some(MultiTrackAudioEncoders::open_with_titles(
                    audio_cfg.bitrate_kbps,
                    titles,
                )?)
            }
        } else {
            None
        };

        let muxer_template = Self::create_muxer_template(&encoder, audio_encoders.as_ref())?;
        let clip_muxer_template = Self::create_muxer_template(&encoder, audio_encoders.as_ref())?;
        let video_encoder =
            AsyncVideoEncoder::start(&gpu, enc_gpu, enc_hw_device, encoder, &video_cfg)?;
        let mut mux_writer =
            AsyncMuxerWriter::start(muxer_template, DEFAULT_MUXER_QUEUE_CAPACITY)?;

        let active_segment_id = match initial_output_path {
            Some(path) => Some(mux_writer.open_segment_sync(path.to_path_buf())?),
            None => None,
        };

        let origin_qpc = qpc_now();
        let audio_engine = if audio_cfg.enabled && audio_encoders.is_some() {
            let game_pid = source_game_pid(initial_source);
            Some(AudioEngine::start(audio_cfg, origin_qpc, game_pid))
        } else {
            None
        };

        let pacer = HighResPacer::new(video_cfg.fps, origin_qpc);
        let metrics = MetricsTracker::start();
        let active_source_label = active_source.label().to_string();

        Ok(Self {
            active_source,
            overlay_compositor: None,
            scaler,
            video_encoder,
            clip_muxer_template,
            hw_device,
            gpu,
            capture_cursor: video_cfg.capture_cursor,
            hide_capture_border,
            active_segment_label: active_source_label,
            mux_writer,
            active_segment_id,
            draining_segments: VecDeque::new(),
            active_segment_start_pts: 0,
            active_segment_last_pts: None,
            active_segment_audio_start_pts: 0,
            active_segment_first_keyframe: None,
            pending_splits: VecDeque::new(),
            pending_audio_for_split: VecDeque::new(),
            completed_segments: Vec::new(),
            next_pts: 0,
            has_submitted_first_frame: false,
            last_source_frame_seq: 0,
            origin_qpc,
            pacer,
            metrics,
            video_cfg,
            audio_engine,
            audio_encoders,
            last_audio_pts_samples: 0,
            observer: None,
            keyboard_overlay_cfg: KeyboardOverlayConfig::default(),
            active_source_is_game: matches!(initial_source, CaptureSourceSpec::Window { .. }),
        })
    }

    pub fn set_keyboard_overlay_config(&mut self, cfg: KeyboardOverlayConfig) {
        if cfg.burn_into_recording && self.overlay_compositor.is_none() {
            self.overlay_compositor = GpuOverlayCompositor::new(
                &self.gpu,
                self.video_cfg.width,
                self.video_cfg.height,
            )
            .ok();
        }
        self.keyboard_overlay_cfg = cfg;
    }

    pub fn set_active_source_is_game(&mut self, is_game: bool) {
        self.active_source_is_game = is_game;
    }

    fn create_muxer_template(
        encoder: &FfmpegHwEncoder,
        audio_encoders: Option<&MultiTrackAudioEncoders>,
    ) -> Result<MuxerTemplate> {
        if let Some(aencs) = audio_encoders {
            let refs = aencs.encoder_refs();
            let titles = aencs.track_title_strs();
            MuxerTemplate::from_encoders(encoder, &refs, &titles)
        } else {
            MuxerTemplate::from_encoders(encoder, &[], &[])
        }
    }

    pub fn set_packet_observer(&mut self, observer: Option<Box<dyn PacketObserver>>) {
        self.observer = observer;
    }

    /// Opens an MP4 clip muxer from the immutable `MuxerTemplate` without touching the active encoder thread.
    pub fn open_clip_mp4_muxer(&self, output_mp4_path: &Path) -> Result<MkvMuxer> {
        self.clip_muxer_template.open_mp4_muxer(output_mp4_path)
    }

    pub fn audio_encoder_refs(&self) -> Vec<&FfmpegAudioEncoder> {
        self.audio_encoders
            .as_ref()
            .map(|a| a.encoder_refs())
            .unwrap_or_default()
    }

    pub fn audio_track_titles(&self) -> Vec<&str> {
        self.audio_encoders
            .as_ref()
            .map(|a| a.track_title_strs())
            .unwrap_or_default()
    }

    pub fn audio_track_count(&self) -> u32 {
        self.audio_encoders
            .as_ref()
            .map(|a| a.track_count() as u32)
            .unwrap_or(0)
    }

    pub fn audio_levels(&self) -> AudioTrackLevels {
        self.audio_engine
            .as_ref()
            .map(|e| e.levels())
            .unwrap_or_default()
    }

    pub fn set_audio_game_pid(&self, pid: Option<u32>) {
        if let Some(engine) = &self.audio_engine {
            engine.set_game_pid(pid);
        }
    }

    /// Exposes a track test buffer for deterministic multi-track verification.
    pub fn audio_test_track_buffer(&self, track: AudioTrackId) -> Option<Arc<TimedPcmBuffer>> {
        self.audio_engine
            .as_ref()
            .map(|e| e.test_track_buffer(track))
    }

    pub fn origin_qpc(&self) -> i64 {
        self.origin_qpc
    }

    pub fn active_diagnostics(&self) -> Option<WgcSessionDiagnostics> {
        self.active_source.primary_diagnostics().cloned()
    }

    pub fn active_source_label(&self) -> &str {
        self.active_source.label()
    }

    pub fn is_active_source_closed_or_minimized(&self) -> bool {
        self.active_source.is_closed_or_minimized()
    }

    pub fn encoder_name(&self) -> &str {
        self.video_encoder.encoder_name()
    }

    pub fn adapter_name(&self) -> &str {
        &self.gpu.adapter_name
    }

    pub fn encoded_frames(&self) -> i64 {
        self.next_pts
    }

    pub fn video_config(&self) -> &VideoQualityConfig {
        &self.video_cfg
    }

    pub fn sample_gpu_metrics(&mut self) {
        self.metrics.sample_gpu_during();
    }

    pub fn take_completed_segments(&mut self) -> Vec<CompletedSegment> {
        let mut out = std::mem::take(&mut self.completed_segments);
        out.extend(self.mux_writer.take_completed_segments());
        out
    }

    /// Runs the capture/encode loop for the requested duration at the steady configured FPS.
    pub fn record_for(&mut self, duration: Duration) -> Result<()> {
        let target_frames = ((duration.as_secs_f64() * self.video_cfg.fps as f64).round() as i64)
            .max(1);
        let end_pts = self.next_pts + target_frames;
        let mid_pts = self.next_pts + (target_frames / 2);
        let mut sampled_gpu = false;
        while self.next_pts < end_pts {
            self.step_frame(false)?;
            if !sampled_gpu && self.next_pts >= mid_pts {
                self.metrics.sample_gpu_during();
                sampled_gpu = true;
            }
        }
        Ok(())
    }

    /// Seamlessly switches to a new source (window <-> desktop) without restarting the encoder.
    /// Also retargets Track 3 (Game) WASAPI process loopback to the new source's PID (or None for desktop).
    pub fn switch_source(
        &mut self,
        new_spec: &CaptureSourceSpec,
        new_output_path: &Path,
        wait_timeout: Duration,
    ) -> Result<SwitchResult> {
        self.switch_source_optional_file(new_spec, Some(new_output_path), wait_timeout)
    }

    pub fn switch_source_optional_file(
        &mut self,
        new_spec: &CaptureSourceSpec,
        new_output_path: Option<&Path>,
        wait_timeout: Duration,
    ) -> Result<SwitchResult> {
        let wait_start = Instant::now();
        let new_source = ActiveSource::open(
            &self.gpu,
            new_spec,
            self.capture_cursor,
            self.hide_capture_border,
            self.video_cfg.capture_method,
            self.video_cfg.fps,
        )
        .with_context(|| format!("Failed to open new source '{}'", new_spec.label()))?;

        // Keep ticking the existing source while waiting for the new source's first real frame.
        while !new_source.has_real_frame() {
            if wait_start.elapsed() >= wait_timeout {
                return Err(anyhow!(
                    "Timed out after {:?} waiting for first real frame from '{}'",
                    wait_timeout,
                    new_source.label()
                ));
            }
            self.step_frame(false)?;
        }

        let wait_ms = wait_start.elapsed().as_secs_f64() * 1000.0;
        let new_label = new_source.label().to_string();
        let diag = new_source.primary_diagnostics().cloned();

        // Retarget Track 3 (Game audio) immediately on source swap.
        self.set_audio_game_pid(source_game_pid(new_spec));
        self.active_source_is_game = matches!(new_spec, CaptureSourceSpec::Window { .. });

        // Swap the active source now that a real GPU frame is ready, then drop old source cleanly.
        self.scaler.clear_input_view_cache();
        let old_source = std::mem::replace(&mut self.active_source, new_source);
        drop(old_source);
        self.last_source_frame_seq = 0;

        let split_trigger_pts = self.next_pts;
        self.pending_splits.push_back(PendingSplit {
            trigger_pts: split_trigger_pts,
            output_path: new_output_path.map(Path::to_path_buf),
            source_label: new_label.clone(),
        });

        // Immediately encode the first real frame of the new source as a forced IDR keyframe.
        self.step_frame(true)?;

        Ok(SwitchResult {
            new_source_label: new_label,
            wait_for_first_frame_ms: wait_ms,
            split_trigger_pts,
            new_file_path: new_output_path.map(Path::to_path_buf),
            diagnostics: diag,
        })
    }

    /// Executes a single QPC-anchored capture -> scale/overlay -> async handoff -> packet drain -> audio tick.
    pub fn step_frame(&mut self, force_keyframe: bool) -> Result<()> {
        self.mux_writer.check_error()?;
        self.video_encoder.check_error()?;
        let (pts, skipped_slots) = self.pacer.wait_next_tick();
        let work_start = Instant::now();

        let t_sample = Instant::now();
        let sample = self
            .active_source
            .sample_frame(&self.gpu, &self.hw_device)
            .ok_or_else(|| {
                anyhow!(
                    "Active source '{}' had no available frame",
                    self.active_source.label()
                )
            })?;
        let sample_ms = t_sample.elapsed().as_secs_f64() * 1000.0;

        let is_repeat =
            sample.frame_seq == self.last_source_frame_seq && self.has_submitted_first_frame;
        self.last_source_frame_seq = sample.frame_seq;

        let t_scale = Instant::now();
        let handoff_slot = self.video_encoder.acquire_handoff_slot()?;
        let should_burn_keys =
            should_burn_in_overlay(&self.keyboard_overlay_cfg, self.active_source_is_game);

        if should_burn_keys {
            if self.overlay_compositor.is_none() {
                self.overlay_compositor = GpuOverlayCompositor::new(
                    &self.gpu,
                    self.video_cfg.width,
                    self.video_cfg.height,
                )
                .ok();
            }
            if let Some(comp) = self.overlay_compositor.as_mut() {
                let comp_tex = comp.composite_texture().clone();
                self.scaler.copy_or_scale_to_bgra(
                    &self.gpu,
                    &self.hw_device,
                    &sample.texture,
                    sample.crop,
                    &comp_tex,
                    0,
                )?;
                {
                    let _lock = self.hw_device.lock();
                    comp.draw_overlay_onto_composite(
                        &self.gpu,
                        &self.keyboard_overlay_cfg,
                        current_pressed_key_mask(),
                    )?;
                    unsafe {
                        self.gpu.context.CopyResource(&handoff_slot.texture, &comp_tex);
                    }
                }
            } else {
                self.scaler.copy_or_scale_to_bgra(
                    &self.gpu,
                    &self.hw_device,
                    &sample.texture,
                    sample.crop,
                    &handoff_slot.texture,
                    0,
                )?;
            }
        } else {
            self.scaler.copy_or_scale_to_bgra(
                &self.gpu,
                &self.hw_device,
                &sample.texture,
                sample.crop,
                &handoff_slot.texture,
                0,
            )?;
        }

        let is_first_frame = !self.has_submitted_first_frame;
        self.has_submitted_first_frame = true;
        self.next_pts = pts + 1;

        self.video_encoder
            .submit_handoff_slot(handoff_slot, pts, force_keyframe || is_first_frame)?;
        let scale_ms = t_scale.elapsed().as_secs_f64() * 1000.0;

        // Drain any already-encoded video packets from the async encoder thread without blocking.
        let t_mux = Instant::now();
        let mut encode_ms = 0.0f64;
        for batch in self.video_encoder.drain_ready_batches() {
            encode_ms = encode_ms.max(batch.encode_ms);
            if !batch.packets.is_empty() {
                self.route_video_packets(batch.packets)?;
            }
        }
        let mux_ms = t_mux.elapsed().as_secs_f64() * 1000.0;

        let t_audio = Instant::now();
        self.drain_and_route_audio()?;
        let audio_ms = t_audio.elapsed().as_secs_f64() * 1000.0;

        let work_ms = work_start.elapsed().as_secs_f64() * 1000.0;
        let stages = TickStageBreakdown {
            sample_ms,
            scale_ms,
            encode_ms,
            mux_ms,
            audio_ms,
        };
        if work_ms > 12.0 || skipped_slots > 0 {
            tracing::warn!(
                "Capture tick spike pts={} skipped={} total={:.2}ms (sample={:.2}ms scale={:.2}ms bg_encode={:.2}ms mux={:.2}ms audio={:.2}ms)",
                pts,
                skipped_slots,
                work_ms,
                sample_ms,
                scale_ms,
                encode_ms,
                mux_ms,
                audio_ms
            );
        }
        self.metrics
            .record_tick_with_stages(work_ms, stages, is_repeat, skipped_slots);
        Ok(())
    }

    fn video_pts_to_audio_samples(&self, video_pts: i64) -> i64 {
        ((video_pts as i128 * AUDIO_SAMPLE_RATE as i128) / (self.video_cfg.fps.max(1) as i128))
            as i64
    }

    fn drain_and_route_audio(&mut self) -> Result<()> {
        let blocks = match self.audio_engine.as_mut() {
            Some(engine) => engine.drain_ready_blocks(),
            None => return Ok(()),
        };
        if blocks.is_empty() {
            return Ok(());
        }
        let mut encoded = Vec::new();
        if let Some(aencs) = self.audio_encoders.as_mut() {
            for block in &blocks {
                let pkts = aencs.encode_block(block)?;
                encoded.extend(pkts);
            }
        }
        self.route_audio_packets(encoded)
    }

    fn route_video_packets(&mut self, packets: Vec<EncodedPacket>) -> Result<()> {
        for pkt in packets {
            while let Some(front) = self.pending_splits.front() {
                if pkt.pts >= front.trigger_pts {
                    let split = self.pending_splits.pop_front().unwrap();
                    let audio_split_pts = self.video_pts_to_audio_samples(pkt.pts);

                    // Move old segment into draining queue if audio still has ~60 ms in flight, else finish asynchronously.
                    if let Some(old_seg_id) = self.active_segment_id.take() {
                        let old_end_pts = self
                            .active_segment_last_pts
                            .map(|p| p + 1)
                            .unwrap_or(pkt.pts)
                            .max(self.active_segment_start_pts);
                        if self.audio_encoders.is_some()
                            && self.last_audio_pts_samples < audio_split_pts
                        {
                            self.draining_segments.push_back(DrainingSegment {
                                seg_id: old_seg_id,
                                source_label: self.active_segment_label.clone(),
                                video_start_pts: self.active_segment_start_pts,
                                video_end_pts: old_end_pts,
                                audio_start_pts: self.active_segment_audio_start_pts,
                                audio_end_pts: audio_split_pts,
                                first_packet_is_keyframe: self
                                    .active_segment_first_keyframe
                                    .unwrap_or(false),
                            });
                        } else {
                            self.queue_finish_segment(
                                old_seg_id,
                                self.active_segment_label.clone(),
                                self.active_segment_start_pts,
                                old_end_pts,
                                self.active_segment_first_keyframe.unwrap_or(false),
                            )?;
                        }
                    }

                    self.active_segment_id = match &split.output_path {
                        Some(p) => Some(self.mux_writer.open_segment_async(p.clone())?),
                        None => None,
                    };
                    self.active_segment_label = split.source_label;
                    self.active_segment_start_pts = pkt.pts;
                    self.active_segment_last_pts = None;
                    self.active_segment_audio_start_pts = audio_split_pts;
                    self.active_segment_first_keyframe = Some(pkt.is_keyframe);
                    if !pkt.is_keyframe {
                        tracing::warn!(
                            "Split at PTS {} did not land on a keyframe (encoder={})",
                            pkt.pts,
                            self.video_encoder.encoder_name()
                        );
                    }
                    // Release any audio packets held across the async encoder latency window for this split.
                    if !self.pending_audio_for_split.is_empty() {
                        let held: Vec<(u32, EncodedPacket)> =
                            self.pending_audio_for_split.drain(..).collect();
                        self.route_audio_packets(held)?;
                    }
                } else {
                    break;
                }
            }

            if self.active_segment_first_keyframe.is_none() {
                self.active_segment_first_keyframe = Some(pkt.is_keyframe);
            }

            if let Some(obs) = self.observer.as_mut() {
                obs.on_video_packet(&pkt, &self.active_segment_label);
            }

            if let Some(seg_id) = self.active_segment_id {
                let pkt_pts = pkt.pts;
                self.mux_writer
                    .write_video_packet(seg_id, pkt, self.active_segment_start_pts)?;
                self.active_segment_last_pts = Some(
                    self.active_segment_last_pts
                        .map_or(pkt_pts, |prev| prev.max(pkt_pts)),
                );
            }
        }
        Ok(())
    }

    fn route_audio_packets(&mut self, packets: Vec<(u32, EncodedPacket)>) -> Result<()> {
        let split_audio_cutoff = self
            .pending_splits
            .front()
            .map(|s| self.video_pts_to_audio_samples(s.trigger_pts) - 2048);

        for (track_idx, pkt) in packets {
            if let Some(cutoff) = split_audio_cutoff {
                if pkt.pts >= cutoff {
                    self.pending_audio_for_split.push_back((track_idx, pkt));
                    continue;
                }
            }
            if pkt.pts > self.last_audio_pts_samples {
                self.last_audio_pts_samples = pkt.pts;
            }
            if let Some(obs) = self.observer.as_mut() {
                obs.on_audio_packet(track_idx, &pkt);
            }

            // Route to the segment whose audio range contains `pkt.pts`.
            // Allow AAC encoder priming packets (e.g. -1024 samples) at segment start so Matroska
            // CodecDelay and MP4 edit lists align the first decoded audio sample to exact 0.000s.
            let mut target_seg: Option<(u64, i64)> = None;
            let mut matched_draining = false;
            for dm in self.draining_segments.iter() {
                if pkt.pts < dm.audio_end_pts {
                    if pkt.pts >= dm.audio_start_pts - 2048 {
                        target_seg = Some((dm.seg_id, dm.audio_start_pts));
                    }
                    matched_draining = true;
                    break;
                }
            }
            if !matched_draining {
                if let Some(seg_id) = self.active_segment_id {
                    if pkt.pts >= self.active_segment_audio_start_pts - 2048 {
                        target_seg = Some((seg_id, self.active_segment_audio_start_pts));
                    }
                }
            }
            if let Some((seg_id, start_pts)) = target_seg {
                self.mux_writer
                    .write_audio_packet(seg_id, track_idx, pkt, start_pts)?;
            }
        }

        // Queue finalization for any draining segments whose audio horizon has been passed.
        while let Some(front) = self.draining_segments.front() {
            if self.last_audio_pts_samples >= front.audio_end_pts + 2048 {
                let dm = self.draining_segments.pop_front().unwrap();
                self.queue_finish_segment(
                    dm.seg_id,
                    dm.source_label,
                    dm.video_start_pts,
                    dm.video_end_pts,
                    dm.first_packet_is_keyframe,
                )?;
            } else {
                break;
            }
        }
        Ok(())
    }

    fn queue_finish_segment(
        &self,
        seg_id: u64,
        source_label: String,
        start_pts: i64,
        end_pts: i64,
        first_packet_is_keyframe: bool,
    ) -> Result<()> {
        self.mux_writer.finish_segment_async(
            seg_id,
            SegmentFinishMeta {
                source_label,
                start_pts,
                end_pts,
                fps: self.video_cfg.fps,
                first_packet_is_keyframe,
            },
        )
    }

    /// Flushes remaining queued/delayed video & audio packets and waits for the async encoder
    /// and disk-writer threads to finalize and close all open MKVs cleanly.
    pub fn finish(mut self) -> Result<PipelineSummary> {
        let encoder_name = self.video_encoder.encoder_name().to_string();
        let flushed_batches = self.video_encoder.flush_and_join()?;
        for batch in flushed_batches {
            if !batch.packets.is_empty() {
                self.route_video_packets(batch.packets)?;
            }
        }
        if !self.pending_audio_for_split.is_empty() {
            let held: Vec<(u32, EncodedPacket)> = self.pending_audio_for_split.drain(..).collect();
            self.route_audio_packets(held)?;
        }

        if self.audio_engine.is_some() && self.audio_encoders.is_some() {
            // Wait briefly for the 60 ms audio safety window to catch up to the final video frame.
            let target_audio_sample = self.video_pts_to_audio_samples(self.next_pts);
            let wait_limit = Instant::now() + Duration::from_millis(90);
            while qpc_delta_secs(self.origin_qpc, qpc_now())
                < (target_audio_sample as f64 / AUDIO_SAMPLE_RATE as f64) + 0.065
                && Instant::now() < wait_limit
            {
                std::thread::sleep(Duration::from_millis(5));
            }

            let final_blocks = self
                .audio_engine
                .as_mut()
                .unwrap()
                .drain_up_to_sample(target_audio_sample);
            let mut final_audio_pkts = Vec::new();
            if let Some(aencs) = self.audio_encoders.as_mut() {
                for block in &final_blocks {
                    final_audio_pkts.extend(aencs.encode_block(block)?);
                }
                final_audio_pkts.extend(aencs.flush()?);
            }
            self.route_audio_packets(final_audio_pkts)?;
        }

        while let Some(dm) = self.draining_segments.pop_front() {
            self.queue_finish_segment(
                dm.seg_id,
                dm.source_label,
                dm.video_start_pts,
                dm.video_end_pts,
                dm.first_packet_is_keyframe,
            )?;
        }
        if let Some(seg_id) = self.active_segment_id.take() {
            let label = self.active_segment_label.clone();
            let start_pts = self.active_segment_start_pts;
            let end_pts = self
                .active_segment_last_pts
                .map(|p| p + 1)
                .unwrap_or(self.next_pts)
                .max(start_pts);
            let kf = self.active_segment_first_keyframe.unwrap_or(false);
            self.queue_finish_segment(seg_id, label, start_pts, end_pts, kf)?;
        }

        let audio_tracks = self.audio_track_count();
        let writer_segments = self.mux_writer.shutdown_and_join()?;
        self.completed_segments.extend(writer_segments);

        let metrics = self.metrics.finish();
        let repeat_pct = if metrics.total_ticks > 0 {
            (metrics.repeated_frames as f64 / metrics.total_ticks as f64) * 100.0
        } else {
            0.0
        };
        tracing::info!(
            "Capture session finished: dur={:.2}s ticks={} repeated_frames={} ({:.1}%) dropped={} avg={:.2}ms p99={:.2}ms max={:.2}ms | stages max(sample={:.2} scale={:.2} encode={:.2} mux={:.2} audio={:.2} ms)",
            metrics.elapsed_secs,
            metrics.total_ticks,
            metrics.repeated_frames,
            repeat_pct,
            metrics.dropped_frames,
            metrics.avg_frame_work_ms,
            metrics.p99_frame_work_ms,
            metrics.max_frame_work_ms,
            metrics.max_stages.sample_ms,
            metrics.max_stages.scale_ms,
            metrics.max_stages.encode_ms,
            metrics.max_stages.mux_ms,
            metrics.max_stages.audio_ms,
        );
        Ok(PipelineSummary {
            adapter_name: self.gpu.adapter_name.clone(),
            encoder_name,
            width: self.video_cfg.width,
            height: self.video_cfg.height,
            fps: self.video_cfg.fps,
            audio_tracks,
            segments: self.completed_segments,
            metrics,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use recorder_core::{EncoderBackend, RateControl, VideoCodec};
    use recorder_ffmpeg::{export_trimmed_mp4, probe_media_file, VideoEncoder};

    #[test]
    fn qpc_frame_clock_no_drift_and_no_slowmo_catchup_under_stalls() {
        let freq: i64 = 10_000_000; // 10 MHz (standard Windows QPC frequency)
        let origin: i64 = 50_000_000;
        let fps: u32 = 60;
        let mut clock = QpcFrameClock::new(fps, freq, origin);

        let ms_to_qpc = |ms: f64| -> i64 { (ms * (freq as f64) / 1000.0).round() as i64 };

        // Simulated frame work durations (ms):
        // - 30 smooth frames (3 ms)
        // - Heavy Overwatch stalls: 25, 42, 85, 150, 60 ms
        // - Sustained 40 FPS overload: 120 frames taking 25 ms each (= 3.0 s real time)
        // - Instant GPU load drop (killcam/menu): 120 fast ticks taking 3 ms each (= 2.0 s real time)
        let mut work_ms_schedule = Vec::new();
        work_ms_schedule.extend(std::iter::repeat(3.0).take(30));
        work_ms_schedule.extend([25.0, 42.0, 85.0, 150.0, 60.0]);
        work_ms_schedule.extend(std::iter::repeat(25.0).take(120));
        work_ms_schedule.extend(std::iter::repeat(3.0).take(120));

        let mut now_qpc = origin;
        let mut emitted: Vec<(i64, i64, bool)> = Vec::new(); // (pts, capture_qpc, slept)

        for (idx, work_ms) in work_ms_schedule.iter().enumerate() {
            let decision = clock.plan_next_tick(now_qpc);
            let slept = decision.wait_until_qpc > now_qpc;
            if slept {
                now_qpc = decision.wait_until_qpc;
            }
            let (pts, _) = clock.reconcile_after_wait(decision.pts, now_qpc);

            if let Some(&(prev_pts, _, _)) = emitted.last() {
                assert!(
                    pts > prev_pts,
                    "PTS must be strictly monotonic at frame {}: {} <= {}",
                    idx,
                    pts,
                    prev_pts
                );
            }

            // Verify every frame's stamped PTS stays within 1 frame of real wall-clock QPC!
            let wall_secs = (now_qpc - origin) as f64 / freq as f64;
            let pts_secs = pts as f64 / fps as f64;
            assert!(
                (wall_secs - pts_secs).abs() <= (1.0 / fps as f64) + 1e-6,
                "Frame {} drifted from QPC clock: wall={:.4}s pts={:.4}s",
                idx,
                wall_secs,
                pts_secs
            );

            emitted.push((pts, now_qpc, slept));
            now_qpc += ms_to_qpc(*work_ms);
        }

        // Verify zero cumulative drift at end of session.
        let last_pts = emitted.last().unwrap().0;
        let final_video_dur = (last_pts + 1) as f64 / fps as f64;
        let final_wall_secs = (emitted.last().unwrap().1 - origin) as f64 / freq as f64;
        assert!(
            (final_video_dur - final_wall_secs).abs() <= (2.0 / fps as f64),
            "Cumulative video drift detected: video_dur={:.4}s vs wall={:.4}s",
            final_video_dur,
            final_wall_secs
        );

        // Verify ZERO >60 Hz slow-motion catch-up burst when GPU load eases into the final 120 fast ticks!
        let recovery_start = emitted.len() - 120;
        let recovery_slice = &emitted[recovery_start..];
        // Skip the very first recovery tick (which may execute immediately after the last 25 ms stall);
        // every subsequent fast tick MUST sleep to pace at 60 Hz!
        for w in recovery_slice[1..].windows(2) {
            let dt_ms = (w[1].1 - w[0].1) as f64 * 1000.0 / freq as f64;
            assert!(
                w[1].2,
                "Expected pacer to sleep during recovery instead of burst-spinning (dt={:.2} ms)",
                dt_ms
            );
            assert!(
                dt_ms >= 16.0 && dt_ms <= 17.5,
                "Recovery tick spacing should be steady 60 Hz (~16.67 ms), got {:.2} ms",
                dt_ms
            );
            assert_eq!(w[1].0 - w[0].0, 1, "Recovery ticks must step PTS by +1");
        }
        assert!(
            clock.dropped_slots() > 0,
            "Expected dropped slots to be counted during 25-150 ms stalls"
        );
    }

    #[test]
    fn qpc_frame_clock_reconciles_late_os_timer_wakeup() {
        let freq: i64 = 10_000_000;
        let origin: i64 = 1_000_000;
        let mut clock = QpcFrameClock::new(60, freq, origin);

        let d0 = clock.plan_next_tick(origin);
        assert_eq!(d0.pts, 0);

        // Frame 1 planned normally while ahead of target (3 ms elapsed).
        let d1 = clock.plan_next_tick(origin + 30_000);
        assert_eq!(d1.pts, 1);
        assert!(d1.wait_until_qpc > origin + 30_000);

        // Simulate OS scheduler preempting the sleep so we wake up at 100 ms (slot 6) instead of 16.7 ms!
        let (reconciled_pts, extra_skipped) = clock.reconcile_after_wait(d1.pts, origin + 1_000_000);
        assert_eq!(reconciled_pts, 6);
        assert_eq!(extra_skipped, 5);
        assert_eq!(clock.last_slot(), 6);

        // Next tick at 103 ms must sleep until slot 7 (116.7 ms) rather than burst-spinning.
        let d2 = clock.plan_next_tick(origin + 1_030_000);
        assert_eq!(d2.pts, 7);
        assert!(d2.wait_until_qpc > origin + 1_030_000);
    }

    #[test]
    fn nvenc_mkv_mp4_and_trimmed_export_preserve_wall_clock_duration_across_stalls() {
        let Ok(gpu) = GpuContext::new() else {
            return;
        };
        let Ok(hw_device) = FfmpegHwDevice::from_d3d11_device(&gpu.device) else {
            return;
        };

        let video_cfg = VideoQualityConfig {
            width: 1280,
            height: 720,
            fps: 60,
            codec: VideoCodec::Hevc,
            encoder_backend: EncoderBackend::Auto,
            rate_control: RateControl::Vbr {
                target_kbps: 8_000,
                max_kbps: 12_000,
            },
            keyframe_interval_secs: 1,
            ..Default::default()
        };
        let Ok(mut enc) = FfmpegHwEncoder::open(&hw_device, &video_cfg) else {
            return;
        };
        let mut aenc = FfmpegAudioEncoder::open_aac(AUDIO_SAMPLE_RATE, 2, 192).unwrap();

        let tmp_dir = std::env::temp_dir().join(format!(
            "afterimage_stall_sync_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let mkv_path = tmp_dir.join("stalled_session.mkv");
        let clip_mp4_path = tmp_dir.join("stalled_clip.mp4");
        let trimmed_mp4_path = tmp_dir.join("stalled_trimmed.mp4");

        let mut mkv_muxer = enc
            .open_mkv_muxer_with_audio(&mkv_path, &[&aenc], &["Full Mix"])
            .unwrap();
        let mut mp4_muxer = enc
            .open_mp4_muxer_with_audio(&clip_mp4_path, &[&aenc], &["Full Mix"])
            .unwrap();

        // Build a 3.0-second QPC-anchored PTS schedule with simulated 50 ms, 100 ms, and 150 ms stalls
        // interleaved with normal 60 FPS ticks (total wall span = 180 ticks = 3.000 s, fewer than 180 frames).
        let mut video_pts_schedule: Vec<i64> = Vec::new();
        let mut p: i64 = 0;
        while p < 180 {
            video_pts_schedule.push(p);
            if p == 20 {
                p += 3; // 50 ms stall
            } else if p == 55 {
                p += 6; // 100 ms stall
            } else if p == 100 {
                p += 9; // 150 ms stall
            } else if p == 140 {
                p += 4; // 67 ms stall
            } else {
                p += 1;
            }
        }
        assert!(
            video_pts_schedule.len() < 170,
            "Schedule should simulate dropped frames"
        );
        let last_vpts = *video_pts_schedule.last().unwrap();
        let expected_secs = (last_vpts + 1) as f64 / 60.0;

        let mut prev_pts: Option<i64> = None;
        let mut prev_dts: Option<i64> = None;
        let mut emitted_video_pkts = 0usize;
        for (i, &pts) in video_pts_schedule.iter().enumerate() {
            let gpu_frame = enc.acquire_gpu_frame().unwrap();
            let pkts = enc.encode_frame(gpu_frame, pts, i == 0).unwrap();
            for pkt in &pkts {
                emitted_video_pkts += 1;
                assert!(pkt.dts <= pkt.pts, "DTS {} exceeded PTS {}", pkt.dts, pkt.pts);
                if let Some(pp) = prev_pts {
                    assert!(pkt.pts > pp, "Non-monotonic video PTS: {} <= {}", pkt.pts, pp);
                }
                if let Some(pd) = prev_dts {
                    assert!(pkt.dts > pd, "Non-monotonic video DTS: {} <= {}", pkt.dts, pd);
                }
                prev_pts = Some(pkt.pts);
                prev_dts = Some(pkt.dts);
                mkv_muxer.write_packet(pkt, 0).unwrap();
                mp4_muxer.write_packet(pkt, 0).unwrap();
            }
        }
        for pkt in &enc.flush().unwrap() {
            emitted_video_pkts += 1;
            assert!(pkt.dts <= pkt.pts, "Flushed DTS {} > PTS {}", pkt.dts, pkt.pts);
            if let Some(pp) = prev_pts {
                assert!(pkt.pts > pp, "Non-monotonic flushed video PTS: {} <= {}", pkt.pts, pp);
            }
            if let Some(pd) = prev_dts {
                assert!(pkt.dts > pd, "Non-monotonic flushed video DTS: {} <= {}", pkt.dts, pd);
            }
            prev_pts = Some(pkt.pts);
            prev_dts = Some(pkt.dts);
            mkv_muxer.write_packet(pkt, 0).unwrap();
            mp4_muxer.write_packet(pkt, 0).unwrap();
        }
        assert_eq!(
            emitted_video_pkts,
            video_pts_schedule.len(),
            "Async NVENC pipeline (delay=4) + flush must emit every submitted frame with zero loss"
        );

        // Write QPC-anchored 48 kHz audio spanning the exact same real duration.
        let target_audio_samples = ((last_vpts + 1) * AUDIO_SAMPLE_RATE as i64) / 60;
        let frame_sz = aenc.frame_size() as i64;
        let silence = vec![0.0f32; (frame_sz as usize) * 2];
        let mut sample_pos = 0i64;
        while sample_pos + frame_sz <= target_audio_samples {
            for apkt in &aenc.encode_interleaved_f32(&silence, sample_pos).unwrap() {
                mkv_muxer.write_audio_packet(0, apkt, 0).unwrap();
                mp4_muxer.write_audio_packet(0, apkt, 0).unwrap();
            }
            sample_pos += frame_sz;
        }
        for apkt in &aenc.flush().unwrap() {
            mkv_muxer.write_audio_packet(0, apkt, 0).unwrap();
            mp4_muxer.write_audio_packet(0, apkt, 0).unwrap();
        }

        mkv_muxer.finish().unwrap();
        mp4_muxer.finish().unwrap();

        let mkv_info = probe_media_file(&mkv_path).unwrap();
        assert!(
            (mkv_info.duration_secs - expected_secs).abs() <= 0.06,
            "MKV duration drifted under stalls: got {:.3}s, expected {:.3}s",
            mkv_info.duration_secs,
            expected_secs
        );

        let mp4_info = probe_media_file(&clip_mp4_path).unwrap();
        assert!(
            (mp4_info.duration_secs - expected_secs).abs() <= 0.06,
            "MP4 clip duration drifted under stalls: got {:.3}s, expected {:.3}s",
            mp4_info.duration_secs,
            expected_secs
        );

        // Verify trimmed MP4 export preserves wall-clock duration across the 100ms & 150ms stalls (0.5s..2.5s = 2.0s).
        export_trimmed_mp4(&mkv_path, &trimmed_mp4_path, 0.5, 2.5, &[1.0], |_| {}).unwrap();
        let trimmed_info = probe_media_file(&trimmed_mp4_path).unwrap();
        assert!(
            (trimmed_info.duration_secs - 2.0).abs() <= 0.08,
            "Trimmed MP4 export compressed stalled timeline: got {:.3}s, expected ~2.000s",
            trimmed_info.duration_secs
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn clip_thumbnail_extracts_midpoint_frame_not_start_frame() {
        use recorder_ffmpeg::{generate_clip_thumbnail_bmp, generate_thumbnail_bmp_at_fraction};
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
            D3D11_USAGE_DEFAULT, ID3D11RenderTargetView, ID3D11Texture2D,
        };
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

        let Ok(gpu) = GpuContext::new() else {
            return;
        };
        let Ok(hw_device) = FfmpegHwDevice::from_d3d11_device(&gpu.device) else {
            return;
        };

        let width = 320u32;
        let height = 180u32;
        let video_cfg = VideoQualityConfig {
            width,
            height,
            fps: 30,
            codec: VideoCodec::H264,
            encoder_backend: EncoderBackend::Auto,
            rate_control: RateControl::Cqp { qp: 20 },
            keyframe_interval_secs: 1,
            ..Default::default()
        };
        let Ok(mut enc) = FfmpegHwEncoder::open(&hw_device, &video_cfg) else {
            return;
        };
        let mut scaler = GpuScaler::new(width, height, 30);

        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut src_tex: Option<ID3D11Texture2D> = None;
        unsafe {
            gpu.device
                .CreateTexture2D(&desc, None, Some(&mut src_tex))
                .unwrap();
        }
        let src_tex = src_tex.unwrap();
        let mut rtv: Option<ID3D11RenderTargetView> = None;
        unsafe {
            gpu.device
                .CreateRenderTargetView(&src_tex, None, Some(&mut rtv))
                .unwrap();
        }
        let rtv = rtv.unwrap();

        let tmp_dir = std::env::temp_dir().join(format!(
            "afterimage_clip_mid_thumb_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let mp4_path = tmp_dir.join("two_color_clip.mp4");
        let start_bmp = tmp_dir.join("start.bmp");
        let mid_bmp = tmp_dir.join("midpoint.bmp");

        let mut muxer = enc.open_mp4_muxer(&mp4_path).unwrap();
        // 3.0s @ 30fps = 90 frames: first 1.2s (frames 0..36) solid BLUE, rest (frames 36..90) solid RED.
        for f in 0..90i64 {
            let color = if f < 36 {
                [0.05f32, 0.15, 0.95, 1.0] // Blue
            } else {
                [0.95f32, 0.10, 0.05, 1.0] // Red
            };
            {
                let _lock = hw_device.lock();
                unsafe {
                    gpu.context.ClearRenderTargetView(&rtv, &color);
                }
            }
            let gpu_frame = enc.acquire_gpu_frame().unwrap();
            scaler
                .prepare_encoder_frame(
                    &gpu,
                    &hw_device,
                    &src_tex,
                    None,
                    gpu_frame.texture(),
                    gpu_frame.array_index(),
                    enc.uses_bgra_input(),
                )
                .unwrap();
            for pkt in &enc.encode_frame(gpu_frame, f, f == 0).unwrap() {
                muxer.write_packet(pkt, 0).unwrap();
            }
        }
        for pkt in &enc.flush().unwrap() {
            muxer.write_packet(pkt, 0).unwrap();
        }
        muxer.finish().unwrap();

        generate_thumbnail_bmp_at_fraction(&mp4_path, &start_bmp, 64, 36, 0.05, 0.0).unwrap();
        generate_clip_thumbnail_bmp(&mp4_path, &mid_bmp, 64, 36).unwrap();

        let read_center_bgr = |bmp_path: &Path| -> (u8, u8, u8) {
            let bytes = std::fs::read(bmp_path).unwrap();
            assert!(bytes.len() >= 54 + 64 * 36 * 3);
            let y = 18usize;
            let x = 32usize;
            let off = 54 + y * (64 * 3) + x * 3;
            (bytes[off], bytes[off + 1], bytes[off + 2])
        };

        let (sb, _sg, sr) = read_center_bgr(&start_bmp);
        let (mb, _mg, mr) = read_center_bgr(&mid_bmp);
        assert!(
            sb > 170 && sr < 70,
            "Expected start thumbnail to be blue, got BGR=({},{},{})",
            sb,
            _sg,
            sr
        );
        assert!(
            mr > 170 && mb < 70,
            "Expected clip midpoint (50%) thumbnail to be red, got BGR=({},{},{})",
            mb,
            _mg,
            mr
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn async_pipeline_burns_keyboard_overlay_when_master_enabled_and_hides_when_off() {
        use crate::keyboard_overlay::{
            set_synthetic_key_mask_for_test, KEY_BIT_D, KEY_BIT_LMB, KEY_BIT_W,
        };
        use crate::wgc::ensure_winrt_initialized;
        use recorder_core::{CaptureMethod, KeyboardOverlayStyle, OverlayIncludeStrategy};
        use recorder_ffmpeg::generate_thumbnail_bmp_at_fraction;
        use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
        use std::sync::Arc;
        use windows::Win32::Foundation::{COLORREF, LPARAM, LRESULT, RECT, WPARAM};
        use windows::Win32::Graphics::Gdi::{
            BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, InvalidateRect,
            PAINTSTRUCT,
        };
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
            PeekMessageW, PostQuitMessage, RegisterClassW, SetWindowPos, ShowWindow,
            TranslateMessage, CS_HREDRAW, CS_VREDRAW, HWND_TOPMOST, MSG, PM_REMOVE,
            SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_SHOWNOACTIVATE, WM_CLOSE,
            WM_DESTROY, WM_ERASEBKGND, WM_PAINT, WM_QUIT, WNDCLASSW, WS_EX_TOPMOST, WS_POPUP,
            WS_VISIBLE,
        };
        use windows_core::PCWSTR;

        ensure_winrt_initialized();
        unsafe extern "system" fn blue_wnd_proc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            match msg {
                WM_ERASEBKGND => LRESULT(1),
                WM_PAINT => {
                    let mut ps = PAINTSTRUCT::default();
                    let hdc = BeginPaint(hwnd, &mut ps);
                    let mut rc = RECT::default();
                    let _ = GetClientRect(hwnd, &mut rc);
                    // Solid pure blue RGB(20, 40, 220) -> COLORREF 0x00BBGGRR
                    let brush = CreateSolidBrush(COLORREF(0x00DC_2814));
                    FillRect(hdc, &rc, brush);
                    let _ = DeleteObject(brush.into());
                    let _ = EndPaint(hwnd, &mut ps);
                    LRESULT(0)
                }
                WM_CLOSE => {
                    let _ = DestroyWindow(hwnd);
                    LRESULT(0)
                }
                WM_DESTROY => {
                    PostQuitMessage(0);
                    LRESULT(0)
                }
                _ => DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let ready = Arc::new(AtomicIsize::new(0));
        let ready_bg = Arc::clone(&ready);
        let wnd_thread = std::thread::spawn(move || unsafe {
            let hinst = GetModuleHandleW(None).unwrap();
            let cls: Vec<u16> = "AfterimageKbBurnInTestWnd\0".encode_utf16().collect();
            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(blue_wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: PCWSTR(cls.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
            let title: Vec<u16> = "Afterimage KB Overlay Burn-In Test\0".encode_utf16().collect();
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST,
                PCWSTR(cls.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_POPUP | WS_VISIBLE,
                160,
                120,
                640,
                360,
                None,
                None,
                Some(hinst.into()),
                None,
            )
            .unwrap();
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = InvalidateRect(Some(hwnd), None, false);
            ready_bg.store(hwnd.0 as isize, Ordering::Release);
            let mut msg = MSG::default();
            while !stop_bg.load(Ordering::Acquire) {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_QUIT {
                        stop_bg.store(true, Ordering::Release);
                        break;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(Duration::from_millis(8));
            }
            let _ = DestroyWindow(hwnd);
        });

        while ready.load(Ordering::Acquire) == 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(150));
        let hwnd_raw = ready.load(Ordering::Acquire);

        let tmp_dir = std::env::temp_dir().join(format!(
            "afterimage_kb_burnin_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let mkv_on = tmp_dir.join("kb_on.mkv");
        let mkv_off = tmp_dir.join("kb_off.mkv");
        let bmp_on = tmp_dir.join("kb_on.bmp");
        let bmp_off = tmp_dir.join("kb_off.bmp");

        let spec = CaptureSourceSpec::Window {
            hwnd_raw,
            label: "KbTestGame".to_string(),
            include_overlays: false,
            strategy: OverlayIncludeStrategy::Auto,
        };
        let vcfg = VideoQualityConfig {
            width: 1280,
            height: 720,
            fps: 60,
            codec: VideoCodec::Hevc,
            encoder_backend: EncoderBackend::Auto,
            rate_control: RateControl::Cqp { qp: 18 },
            capture_method: CaptureMethod::Wgc,
            capture_cursor: false,
            keyframe_interval_secs: 1,
            ..Default::default()
        };

        set_synthetic_key_mask_for_test(KEY_BIT_W | KEY_BIT_D | KEY_BIT_LMB);

        // 1) Master ON: overlay MUST visibly burn into bottom-left region of recorded frame.
        {
            let mut pipe =
                CapturePipeline::start(vcfg.clone(), &spec, &mkv_on, true, Duration::from_secs(3))
                    .unwrap();
            pipe.set_active_source_is_game(true);
            pipe.set_keyboard_overlay_config(KeyboardOverlayConfig {
                burn_into_recording: true,
                show_on_screen: false,
                disable_in_desktop_mode: true,
                style: KeyboardOverlayStyle::ObsidianCrimson,
                position_x_pct: 0.03,
                position_y_pct: 0.72,
                scale: 1.0,
                opacity: 0.95,
            });
            pipe.record_for(Duration::from_millis(400)).unwrap();
            let summary = pipe.finish().unwrap();
            assert!(
                summary.metrics.dropped_frames <= 1,
                "Expected <= 1 dropped startup frame in debug build, got {}",
                summary.metrics.dropped_frames
            );
        }

        // 2) Master OFF (even with show_on_screen=true): overlay MUST NOT burn into recorded frame.
        {
            let mut pipe =
                CapturePipeline::start(vcfg, &spec, &mkv_off, true, Duration::from_secs(3))
                    .unwrap();
            pipe.set_active_source_is_game(true);
            pipe.set_keyboard_overlay_config(KeyboardOverlayConfig {
                burn_into_recording: false,
                show_on_screen: true,
                disable_in_desktop_mode: false,
                style: KeyboardOverlayStyle::ObsidianCrimson,
                position_x_pct: 0.03,
                position_y_pct: 0.72,
                scale: 1.0,
                opacity: 0.95,
            });
            pipe.record_for(Duration::from_millis(400)).unwrap();
            let _ = pipe.finish().unwrap();
        }

        set_synthetic_key_mask_for_test(0);
        stop.store(true, Ordering::Release);
        let _ = wnd_thread.join();

        generate_thumbnail_bmp_at_fraction(&mkv_on, &bmp_on, 320, 180, 0.5, 0.0).unwrap();
        generate_thumbnail_bmp_at_fraction(&mkv_off, &bmp_off, 320, 180, 0.5, 0.0).unwrap();

        let count_crimson_and_dark_in_overlay_roi = |bmp_path: &Path| -> (usize, usize) {
            let bytes = std::fs::read(bmp_path).unwrap();
            let w = 320usize;
            let mut crimson = 0usize;
            let mut non_blue = 0usize;
            // Bottom-left quadrant where overlay sits (x: 8..130, y: 120..176).
            for y in 120..176 {
                for x in 8..130 {
                    let off = 54 + y * (w * 3) + x * 3;
                    let b = bytes[off];
                    let _g = bytes[off + 1];
                    let r = bytes[off + 2];
                    if r > 150 && b < 90 {
                        crimson += 1;
                    }
                    if b < 120 {
                        non_blue += 1;
                    }
                }
            }
            (crimson, non_blue)
        };

        let (on_crimson, on_non_blue) = count_crimson_and_dark_in_overlay_roi(&bmp_on);
        let (off_crimson, off_non_blue) = count_crimson_and_dark_in_overlay_roi(&bmp_off);
        let _ = std::fs::remove_dir_all(&tmp_dir);

        assert!(
            on_crimson >= 25 && on_non_blue >= 400,
            "Expected visible Keyboard & Mouse overlay with crimson pressed keys when Master ON, got crimson={} non_blue={}",
            on_crimson,
            on_non_blue
        );
        assert_eq!(
            off_crimson, 0,
            "Expected 0 crimson overlay pixels when Master OFF, got {}",
            off_crimson
        );
        assert!(
            off_non_blue < 40,
            "Expected pure blue frame when Master OFF, got non_blue={}",
            off_non_blue
        );
    }
}
