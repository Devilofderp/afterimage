use crate::d3d11::{GpuContext, GpuScaler};
use crate::keyboard_overlay::{current_pressed_key_mask, GpuOverlayCompositor};
use crate::metrics::{MetricsTracker, SessionMetricsReport};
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
    EncodedPacket, FfmpegAudioEncoder, FfmpegHwDevice, FfmpegHwEncoder, MkvMuxer, VideoEncoder,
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

/// Steady high-resolution pacer anchored directly to the shared Windows QPC clock.
struct HighResPacer {
    _period_guard: TimerPeriodGuard,
    timer: Option<HANDLE>,
    fps: u32,
    qpc_freq: i64,
    origin_qpc: i64,
    tick_index: u64,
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
        Self {
            _period_guard: guard,
            timer,
            fps: fps.max(1),
            qpc_freq: qpc_frequency(),
            origin_qpc,
            tick_index: 0,
        }
    }

    fn wait_next_tick(&mut self) {
        self.tick_index += 1;
        let target_qpc = self.origin_qpc
            + ((self.tick_index as i128 * self.qpc_freq as i128) / self.fps as i128) as i64;
        let now = qpc_now();
        if now >= target_qpc {
            return;
        }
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

struct DrainingMuxer {
    muxer: MkvMuxer,
    source_label: String,
    video_start_pts: i64,
    audio_start_pts: i64,
    audio_end_pts: i64,
    first_packet_is_keyframe: bool,
}

#[derive(Debug, Clone)]
pub struct CompletedSegment {
    pub path: PathBuf,
    pub source_label: String,
    pub packets_written: u64,
    pub audio_packets_written: u64,
    pub audio_track_count: u32,
    pub bytes_written: u64,
    pub start_pts: i64,
    pub first_packet_is_keyframe: bool,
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

/// Steady-clock zero-copy GPU capture -> D3D11 scaling -> NVENC + 5-track WASAPI AAC -> MKV pipeline
/// with seamless single-encoder hot-swapping between window and desktop sources.
pub struct CapturePipeline {
    gpu: GpuContext,
    hw_device: FfmpegHwDevice,
    encoder: FfmpegHwEncoder,
    scaler: GpuScaler,
    video_cfg: VideoQualityConfig,
    capture_cursor: bool,
    hide_capture_border: bool,
    active_source: ActiveSource,
    active_muxer: Option<MkvMuxer>,
    draining_muxers: VecDeque<DrainingMuxer>,
    active_segment_label: String,
    active_segment_start_pts: i64,
    active_segment_audio_start_pts: i64,
    active_segment_first_keyframe: Option<bool>,
    pending_splits: VecDeque<PendingSplit>,
    completed_segments: Vec<CompletedSegment>,
    next_pts: i64,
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
    overlay_compositor: Option<GpuOverlayCompositor>,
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
        let encoder = FfmpegHwEncoder::open(&hw_device, &video_cfg)?;
        let scaler = GpuScaler::new(video_cfg.width, video_cfg.height, video_cfg.fps);

        let active_source = ActiveSource::open(
            &gpu,
            initial_source,
            video_cfg.capture_cursor,
            hide_capture_border,
            video_cfg.capture_method,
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

        let active_muxer = match initial_output_path {
            Some(path) => Some(Self::open_segment_muxer(
                &encoder,
                audio_encoders.as_ref(),
                path,
            )?),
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

        Ok(Self {
            gpu,
            hw_device,
            encoder,
            scaler,
            capture_cursor: video_cfg.capture_cursor,
            hide_capture_border,
            active_segment_label: active_source.label().to_string(),
            active_source,
            active_muxer,
            draining_muxers: VecDeque::new(),
            active_segment_start_pts: 0,
            active_segment_audio_start_pts: 0,
            active_segment_first_keyframe: None,
            pending_splits: VecDeque::new(),
            completed_segments: Vec::new(),
            next_pts: 0,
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
            overlay_compositor: None,
        })
    }

    pub fn set_keyboard_overlay_config(&mut self, cfg: KeyboardOverlayConfig) {
        self.keyboard_overlay_cfg = cfg;
    }

    pub fn set_active_source_is_game(&mut self, is_game: bool) {
        self.active_source_is_game = is_game;
    }

    fn open_segment_muxer(
        encoder: &FfmpegHwEncoder,
        audio_encoders: Option<&MultiTrackAudioEncoders>,
        path: &Path,
    ) -> Result<MkvMuxer> {
        if let Some(aencs) = audio_encoders {
            let refs = aencs.encoder_refs();
            let titles = aencs.track_title_strs();
            encoder.open_mkv_muxer_with_audio(path, &refs, &titles)
        } else {
            encoder.open_mkv_muxer(path)
        }
    }

    pub fn set_packet_observer(&mut self, observer: Option<Box<dyn PacketObserver>>) {
        self.observer = observer;
    }

    pub fn video_encoder(&self) -> &FfmpegHwEncoder {
        &self.encoder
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
        self.encoder.encoder_name()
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
        std::mem::take(&mut self.completed_segments)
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

    /// Executes a single steady-clock capture -> scale -> encode -> audio mix/encode -> mux tick.
    pub fn step_frame(&mut self, force_keyframe: bool) -> Result<()> {
        if self.next_pts > 0 {
            self.pacer.wait_next_tick();
        }
        let work_start = Instant::now();

        let sample = self
            .active_source
            .sample_frame(&self.gpu, &self.hw_device)
            .ok_or_else(|| {
                anyhow!(
                    "Active source '{}' had no available frame",
                    self.active_source.label()
                )
            })?;

        let is_repeat = sample.frame_seq == self.last_source_frame_seq && self.next_pts > 0;
        self.last_source_frame_seq = sample.frame_seq;

        let gpu_frame = self.encoder.acquire_gpu_frame()?;
        let should_burn_keys = self.keyboard_overlay_cfg.burn_into_recording
            && (!self.keyboard_overlay_cfg.disable_in_desktop_mode || self.active_source_is_game);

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
                {
                    let _lock = self.hw_device.lock();
                    self.scaler
                        .scale_to_bgra(&self.gpu, &sample.texture, sample.crop, &comp_tex)?;
                    comp.draw_overlay_onto_composite(
                        &self.gpu,
                        &self.keyboard_overlay_cfg,
                        current_pressed_key_mask(),
                    )?;
                }
                self.scaler.scale_to_nv12(
                    &self.gpu,
                    &self.hw_device,
                    &comp_tex,
                    None,
                    gpu_frame.texture(),
                    gpu_frame.array_index(),
                )?;
            } else {
                self.scaler.scale_to_nv12(
                    &self.gpu,
                    &self.hw_device,
                    &sample.texture,
                    sample.crop,
                    gpu_frame.texture(),
                    gpu_frame.array_index(),
                )?;
            }
        } else {
            self.scaler.scale_to_nv12(
                &self.gpu,
                &self.hw_device,
                &sample.texture,
                sample.crop,
                gpu_frame.texture(),
                gpu_frame.array_index(),
            )?;
        }

        let pts = self.next_pts;
        self.next_pts += 1;

        let is_first_frame = pts == 0;
        let packets =
            self.encoder
                .encode_frame(gpu_frame, pts, force_keyframe || is_first_frame)?;
        self.route_video_packets(packets)?;

        self.drain_and_route_audio()?;

        let work_ms = work_start.elapsed().as_secs_f64() * 1000.0;
        self.metrics.record_tick(work_ms, is_repeat);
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

                    // Move old muxer into draining queue if audio still has ~60 ms in flight, else finish immediately.
                    if let Some(old_muxer) = self.active_muxer.take() {
                        if self.audio_encoders.is_some()
                            && self.last_audio_pts_samples < audio_split_pts
                        {
                            self.draining_muxers.push_back(DrainingMuxer {
                                muxer: old_muxer,
                                source_label: self.active_segment_label.clone(),
                                video_start_pts: self.active_segment_start_pts,
                                audio_start_pts: self.active_segment_audio_start_pts,
                                audio_end_pts: audio_split_pts,
                                first_packet_is_keyframe: self
                                    .active_segment_first_keyframe
                                    .unwrap_or(false),
                            });
                        } else {
                            self.finish_muxer(
                                old_muxer,
                                self.active_segment_label.clone(),
                                self.active_segment_start_pts,
                                self.active_segment_first_keyframe.unwrap_or(false),
                            )?;
                        }
                    }

                    self.active_muxer = match &split.output_path {
                        Some(p) => Some(Self::open_segment_muxer(
                            &self.encoder,
                            self.audio_encoders.as_ref(),
                            p,
                        )?),
                        None => None,
                    };
                    self.active_segment_label = split.source_label;
                    self.active_segment_start_pts = pkt.pts;
                    self.active_segment_audio_start_pts = audio_split_pts;
                    self.active_segment_first_keyframe = Some(pkt.is_keyframe);
                    if !pkt.is_keyframe {
                        tracing::warn!(
                            "Split at PTS {} did not land on a keyframe (encoder={})",
                            pkt.pts,
                            self.encoder.encoder_name()
                        );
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

            if let Some(muxer) = self.active_muxer.as_mut() {
                muxer.write_packet(&pkt, self.active_segment_start_pts)?;
            }
        }
        Ok(())
    }

    fn route_audio_packets(&mut self, packets: Vec<(u32, EncodedPacket)>) -> Result<()> {
        for (track_idx, pkt) in packets {
            if pkt.pts > self.last_audio_pts_samples {
                self.last_audio_pts_samples = pkt.pts;
            }
            if let Some(obs) = self.observer.as_mut() {
                obs.on_audio_packet(track_idx, &pkt);
            }

            // Route to the segment whose audio range contains `pkt.pts`.
            // Allow AAC encoder priming packets (e.g. -1024 samples) at segment start so Matroska
            // CodecDelay and MP4 edit lists align the first decoded audio sample to exact 0.000s.
            let mut routed_to_draining = false;
            for dm in self.draining_muxers.iter_mut() {
                if pkt.pts < dm.audio_end_pts {
                    if pkt.pts >= dm.audio_start_pts - 2048 {
                        dm.muxer
                            .write_audio_packet(track_idx, &pkt, dm.audio_start_pts)?;
                    }
                    routed_to_draining = true;
                    break;
                }
            }
            if !routed_to_draining {
                if let Some(muxer) = self.active_muxer.as_mut() {
                    if pkt.pts >= self.active_segment_audio_start_pts - 2048 {
                        muxer.write_audio_packet(
                            track_idx,
                            &pkt,
                            self.active_segment_audio_start_pts,
                        )?;
                    }
                }
            }
        }

        // Close any draining muxers whose audio horizon has been passed.
        while let Some(front) = self.draining_muxers.front() {
            if self.last_audio_pts_samples >= front.audio_end_pts + 2048 {
                let dm = self.draining_muxers.pop_front().unwrap();
                self.finish_muxer(
                    dm.muxer,
                    dm.source_label,
                    dm.video_start_pts,
                    dm.first_packet_is_keyframe,
                )?;
            } else {
                break;
            }
        }
        Ok(())
    }

    fn finish_muxer(
        &mut self,
        muxer: MkvMuxer,
        source_label: String,
        start_pts: i64,
        first_packet_is_keyframe: bool,
    ) -> Result<()> {
        let seg = CompletedSegment {
            path: muxer.path().to_path_buf(),
            source_label,
            packets_written: muxer.packets_written(),
            audio_packets_written: muxer.audio_packets_written(),
            audio_track_count: muxer.audio_track_count(),
            bytes_written: muxer.bytes_written(),
            start_pts,
            first_packet_is_keyframe,
        };
        muxer.finish()?;
        self.completed_segments.push(seg);
        Ok(())
    }

    /// Flushes remaining delayed video & audio packets and finalizes all open MKVs cleanly.
    pub fn finish(mut self) -> Result<PipelineSummary> {
        let flushed_video = self.encoder.flush()?;
        self.route_video_packets(flushed_video)?;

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

        while let Some(dm) = self.draining_muxers.pop_front() {
            self.finish_muxer(
                dm.muxer,
                dm.source_label,
                dm.video_start_pts,
                dm.first_packet_is_keyframe,
            )?;
        }
        if let Some(muxer) = self.active_muxer.take() {
            let label = self.active_segment_label.clone();
            let start_pts = self.active_segment_start_pts;
            let kf = self.active_segment_first_keyframe.unwrap_or(false);
            self.finish_muxer(muxer, label, start_pts, kf)?;
        }

        let audio_tracks = self.audio_track_count();
        Ok(PipelineSummary {
            adapter_name: self.gpu.adapter_name.clone(),
            encoder_name: self.encoder.encoder_name().to_string(),
            width: self.video_cfg.width,
            height: self.video_cfg.height,
            fps: self.video_cfg.fps,
            audio_tracks,
            segments: self.completed_segments,
            metrics: self.metrics.finish(),
        })
    }
}
