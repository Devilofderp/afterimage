use crate::replay::{prepare_clip_write, ClipSnapshot, SharedReplayBuffer};
use anyhow::{anyhow, Result};
use parking_lot::Mutex;
use recorder_audio::AudioTrackLevels;
use recorder_capture::{
    ensure_winrt_initialized, CapturePipeline, CaptureSourceSpec, CompletedSegment, PacketObserver,
    PipelineSummary, SwitchResult,
};
use recorder_core::{AudioConfig, KeyboardOverlayConfig, VideoQualityConfig};
use recorder_ffmpeg::MkvMuxer;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
};

#[derive(Debug, Clone)]
pub struct LiveCaptureSnapshot {
    pub active_source_label: String,
    pub encoder_name: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub audio_tracks: u32,
    pub audio_levels: AudioTrackLevels,
    pub fatal_error: Option<String>,
}

pub struct PreparedClipWrite {
    pub muxer: MkvMuxer,
    pub snap: ClipSnapshot,
    pub snapshot_ms: f64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub encoder_name: String,
    pub active_label: String,
}

enum WorkerCmd {
    SwitchSource {
        spec: CaptureSourceSpec,
        output_path: Option<PathBuf>,
        wait_timeout: Duration,
        kb_cfg: KeyboardOverlayConfig,
        is_game: bool,
        reply: Sender<Result<SwitchResult>>,
    },
    PrepareClip {
        replay: SharedReplayBuffer,
        duration_secs: u32,
        output_path: PathBuf,
        reply: Sender<Result<PreparedClipWrite>>,
    },
    UpdateKeyboardOverlay(KeyboardOverlayConfig),
    Stop(Sender<Result<PipelineSummary>>),
}

/// Runs `CapturePipeline` on a dedicated high-priority OS thread so IPC requests, SQLite writes,
/// Win32 window enumeration, tray updates, and disk health checks NEVER stall 60/120 FPS capture.
pub struct CaptureWorker {
    cmd_tx: Sender<WorkerCmd>,
    state: Arc<Mutex<LiveCaptureSnapshot>>,
    completed_segments: Arc<Mutex<Vec<CompletedSegment>>>,
    thread: Option<JoinHandle<()>>,
}

impl CaptureWorker {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        video_cfg: VideoQualityConfig,
        audio_cfg: AudioConfig,
        initial_source: CaptureSourceSpec,
        initial_output_path: Option<PathBuf>,
        hide_capture_border: bool,
        first_frame_timeout: Duration,
        observer: Option<Box<dyn PacketObserver>>,
        kb_cfg: KeyboardOverlayConfig,
        is_game: bool,
    ) -> Result<Self> {
        let (cmd_tx, cmd_rx): (Sender<WorkerCmd>, Receiver<WorkerCmd>) = mpsc::channel();
        let (ready_tx, ready_rx): (Sender<Result<LiveCaptureSnapshot>>, _) = mpsc::channel();
        let completed_segments = Arc::new(Mutex::new(Vec::new()));
        let completed_bg = Arc::clone(&completed_segments);

        let initial_snap = LiveCaptureSnapshot {
            active_source_label: initial_source.label().to_string(),
            encoder_name: String::new(),
            width: video_cfg.width,
            height: video_cfg.height,
            fps: video_cfg.fps,
            audio_tracks: 0,
            audio_levels: AudioTrackLevels::default(),
            fatal_error: None,
        };
        let state = Arc::new(Mutex::new(initial_snap));
        let state_bg = Arc::clone(&state);

        let thread = thread::Builder::new()
            .name("afterimage-capture".to_string())
            .spawn(move || {
                ensure_winrt_initialized();
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
                }

                let mut pipe = match CapturePipeline::start_with_audio(
                    video_cfg,
                    audio_cfg,
                    &initial_source,
                    initial_output_path.as_deref(),
                    hide_capture_border,
                    first_frame_timeout,
                ) {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };

                if let Some(obs) = observer {
                    pipe.set_packet_observer(Some(obs));
                }
                pipe.set_keyboard_overlay_config(kb_cfg);
                pipe.set_active_source_is_game(is_game);

                let snap = LiveCaptureSnapshot {
                    active_source_label: pipe.active_source_label().to_string(),
                    encoder_name: pipe.encoder_name().to_string(),
                    width: pipe.video_config().width,
                    height: pipe.video_config().height,
                    fps: pipe.video_config().fps,
                    audio_tracks: pipe.audio_track_count(),
                    audio_levels: pipe.audio_levels(),
                    fatal_error: None,
                };
                *state_bg.lock() = snap.clone();
                let _ = ready_tx.send(Ok(snap));

                let mut last_snap_update = Instant::now();
                let mut stop_reply: Option<Sender<Result<PipelineSummary>>> = None;

                'capture_loop: loop {
                    while let Ok(cmd) = cmd_rx.try_recv() {
                        match cmd {
                            WorkerCmd::SwitchSource {
                                spec,
                                output_path,
                                wait_timeout,
                                kb_cfg,
                                is_game,
                                reply,
                            } => {
                                let res = pipe.switch_source_optional_file(
                                    &spec,
                                    output_path.as_deref(),
                                    wait_timeout,
                                );
                                if res.is_ok() {
                                    pipe.set_keyboard_overlay_config(kb_cfg);
                                    pipe.set_active_source_is_game(is_game);
                                    let done = pipe.take_completed_segments();
                                    if !done.is_empty() {
                                        completed_bg.lock().extend(done);
                                    }
                                    let mut st = state_bg.lock();
                                    st.active_source_label = pipe.active_source_label().to_string();
                                    st.audio_tracks = pipe.audio_track_count();
                                }
                                let _ = reply.send(res);
                            }
                            WorkerCmd::PrepareClip {
                                replay,
                                duration_secs,
                                output_path,
                                reply,
                            } => {
                                let res =
                                    prepare_clip_write(&pipe, &replay, duration_secs, &output_path)
                                        .map(|(muxer, snap, snapshot_ms)| PreparedClipWrite {
                                            muxer,
                                            snap,
                                            snapshot_ms,
                                            width: pipe.video_config().width,
                                            height: pipe.video_config().height,
                                            fps: pipe.video_config().fps,
                                            encoder_name: pipe.encoder_name().to_string(),
                                            active_label: pipe.active_source_label().to_string(),
                                        });
                                let _ = reply.send(res);
                            }
                            WorkerCmd::UpdateKeyboardOverlay(cfg) => {
                                pipe.set_keyboard_overlay_config(cfg);
                            }
                            WorkerCmd::Stop(reply) => {
                                stop_reply = Some(reply);
                                break 'capture_loop;
                            }
                        }
                    }

                    if let Err(e) = pipe.step_frame(false) {
                        state_bg.lock().fatal_error = Some(e.to_string());
                        break 'capture_loop;
                    }

                    let done = pipe.take_completed_segments();
                    if !done.is_empty() {
                        completed_bg.lock().extend(done);
                    }

                    if last_snap_update.elapsed() >= Duration::from_millis(80) {
                        last_snap_update = Instant::now();
                        let mut st = state_bg.lock();
                        st.active_source_label = pipe.active_source_label().to_string();
                        st.audio_tracks = pipe.audio_track_count();
                        st.audio_levels = pipe.audio_levels();
                    }
                }

                let finish_res = pipe.finish();
                match (stop_reply, finish_res) {
                    (Some(reply), res) => {
                        let _ = reply.send(res);
                    }
                    (None, Ok(summary)) => {
                        completed_bg.lock().extend(summary.segments);
                    }
                    (None, Err(e)) => {
                        tracing::warn!("CaptureWorker finish error after loop exit: {}", e);
                    }
                }
            })?;

        match ready_rx.recv() {
            Ok(Ok(snap)) => {
                *state.lock() = snap;
                Ok(Self {
                    cmd_tx,
                    state,
                    completed_segments,
                    thread: Some(thread),
                })
            }
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err(anyhow!("Capture worker thread exited unexpectedly during startup"))
            }
        }
    }

    pub fn snapshot(&self) -> LiveCaptureSnapshot {
        self.state.lock().clone()
    }

    pub fn take_completed_segments(&self) -> Vec<CompletedSegment> {
        std::mem::take(&mut *self.completed_segments.lock())
    }

    pub fn fatal_error(&self) -> Option<String> {
        self.state.lock().fatal_error.clone()
    }

    pub fn set_keyboard_overlay_config(&self, cfg: KeyboardOverlayConfig) {
        let _ = self.cmd_tx.send(WorkerCmd::UpdateKeyboardOverlay(cfg));
    }

    pub fn switch_source_optional_file(
        &self,
        spec: CaptureSourceSpec,
        output_path: Option<PathBuf>,
        wait_timeout: Duration,
        kb_cfg: KeyboardOverlayConfig,
        is_game: bool,
    ) -> Result<SwitchResult> {
        let (tx, rx) = mpsc::channel();
        self.cmd_tx
            .send(WorkerCmd::SwitchSource {
                spec,
                output_path,
                wait_timeout,
                kb_cfg,
                is_game,
                reply: tx,
            })
            .map_err(|_| anyhow!("Capture worker thread is not running"))?;
        rx.recv_timeout(wait_timeout + Duration::from_secs(3))
            .map_err(|_| anyhow!("Timed out waiting for capture worker source switch"))?
    }

    pub fn prepare_clip_write(
        &self,
        replay: &SharedReplayBuffer,
        duration_secs: u32,
        output_path: &Path,
    ) -> Result<PreparedClipWrite> {
        let (tx, rx) = mpsc::channel();
        self.cmd_tx
            .send(WorkerCmd::PrepareClip {
                replay: replay.clone(),
                duration_secs,
                output_path: output_path.to_path_buf(),
                reply: tx,
            })
            .map_err(|_| anyhow!("Capture worker thread is not running"))?;
        rx.recv_timeout(Duration::from_secs(5))
            .map_err(|_| anyhow!("Timed out waiting for clip snapshot on capture worker"))?
    }

    pub fn stop(mut self) -> Result<PipelineSummary> {
        let (tx, rx) = mpsc::channel();
        let sent = self.cmd_tx.send(WorkerCmd::Stop(tx)).is_ok();
        let res = if sent {
            rx.recv_timeout(Duration::from_secs(5))
                .map_err(|_| anyhow!("Timed out stopping capture worker"))?
        } else {
            Err(anyhow!("Capture worker had already exited"))
        };
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        res
    }
}

impl Drop for CaptureWorker {
    fn drop(&mut self) {
        let (tx, _rx) = mpsc::channel();
        let _ = self.cmd_tx.send(WorkerCmd::Stop(tx));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
