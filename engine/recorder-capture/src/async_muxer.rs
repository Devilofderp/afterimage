use anyhow::{anyhow, Result};
use parking_lot::Mutex;
use recorder_ffmpeg::{EncodedPacket, MkvMuxer, MuxerTemplate};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

/// Default bounded queue capacity between `afterimage-capture` and `afterimage-disk-writer`.
/// At 60-120 FPS + 5 audio tracks (~300-355 packets/sec), 4096 slots absorbs >10 seconds of
/// extreme storage stalls without blocking capture while bounding memory under permanent disk failure.
pub const DEFAULT_MUXER_QUEUE_CAPACITY: usize = 4096;

#[derive(Debug, Clone)]
pub struct CompletedSegment {
    pub path: PathBuf,
    pub source_label: String,
    pub packets_written: u64,
    pub audio_packets_written: u64,
    pub audio_track_count: u32,
    pub bytes_written: u64,
    pub start_pts: i64,
    pub end_pts: i64,
    pub duration_secs: f64,
    pub first_packet_is_keyframe: bool,
}

#[derive(Debug, Clone)]
pub struct SegmentFinishMeta {
    pub source_label: String,
    pub start_pts: i64,
    pub end_pts: i64,
    pub fps: u32,
    pub first_packet_is_keyframe: bool,
}

/// Abstract segment muxer sink owned exclusively by the background disk-writer thread.
pub trait SegmentSink: Send {
    fn path(&self) -> &Path;
    fn audio_track_count(&self) -> u32;
    fn packets_written(&self) -> u64;
    fn audio_packets_written(&self) -> u64;
    fn bytes_written(&self) -> u64;
    fn write_video_packet(&mut self, pkt: &EncodedPacket, pts_offset: i64) -> Result<()>;
    fn write_audio_packet(
        &mut self,
        audio_track_index: u32,
        pkt: &EncodedPacket,
        pts_offset_samples: i64,
    ) -> Result<()>;
    fn finish(self: Box<Self>) -> Result<()>;
}

/// Factory running on the background disk-writer thread to open new segment files off the capture thread.
pub trait SegmentSinkFactory: Send + 'static {
    fn open_segment(&mut self, path: &Path) -> Result<Box<dyn SegmentSink>>;
}

impl SegmentSink for MkvMuxer {
    fn path(&self) -> &Path {
        MkvMuxer::path(self)
    }

    fn audio_track_count(&self) -> u32 {
        MkvMuxer::audio_track_count(self)
    }

    fn packets_written(&self) -> u64 {
        MkvMuxer::packets_written(self)
    }

    fn audio_packets_written(&self) -> u64 {
        MkvMuxer::audio_packets_written(self)
    }

    fn bytes_written(&self) -> u64 {
        MkvMuxer::bytes_written(self)
    }

    fn write_video_packet(&mut self, pkt: &EncodedPacket, pts_offset: i64) -> Result<()> {
        MkvMuxer::write_packet(self, pkt, pts_offset)
    }

    fn write_audio_packet(
        &mut self,
        audio_track_index: u32,
        pkt: &EncodedPacket,
        pts_offset_samples: i64,
    ) -> Result<()> {
        MkvMuxer::write_audio_packet(self, audio_track_index, pkt, pts_offset_samples)
    }

    fn finish(self: Box<Self>) -> Result<()> {
        MkvMuxer::finish(*self)
    }
}

impl SegmentSinkFactory for MuxerTemplate {
    fn open_segment(&mut self, path: &Path) -> Result<Box<dyn SegmentSink>> {
        let muxer = self.open_mkv_muxer(path)?;
        Ok(Box::new(muxer))
    }
}

enum MuxerCmd {
    OpenSync {
        seg_id: u64,
        path: PathBuf,
        reply: Sender<Result<()>>,
    },
    OpenAsync {
        seg_id: u64,
        path: PathBuf,
    },
    WriteVideo {
        seg_id: u64,
        pkt: EncodedPacket,
        pts_offset: i64,
    },
    WriteAudio {
        seg_id: u64,
        audio_track_index: u32,
        pkt: EncodedPacket,
        pts_offset_samples: i64,
    },
    FinishSegment {
        seg_id: u64,
        meta: SegmentFinishMeta,
    },
    Shutdown,
}

/// Asynchronous background disk-writer thread that owns all `MkvMuxer` file I/O (open, write,
/// Matroska cluster flush, trailer write, close) so `afterimage-capture` never stalls on disk.
pub struct AsyncMuxerWriter {
    tx: Option<SyncSender<MuxerCmd>>,
    completed_segments: Arc<Mutex<Vec<CompletedSegment>>>,
    has_error: Arc<AtomicBool>,
    fatal_error: Arc<Mutex<Option<String>>>,
    next_seg_id: u64,
    thread: Option<JoinHandle<()>>,
}

impl AsyncMuxerWriter {
    pub fn start<F: SegmentSinkFactory>(mut factory: F, queue_capacity: usize) -> Result<Self> {
        let (tx, rx): (SyncSender<MuxerCmd>, Receiver<MuxerCmd>) =
            mpsc::sync_channel(queue_capacity.max(16));
        let completed_segments = Arc::new(Mutex::new(Vec::new()));
        let completed_bg = Arc::clone(&completed_segments);
        let has_error = Arc::new(AtomicBool::new(false));
        let has_error_bg = Arc::clone(&has_error);
        let fatal_error = Arc::new(Mutex::new(None));
        let fatal_error_bg = Arc::clone(&fatal_error);

        let thread = thread::Builder::new()
            .name("afterimage-disk-writer".to_string())
            .spawn(move || {
                let mut open_sinks: HashMap<u64, Box<dyn SegmentSink>> = HashMap::new();
                let record_err = |msg: String| {
                    let mut guard = fatal_error_bg.lock();
                    if guard.is_none() {
                        *guard = Some(msg);
                    }
                    has_error_bg.store(true, Ordering::Release);
                };

                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        MuxerCmd::OpenSync {
                            seg_id,
                            path,
                            reply,
                        } => match factory.open_segment(&path) {
                            Ok(sink) => {
                                open_sinks.insert(seg_id, sink);
                                let _ = reply.send(Ok(()));
                            }
                            Err(e) => {
                                let _ = reply.send(Err(e));
                            }
                        },
                        MuxerCmd::OpenAsync { seg_id, path } => match factory.open_segment(&path) {
                            Ok(sink) => {
                                open_sinks.insert(seg_id, sink);
                            }
                            Err(e) => {
                                record_err(format!(
                                    "Failed to open segment '{}': {}",
                                    path.display(),
                                    e
                                ));
                            }
                        },
                        MuxerCmd::WriteVideo {
                            seg_id,
                            pkt,
                            pts_offset,
                        } => {
                            if let Some(sink) = open_sinks.get_mut(&seg_id) {
                                if let Err(e) = sink.write_video_packet(&pkt, pts_offset) {
                                    record_err(format!(
                                        "Disk write error (video) on '{}': {}",
                                        sink.path().display(),
                                        e
                                    ));
                                }
                            }
                        }
                        MuxerCmd::WriteAudio {
                            seg_id,
                            audio_track_index,
                            pkt,
                            pts_offset_samples,
                        } => {
                            if let Some(sink) = open_sinks.get_mut(&seg_id) {
                                if let Err(e) = sink.write_audio_packet(
                                    audio_track_index,
                                    &pkt,
                                    pts_offset_samples,
                                ) {
                                    record_err(format!(
                                        "Disk write error (audio) on '{}': {}",
                                        sink.path().display(),
                                        e
                                    ));
                                }
                            }
                        }
                        MuxerCmd::FinishSegment { seg_id, meta } => {
                            if let Some(sink) = open_sinks.remove(&seg_id) {
                                let path = sink.path().to_path_buf();
                                let packets_written = sink.packets_written();
                                let audio_packets_written = sink.audio_packets_written();
                                let audio_track_count = sink.audio_track_count();
                                let bytes_written = sink.bytes_written();
                                let fps = meta.fps.max(1) as f64;
                                let span_ticks = (meta.end_pts - meta.start_pts).max(0);
                                let duration_secs = if span_ticks > 0 {
                                    span_ticks as f64 / fps
                                } else {
                                    packets_written as f64 / fps
                                };
                                match sink.finish() {
                                    Ok(()) => {
                                        completed_bg.lock().push(CompletedSegment {
                                            path,
                                            source_label: meta.source_label,
                                            packets_written,
                                            audio_packets_written,
                                            audio_track_count,
                                            bytes_written,
                                            start_pts: meta.start_pts,
                                            end_pts: meta.end_pts,
                                            duration_secs,
                                            first_packet_is_keyframe: meta.first_packet_is_keyframe,
                                        });
                                    }
                                    Err(e) => {
                                        record_err(format!(
                                            "Failed to finalize segment '{}': {}",
                                            path.display(),
                                            e
                                        ));
                                    }
                                }
                            }
                        }
                        MuxerCmd::Shutdown => break,
                    }
                }

                // Best-effort finalize any unclosed sinks if dropped without explicit FinishSegment.
                for (_, sink) in open_sinks.drain() {
                    let _ = sink.finish();
                }
            })?;

        Ok(Self {
            tx: Some(tx),
            completed_segments,
            has_error,
            fatal_error,
            next_seg_id: 1,
            thread: Some(thread),
        })
    }

    #[inline]
    pub fn check_error(&self) -> Result<()> {
        if !self.has_error.load(Ordering::Acquire) {
            return Ok(());
        }
        let msg = self
            .fatal_error
            .lock()
            .clone()
            .unwrap_or_else(|| "Unknown async disk-writer error".to_string());
        Err(anyhow!("{}", msg))
    }

    fn alloc_seg_id(&mut self) -> u64 {
        let id = self.next_seg_id;
        self.next_seg_id = self.next_seg_id.wrapping_add(1).max(1);
        id
    }

    fn send_cmd(&self, cmd: MuxerCmd) -> Result<()> {
        self.check_error()?;
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| anyhow!("Async muxer writer has already shut down"))?;
        tx.send(cmd).map_err(|_| {
            self.fatal_error
                .lock()
                .clone()
                .map(|m| anyhow!("{}", m))
                .unwrap_or_else(|| anyhow!("Async disk-writer thread exited unexpectedly"))
        })
    }

    /// Opens the initial segment synchronously (before `origin_qpc` is anchored) so startup
    /// path or permission errors fail fast.
    pub fn open_segment_sync(&mut self, path: PathBuf) -> Result<u64> {
        let seg_id = self.alloc_seg_id();
        let (reply_tx, reply_rx) = mpsc::channel();
        self.send_cmd(MuxerCmd::OpenSync {
            seg_id,
            path,
            reply: reply_tx,
        })?;
        reply_rx
            .recv()
            .map_err(|_| anyhow!("Async disk-writer exited while opening initial segment"))??;
        Ok(seg_id)
    }

    /// Queues a segment open asynchronously on the disk-writer thread (zero disk blocking on capture).
    pub fn open_segment_async(&mut self, path: PathBuf) -> Result<u64> {
        let seg_id = self.alloc_seg_id();
        self.send_cmd(MuxerCmd::OpenAsync { seg_id, path })?;
        Ok(seg_id)
    }

    pub fn write_video_packet(
        &self,
        seg_id: u64,
        pkt: EncodedPacket,
        pts_offset: i64,
    ) -> Result<()> {
        self.send_cmd(MuxerCmd::WriteVideo {
            seg_id,
            pkt,
            pts_offset,
        })
    }

    pub fn write_audio_packet(
        &self,
        seg_id: u64,
        audio_track_index: u32,
        pkt: EncodedPacket,
        pts_offset_samples: i64,
    ) -> Result<()> {
        self.send_cmd(MuxerCmd::WriteAudio {
            seg_id,
            audio_track_index,
            pkt,
            pts_offset_samples,
        })
    }

    pub fn finish_segment_async(&self, seg_id: u64, meta: SegmentFinishMeta) -> Result<()> {
        self.send_cmd(MuxerCmd::FinishSegment { seg_id, meta })
    }

    pub fn take_completed_segments(&self) -> Vec<CompletedSegment> {
        std::mem::take(&mut *self.completed_segments.lock())
    }

    /// Drains all queued packets, finalizes all pending segments, joins the disk-writer thread,
    /// and returns all remaining completed segments.
    pub fn shutdown_and_join(mut self) -> Result<Vec<CompletedSegment>> {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(MuxerCmd::Shutdown);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        self.check_error()?;
        Ok(std::mem::take(&mut *self.completed_segments.lock()))
    }
}

impl Drop for AsyncMuxerWriter {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(MuxerCmd::Shutdown);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::QpcFrameClock;
    use recorder_core::{qpc_frequency, qpc_now};
    use recorder_ffmpeg::FfmpegAudioEncoder;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
    use std::time::{Duration, Instant};

    struct SlowDiskMockSink {
        path: PathBuf,
        video_packets: u64,
        audio_packets: u64,
        bytes: u64,
        stall_every_video_frames: u64,
        stall_duration: Duration,
        last_stall_bucket: u64,
        stalls_injected: Arc<AtomicU64>,
        fail_after_video: Option<u64>,
    }

    impl SegmentSink for SlowDiskMockSink {
        fn path(&self) -> &Path {
            &self.path
        }

        fn audio_track_count(&self) -> u32 {
            5
        }

        fn packets_written(&self) -> u64 {
            self.video_packets
        }

        fn audio_packets_written(&self) -> u64 {
            self.audio_packets
        }

        fn bytes_written(&self) -> u64 {
            self.bytes
        }

        fn write_video_packet(&mut self, pkt: &EncodedPacket, _pts_offset: i64) -> Result<()> {
            self.video_packets += 1;
            self.bytes += pkt.size_bytes as u64;
            if let Some(limit) = self.fail_after_video {
                if self.video_packets > limit {
                    return Err(anyhow!("Simulated disk full error"));
                }
            }
            Ok(())
        }

        fn write_audio_packet(
            &mut self,
            audio_track_index: u32,
            pkt: &EncodedPacket,
            _pts_offset_samples: i64,
        ) -> Result<()> {
            self.audio_packets += 1;
            self.bytes += pkt.size_bytes as u64;
            // Simulate a 100 ms Matroska 2-second cluster flush on audio track 0 crossing every 2.0s!
            if audio_track_index == 0
                && self.video_packets > 0
                && self.stall_every_video_frames > 0
                && (self.video_packets % self.stall_every_video_frames) == 4
            {
                let bucket = self.video_packets / self.stall_every_video_frames;
                if bucket > self.last_stall_bucket {
                    self.last_stall_bucket = bucket;
                    self.stalls_injected.fetch_add(1, AtomicOrdering::Relaxed);
                    std::thread::sleep(self.stall_duration);
                }
            }
            Ok(())
        }

        fn finish(self: Box<Self>) -> Result<()> {
            // Simulate trailer flush + file close latency on HDD.
            std::thread::sleep(Duration::from_millis(35));
            Ok(())
        }
    }

    struct SlowDiskMockFactory {
        stall_every_video_frames: u64,
        stall_duration: Duration,
        stalls_injected: Arc<AtomicU64>,
        fail_after_video: Option<u64>,
    }

    impl SegmentSinkFactory for SlowDiskMockFactory {
        fn open_segment(&mut self, path: &Path) -> Result<Box<dyn SegmentSink>> {
            std::thread::sleep(Duration::from_millis(20));
            Ok(Box::new(SlowDiskMockSink {
                path: path.to_path_buf(),
                video_packets: 0,
                audio_packets: 0,
                bytes: 0,
                stall_every_video_frames: self.stall_every_video_frames,
                stall_duration: self.stall_duration,
                last_stall_bucket: 0,
                stalls_injected: Arc::clone(&self.stalls_injected),
                fail_after_video: self.fail_after_video,
            }))
        }
    }

    fn make_sample_packet() -> EncodedPacket {
        let mut aenc = FfmpegAudioEncoder::open_aac(48_000, 2, 192).unwrap();
        let silence = vec![0.0f32; aenc.frame_size() as usize * 2];
        for i in 0..8 {
            let mut pkts = aenc
                .encode_interleaved_f32(&silence, i * aenc.frame_size() as i64)
                .unwrap();
            if let Some(pkt) = pkts.pop() {
                return pkt;
            }
        }
        panic!("expected AAC encoder to produce a test packet");
    }

    #[test]
    fn async_muxer_decouples_100ms_periodic_disk_stalls_from_60fps_capture_clock() {
        let sample_pkt = make_sample_packet();
        let stalls_injected = Arc::new(AtomicU64::new(0));
        let factory = SlowDiskMockFactory {
            stall_every_video_frames: 120, // every 2.000s at 60 FPS
            stall_duration: Duration::from_millis(100),
            stalls_injected: Arc::clone(&stalls_injected),
            fail_after_video: None,
        };

        let mut writer = AsyncMuxerWriter::start(factory, DEFAULT_MUXER_QUEUE_CAPACITY).unwrap();
        let seg1_path = PathBuf::from("test_seg1.mkv");
        let seg1_id = writer.open_segment_sync(seg1_path.clone()).unwrap();

        // Raise Windows timer resolution to 1 ms and test thread priority (matching production
        // `afterimage-capture`) BEFORE anchoring `origin_qpc` so parallel test load doesn't skew OS sleep.
        unsafe {
            windows::Win32::Media::timeBeginPeriod(1);
            let _ = windows::Win32::System::Threading::SetThreadPriority(
                windows::Win32::System::Threading::GetCurrentThread(),
                windows::Win32::System::Threading::THREAD_PRIORITY_HIGHEST,
            );
        }
        struct PeriodReset;
        impl Drop for PeriodReset {
            fn drop(&mut self) {
                unsafe {
                    let _ = windows::Win32::System::Threading::SetThreadPriority(
                        windows::Win32::System::Threading::GetCurrentThread(),
                        windows::Win32::System::Threading::THREAD_PRIORITY_NORMAL,
                    );
                    windows::Win32::Media::timeEndPeriod(1);
                }
            }
        }
        let _period_reset = PeriodReset;

        let fps = 60u32;
        let qpc_freq = qpc_frequency();
        let origin_qpc = qpc_now();
        let mut clock = QpcFrameClock::new(fps, qpc_freq, origin_qpc);

        let total_frames = 310u64; // ~5.17s -> crosses 2.0s boundary on seg1 (124) AND seg2 (124)
        let mut max_enqueue_ms = 0.0f64;
        let mut total_skipped = 0u64;
        let mut audio_packets_sent = 0u64;
        let mut video_packets_sent_seg1 = 0u64;
        let mut video_packets_sent_seg2 = 0u64;

        let mut active_seg = seg1_id;
        let mut active_start_pts = 0i64;
        let seg2_path = PathBuf::from("test_seg2.mkv");

        for frame_idx in 0..total_frames {
            let now = qpc_now();
            let decision = clock.plan_next_tick(now);
            if decision.wait_until_qpc > now {
                let wait_secs = (decision.wait_until_qpc - now) as f64 / qpc_freq as f64;
                if wait_secs > 0.002 {
                    std::thread::sleep(Duration::from_secs_f64(wait_secs - 0.001));
                }
                while qpc_now() < decision.wait_until_qpc {
                    std::hint::spin_loop();
                }
            }
            let woke = qpc_now();
            let (pts, extra_skipped) = clock.reconcile_after_wait(decision.pts, woke);
            total_skipped += decision.skipped_slots + extra_skipped;

            let work_start = Instant::now();

            // Simulate a mid-session hot-swap at frame 180 (async open + async finish, zero disk wait!)
            if frame_idx == 180 {
                writer
                    .finish_segment_async(
                        active_seg,
                        SegmentFinishMeta {
                            source_label: "Overwatch".to_string(),
                            start_pts: active_start_pts,
                            end_pts: pts,
                            fps,
                            first_packet_is_keyframe: true,
                        },
                    )
                    .unwrap();
                active_seg = writer.open_segment_async(seg2_path.clone()).unwrap();
                active_start_pts = pts;
            }

            let mut vpkt = sample_pkt.clone();
            vpkt.pts = pts;
            vpkt.dts = pts;
            vpkt.is_keyframe = frame_idx % 120 == 0 || frame_idx == 180;
            writer
                .write_video_packet(active_seg, vpkt, active_start_pts)
                .unwrap();
            if active_seg == seg1_id {
                video_packets_sent_seg1 += 1;
            } else {
                video_packets_sent_seg2 += 1;
            }

            // Push 5 audio track packets each tick.
            for track in 0..5u32 {
                let mut apkt = sample_pkt.clone();
                apkt.pts = pts * 800;
                apkt.dts = pts * 800;
                writer
                    .write_audio_packet(active_seg, track, apkt, active_start_pts * 800)
                    .unwrap();
                audio_packets_sent += 1;
            }

            let enqueue_ms = work_start.elapsed().as_secs_f64() * 1000.0;
            if enqueue_ms > max_enqueue_ms {
                max_enqueue_ms = enqueue_ms;
            }
        }

        let final_end_pts = clock.last_slot() + 1;
        writer
            .finish_segment_async(
                active_seg,
                SegmentFinishMeta {
                    source_label: "Desktop".to_string(),
                    start_pts: active_start_pts,
                    end_pts: final_end_pts,
                    fps,
                    first_packet_is_keyframe: true,
                },
            )
            .unwrap();

        let completed = writer.shutdown_and_join().unwrap();

        assert!(
            stalls_injected.load(AtomicOrdering::Relaxed) >= 2,
            "Expected >= 2 simulated 100 ms disk stalls, got {}",
            stalls_injected.load(AtomicOrdering::Relaxed)
        );
        assert!(
            max_enqueue_ms < 10.0,
            "Capture thread enqueue stalled during 100 ms disk writes: max={:.2} ms",
            max_enqueue_ms
        );
        assert_eq!(
            total_skipped, 0,
            "Expected zero dropped/stalled capture slots despite 100 ms periodic disk stalls"
        );
        assert_eq!(completed.len(), 2, "Expected both segments finalized cleanly");
        assert_eq!(completed[0].path, seg1_path);
        assert_eq!(completed[0].source_label, "Overwatch");
        assert_eq!(completed[0].packets_written, video_packets_sent_seg1);
        assert!(completed[0].first_packet_is_keyframe);

        assert_eq!(completed[1].path, seg2_path);
        assert_eq!(completed[1].source_label, "Desktop");
        assert_eq!(completed[1].packets_written, video_packets_sent_seg2);
        assert_eq!(
            completed[0].audio_packets_written + completed[1].audio_packets_written,
            audio_packets_sent
        );
        assert_eq!(completed[0].audio_track_count, 5);
        assert!(completed[0].bytes_written > 0 && completed[1].bytes_written > 0);
    }

    #[test]
    fn async_muxer_propagates_background_disk_write_errors() {
        let sample_pkt = make_sample_packet();
        let factory = SlowDiskMockFactory {
            stall_every_video_frames: 0,
            stall_duration: Duration::ZERO,
            stalls_injected: Arc::new(AtomicU64::new(0)),
            fail_after_video: Some(3),
        };
        let mut writer = AsyncMuxerWriter::start(factory, 64).unwrap();
        let seg_id = writer
            .open_segment_sync(PathBuf::from("failing.mkv"))
            .unwrap();

        for i in 0..5 {
            let mut pkt = sample_pkt.clone();
            pkt.pts = i;
            pkt.dts = i;
            let _ = writer.write_video_packet(seg_id, pkt, 0);
        }

        let res = writer.shutdown_and_join();
        assert!(
            res.is_err(),
            "Expected background disk write error to propagate on shutdown_and_join"
        );
        let err_msg = res.unwrap_err().to_string();
        assert!(
            err_msg.contains("Simulated disk full error"),
            "Unexpected error message: {}",
            err_msg
        );
    }
}
