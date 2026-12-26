use crate::d3d11::{GpuContext, GpuScaler};
use crate::metrics::{MetricsTracker, SessionMetricsReport};
use crate::source::{ActiveSource, CaptureSourceSpec};
use crate::wgc::WgcSessionDiagnostics;
use anyhow::{anyhow, Context, Result};
use recorder_core::VideoQualityConfig;
use recorder_ffmpeg::{EncodedPacket, FfmpegHwDevice, FfmpegHwEncoder, MkvMuxer, VideoEncoder};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::Threading::{
    CreateWaitableTimerExW, SetWaitableTimer, WaitForSingleObject,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS,
};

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

struct HighResPacer {
    _period_guard: TimerPeriodGuard,
    timer: Option<HANDLE>,
    frame_interval_ns: u128,
    origin: Instant,
    tick_index: u64,
}

impl HighResPacer {
    fn new(fps: u32) -> Self {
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
        let frame_interval_ns = 1_000_000_000u128 / (fps.max(1) as u128);
        Self {
            _period_guard: guard,
            timer,
            frame_interval_ns,
            origin: Instant::now(),
            tick_index: 0,
        }
    }

    fn wait_next_tick(&mut self) {
        self.tick_index += 1;
        let target_ns = (self.tick_index as u128) * self.frame_interval_ns;
        let elapsed_ns = self.origin.elapsed().as_nanos();
        if elapsed_ns >= target_ns {
            // If we fell behind by more than 4 frames (e.g., system stall), re-anchor clock smoothly.
            if elapsed_ns - target_ns > self.frame_interval_ns * 4 {
                self.origin = Instant::now();
                self.tick_index = 0;
            }
            return;
        }
        let wait_ns = target_ns - elapsed_ns;
        if let Some(handle) = self.timer {
            if wait_ns > 500_000 {
                // Relative negative due time in 100-nanosecond units; leave 0.25 ms margin for tight finish.
                let wait_100ns = -(((wait_ns - 250_000) / 100) as i64);
                unsafe {
                    if SetWaitableTimer(handle, &wait_100ns, 0, None, None, false).is_ok() {
                        WaitForSingleObject(handle, 1000);
                    }
                }
            }
        } else if wait_ns > 2_000_000 {
            std::thread::sleep(Duration::from_nanos((wait_ns - 1_000_000) as u64));
        }
        // Short spin finish (< 0.25 ms) for steady 60.00 FPS cadence.
        while self.origin.elapsed().as_nanos() < target_ns {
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

struct PendingSplit {
    trigger_pts: i64,
    output_path: PathBuf,
    source_label: String,
}

#[derive(Debug, Clone)]
pub struct CompletedSegment {
    pub path: PathBuf,
    pub source_label: String,
    pub packets_written: u64,
    pub bytes_written: u64,
    pub start_pts: i64,
    pub first_packet_is_keyframe: bool,
}

#[derive(Debug, Clone)]
pub struct SwitchResult {
    pub new_source_label: String,
    pub wait_for_first_frame_ms: f64,
    pub split_trigger_pts: i64,
    pub new_file_path: PathBuf,
    pub diagnostics: Option<WgcSessionDiagnostics>,
}

#[derive(Debug, Clone)]
pub struct PipelineSummary {
    pub adapter_name: String,
    pub encoder_name: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub segments: Vec<CompletedSegment>,
    pub metrics: SessionMetricsReport,
}

/// Steady-clock zero-copy GPU capture -> D3D11 scaling -> NVENC -> MKV pipeline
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
    active_segment_label: String,
    active_segment_start_pts: i64,
    active_segment_first_keyframe: Option<bool>,
    pending_splits: VecDeque<PendingSplit>,
    completed_segments: Vec<CompletedSegment>,
    next_pts: i64,
    last_source_frame_seq: u64,
    pacer: HighResPacer,
    metrics: MetricsTracker,
}

impl CapturePipeline {
    pub fn start(
        video_cfg: VideoQualityConfig,
        initial_source: &CaptureSourceSpec,
        initial_output_path: &Path,
        hide_capture_border: bool,
        first_frame_timeout: Duration,
    ) -> Result<Self> {
        video_cfg.validate()?;
        let gpu = GpuContext::new()?;
        let hw_device = FfmpegHwDevice::from_d3d11_device(&gpu.device)?;
        let encoder = FfmpegHwEncoder::open(&hw_device, &video_cfg)?;
        let scaler = GpuScaler::new(video_cfg.width, video_cfg.height, video_cfg.fps);

        let active_source = ActiveSource::open(
            &gpu,
            initial_source,
            video_cfg.capture_cursor,
            hide_capture_border,
        )?;

        // Wait for the initial source's first real GPU frame so the recording never opens on black.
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

        let active_muxer = encoder.open_mkv_muxer(initial_output_path)?;
        let pacer = HighResPacer::new(video_cfg.fps);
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
            active_muxer: Some(active_muxer),
            active_segment_start_pts: 0,
            active_segment_first_keyframe: None,
            pending_splits: VecDeque::new(),
            completed_segments: Vec::new(),
            next_pts: 0,
            last_source_frame_seq: 0,
            pacer,
            metrics,
            video_cfg,
        })
    }

    pub fn active_diagnostics(&self) -> Option<WgcSessionDiagnostics> {
        self.active_source.primary_diagnostics().cloned()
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

    pub fn sample_gpu_metrics(&mut self) {
        self.metrics.sample_gpu_during();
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

    /// Seamlessly switches to a new source (window <-> desktop) without restarting the encoder:
    /// 1. Opens the new WGC source beside the current active source.
    /// 2. Keeps recording the old source at steady 60 FPS until the new source delivers its first real frame.
    /// 3. Swaps to the new source, forces an IDR keyframe on that exact frame, and splits cleanly into a new MKV file.
    pub fn switch_source(
        &mut self,
        new_spec: &CaptureSourceSpec,
        new_output_path: &Path,
        wait_timeout: Duration,
    ) -> Result<SwitchResult> {
        let wait_start = Instant::now();
        let new_source = ActiveSource::open(
            &self.gpu,
            new_spec,
            self.capture_cursor,
            self.hide_capture_border,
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

        // Swap the active source now that a real GPU frame is ready, then drop old source cleanly.
        let old_source = std::mem::replace(&mut self.active_source, new_source);
        drop(old_source);
        self.last_source_frame_seq = 0;

        let split_trigger_pts = self.next_pts;
        self.pending_splits.push_back(PendingSplit {
            trigger_pts: split_trigger_pts,
            output_path: new_output_path.to_path_buf(),
            source_label: new_label.clone(),
        });

        // Immediately encode the first real frame of the new source as a forced IDR keyframe.
        self.step_frame(true)?;

        Ok(SwitchResult {
            new_source_label: new_label,
            wait_for_first_frame_ms: wait_ms,
            split_trigger_pts,
            new_file_path: new_output_path.to_path_buf(),
            diagnostics: diag,
        })
    }

    /// Executes a single steady-clock capture -> scale -> encode -> mux tick.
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
        self.scaler.scale_to_nv12(
            &self.gpu,
            &self.hw_device,
            &sample.texture,
            sample.crop,
            gpu_frame.texture(),
            gpu_frame.array_index(),
        )?;

        let pts = self.next_pts;
        self.next_pts += 1;

        let is_first_frame = pts == 0;
        let packets =
            self.encoder
                .encode_frame(gpu_frame, pts, force_keyframe || is_first_frame)?;
        self.route_packets(packets)?;

        let work_ms = work_start.elapsed().as_secs_f64() * 1000.0;
        self.metrics.record_tick(work_ms, is_repeat);
        Ok(())
    }

    fn route_packets(&mut self, packets: Vec<EncodedPacket>) -> Result<()> {
        for pkt in packets {
            while let Some(front) = self.pending_splits.front() {
                if pkt.pts >= front.trigger_pts {
                    let split = self.pending_splits.pop_front().unwrap();
                    self.finish_active_muxer()?;
                    let new_muxer = self.encoder.open_mkv_muxer(&split.output_path)?;
                    self.active_muxer = Some(new_muxer);
                    self.active_segment_label = split.source_label;
                    self.active_segment_start_pts = pkt.pts;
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

            if let Some(muxer) = self.active_muxer.as_mut() {
                muxer.write_packet(&pkt, self.active_segment_start_pts)?;
            }
        }
        Ok(())
    }

    fn finish_active_muxer(&mut self) -> Result<()> {
        if let Some(muxer) = self.active_muxer.take() {
            let seg = CompletedSegment {
                path: muxer.path().to_path_buf(),
                source_label: self.active_segment_label.clone(),
                packets_written: muxer.packets_written(),
                bytes_written: muxer.bytes_written(),
                start_pts: self.active_segment_start_pts,
                first_packet_is_keyframe: self.active_segment_first_keyframe.unwrap_or(false),
            };
            muxer.finish()?;
            self.completed_segments.push(seg);
        }
        Ok(())
    }

    /// Flushes remaining delayed packets from the encoder and finalizes the active MKV cleanly.
    pub fn finish(mut self) -> Result<PipelineSummary> {
        let flushed = self.encoder.flush()?;
        self.route_packets(flushed)?;
        self.finish_active_muxer()?;

        Ok(PipelineSummary {
            adapter_name: self.gpu.adapter_name.clone(),
            encoder_name: self.encoder.encoder_name().to_string(),
            width: self.video_cfg.width,
            height: self.video_cfg.height,
            fps: self.video_cfg.fps,
            segments: self.completed_segments,
            metrics: self.metrics.finish(),
        })
    }
}
