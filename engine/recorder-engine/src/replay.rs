use anyhow::{anyhow, Result};
use parking_lot::Mutex;
use recorder_audio::AUDIO_SAMPLE_RATE;
use recorder_capture::{CapturePipeline, PacketObserver};
use recorder_ffmpeg::{EncodedPacket, MkvMuxer};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

/// Overhead estimate per VecDeque entry in addition to raw packet payload bytes.
const PACKET_STRUCT_OVERHEAD_BYTES: usize = 96;

#[derive(Clone)]
struct BufferedVideoPacket {
    pkt: EncodedPacket,
    source_label: String,
    approx_bytes: usize,
}

#[derive(Clone)]
struct BufferedAudioPacket {
    track_idx: u32,
    pkt: EncodedPacket,
    approx_bytes: usize,
}

#[derive(Debug, Clone)]
pub struct ReplayBufferStats {
    pub buffered_secs: f64,
    pub used_bytes: usize,
    pub max_bytes: usize,
    pub video_packets: usize,
    pub audio_packets: usize,
    pub keyframe_count: usize,
    pub evictions: u64,
}

pub struct ClipSnapshot {
    pub source_label: String,
    pub video_start_pts: i64,
    pub audio_start_pts: i64,
    pub duration_secs: f64,
    pub video_packets: Vec<EncodedPacket>,
    pub audio_packets: Vec<(u32, EncodedPacket)>,
}

#[derive(Debug, Clone)]
pub struct SavedClipInfo {
    pub path: PathBuf,
    pub source_label: String,
    pub duration_secs: f64,
    pub video_packets: usize,
    pub audio_packets: usize,
    pub audio_tracks: u32,
    pub file_size_bytes: u64,
    pub snapshot_ms: f64,
    pub write_ms: f64,
}

/// In-memory GOP ring buffer holding up to `max_duration_secs` (default 300 s = 5 min)
/// under a strict hard RAM byte cap (`max_bytes`). Persists continuously across Game <-> Desktop switches.
pub struct ReplayBuffer {
    video: VecDeque<BufferedVideoPacket>,
    audio: VecDeque<BufferedAudioPacket>,
    fps: u32,
    max_duration_secs: u32,
    max_bytes: usize,
    used_bytes: usize,
    evictions: u64,
}

impl ReplayBuffer {
    pub fn new(fps: u32, max_duration_secs: u32, max_bytes: usize) -> Self {
        Self {
            video: VecDeque::with_capacity(fps.max(1) as usize * 30),
            audio: VecDeque::with_capacity(4096),
            fps: fps.max(1),
            max_duration_secs: max_duration_secs.max(15),
            max_bytes: max_bytes.max(1024 * 1024),
            used_bytes: 0,
            evictions: 0,
        }
    }

    pub fn clear(&mut self) {
        self.video.clear();
        self.audio.clear();
        self.used_bytes = 0;
    }

    pub fn set_limits(&mut self, fps: u32, max_duration_secs: u32, max_bytes: usize) {
        self.fps = fps.max(1);
        self.max_duration_secs = max_duration_secs.max(15);
        self.max_bytes = max_bytes.max(1024 * 1024);
        self.enforce_limits();
    }

    pub fn push_video(&mut self, pkt: &EncodedPacket, source_label: &str) {
        // When a brand-new CapturePipeline starts its timeline at PTS 0 (not a hot-swap),
        // clear stale packets from the previous session so timestamps stay monotonic and
        // buffered_secs / snapshot_clip never mix two unrelated sessions.
        if let Some(prev) = self.video.back() {
            if pkt.pts < prev.pkt.pts {
                self.clear();
            }
        }
        let approx = pkt.size_bytes + PACKET_STRUCT_OVERHEAD_BYTES + source_label.len();
        self.video.push_back(BufferedVideoPacket {
            pkt: pkt.clone(),
            source_label: source_label.to_string(),
            approx_bytes: approx,
        });
        self.used_bytes = self.used_bytes.saturating_add(approx);
        self.enforce_limits();
    }

    pub fn push_audio(&mut self, track_idx: u32, pkt: &EncodedPacket) {
        // Guard against audio from a freshly restarted pipeline arriving before its first video packet.
        if let Some(prev) = self.audio.back() {
            if pkt.pts + (AUDIO_SAMPLE_RATE as i64) < prev.pkt.pts {
                self.clear();
            }
        }
        let approx = pkt.size_bytes + PACKET_STRUCT_OVERHEAD_BYTES;
        self.audio.push_back(BufferedAudioPacket {
            track_idx,
            pkt: pkt.clone(),
            approx_bytes: approx,
        });
        self.used_bytes = self.used_bytes.saturating_add(approx);
        self.enforce_limits();
    }

    fn video_pts_to_audio_samples(&self, video_pts: i64) -> i64 {
        ((video_pts as i128 * AUDIO_SAMPLE_RATE as i128) / (self.fps as i128)) as i64
    }

    fn enforce_limits(&mut self) {
        let max_video_span_pts = (self.max_duration_secs as i64 + 4) * (self.fps as i64);

        loop {
            let over_bytes = self.used_bytes > self.max_bytes;
            let over_time = match (self.video.front(), self.video.back()) {
                (Some(f), Some(b)) => (b.pkt.pts - f.pkt.pts) > max_video_span_pts,
                _ => false,
            };
            if !over_bytes && !over_time {
                break;
            }

            if !self.evict_oldest_gop() {
                // Edge case: only 1 GOP left and still above byte cap -> drop oldest audio/video packet to obey hard cap.
                if let Some(a) = self.audio.pop_front() {
                    self.used_bytes = self.used_bytes.saturating_sub(a.approx_bytes);
                    self.evictions += 1;
                } else if let Some(v) = self.video.pop_front() {
                    self.used_bytes = self.used_bytes.saturating_sub(v.approx_bytes);
                    self.evictions += 1;
                } else {
                    break;
                }
            }
        }
    }

    /// Drops the oldest complete GOP (all packets before the second keyframe) and all audio older than that keyframe.
    fn evict_oldest_gop(&mut self) -> bool {
        // Find the next keyframe after index 0.
        let next_kf_idx = self
            .video
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, v)| v.pkt.is_keyframe)
            .map(|(idx, _)| idx);

        let Some(cut_idx) = next_kf_idx else {
            return false;
        };

        for _ in 0..cut_idx {
            if let Some(v) = self.video.pop_front() {
                self.used_bytes = self.used_bytes.saturating_sub(v.approx_bytes);
                self.evictions += 1;
            }
        }

        if let Some(new_front) = self.video.front() {
            let cutoff_audio_pts = self.video_pts_to_audio_samples(new_front.pkt.pts);
            while let Some(a) = self.audio.front() {
                if a.pkt.pts < cutoff_audio_pts {
                    let popped = self.audio.pop_front().unwrap();
                    self.used_bytes = self.used_bytes.saturating_sub(popped.approx_bytes);
                } else {
                    break;
                }
            }
        }
        true
    }

    pub fn stats(&self) -> ReplayBufferStats {
        let buffered_secs = match (self.video.front(), self.video.back()) {
            (Some(f), Some(b)) if b.pkt.pts >= f.pkt.pts => {
                (b.pkt.pts - f.pkt.pts + 1) as f64 / self.fps as f64
            }
            _ => 0.0,
        };
        let keyframe_count = self.video.iter().filter(|v| v.pkt.is_keyframe).count();
        ReplayBufferStats {
            buffered_secs,
            used_bytes: self.used_bytes,
            max_bytes: self.max_bytes,
            video_packets: self.video.len(),
            audio_packets: self.audio.len(),
            keyframe_count,
            evictions: self.evictions,
        }
    }

    /// Snapshots the last `duration_secs` starting cleanly on an IDR keyframe with ref-counted packets (sub-millisecond).
    pub fn snapshot_clip(&self, duration_secs: u32) -> Result<ClipSnapshot> {
        let latest = self
            .video
            .back()
            .ok_or_else(|| anyhow!("Replay buffer is empty (no video recorded yet)"))?;
        let latest_pts = latest.pkt.pts;
        let desired_start_pts = latest_pts - (duration_secs as i64 * self.fps as i64);

        // Pick the latest keyframe at or before `desired_start_pts`, or else the earliest keyframe in the buffer.
        let mut start_idx: Option<usize> = None;
        for (idx, v) in self.video.iter().enumerate() {
            if v.pkt.is_keyframe {
                if v.pkt.pts <= desired_start_pts {
                    start_idx = Some(idx);
                } else if start_idx.is_none() {
                    start_idx = Some(idx);
                    break;
                } else {
                    break;
                }
            }
        }
        let start_idx = start_idx
            .ok_or_else(|| anyhow!("Replay buffer does not contain a keyframe yet"))?;

        let start_video_pts = self.video[start_idx].pkt.pts;
        let start_audio_pts = self.video_pts_to_audio_samples(start_video_pts);
        let end_audio_pts = self.video_pts_to_audio_samples(latest_pts + 1);

        let video_packets: Vec<EncodedPacket> = self
            .video
            .iter()
            .skip(start_idx)
            .map(|v| v.pkt.clone())
            .collect();
        let audio_packets: Vec<(u32, EncodedPacket)> = self
            .audio
            .iter()
            .filter(|a| a.pkt.pts >= start_audio_pts - 2048 && a.pkt.pts <= end_audio_pts + 2048)
            .map(|a| (a.track_idx, a.pkt.clone()))
            .collect();

        let duration = (latest_pts - start_video_pts + 1).max(1) as f64 / self.fps as f64;
        // Label the clip after the latest non-Desktop game seen in the clip window, or else the latest source label.
        let source_label = self
            .video
            .iter()
            .skip(start_idx)
            .rev()
            .find(|v| !v.source_label.starts_with("Desktop"))
            .unwrap_or(latest)
            .source_label
            .clone();

        Ok(ClipSnapshot {
            source_label,
            video_start_pts: start_video_pts,
            audio_start_pts: start_audio_pts,
            duration_secs: duration,
            video_packets,
            audio_packets,
        })
    }
}

/// Thread-safe shared wrapper around `ReplayBuffer` that implements `PacketObserver`.
#[derive(Clone)]
pub struct SharedReplayBuffer {
    inner: Arc<Mutex<ReplayBuffer>>,
}

impl SharedReplayBuffer {
    pub fn new(fps: u32, max_duration_secs: u32, max_bytes: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ReplayBuffer::new(
                fps,
                max_duration_secs,
                max_bytes,
            ))),
        }
    }

    pub fn stats(&self) -> ReplayBufferStats {
        self.inner.lock().stats()
    }

    pub fn clear(&self) {
        self.inner.lock().clear();
    }

    pub fn set_limits(&self, fps: u32, max_duration_secs: u32, max_bytes: usize) {
        self.inner.lock().set_limits(fps, max_duration_secs, max_bytes);
    }

    pub fn snapshot_clip(&self, duration_secs: u32) -> Result<ClipSnapshot> {
        self.inner.lock().snapshot_clip(duration_secs)
    }

    pub fn make_observer(&self) -> Box<dyn PacketObserver> {
        Box::new(ReplayPacketObserver {
            buf: Arc::clone(&self.inner),
        })
    }
}

struct ReplayPacketObserver {
    buf: Arc<Mutex<ReplayBuffer>>,
}

impl PacketObserver for ReplayPacketObserver {
    fn on_video_packet(&mut self, pkt: &EncodedPacket, source_label: &str) {
        self.buf.lock().push_video(pkt, source_label);
    }

    fn on_audio_packet(&mut self, track_idx: u32, pkt: &EncodedPacket) {
        self.buf.lock().push_audio(track_idx, pkt);
    }
}

/// Prepares a clip MP4 muxer synchronously on the capture thread (sub-millisecond) and returns
/// a closure/task that writes the entire clip on a background thread with zero gaming hitch.
pub fn prepare_clip_write(
    pipeline: &CapturePipeline,
    replay: &SharedReplayBuffer,
    duration_secs: u32,
    output_mp4_path: &Path,
) -> Result<(MkvMuxer, ClipSnapshot, f64)> {
    let t0 = Instant::now();
    let snap = replay.snapshot_clip(duration_secs)?;
    let audio_refs = pipeline.audio_encoder_refs();
    let audio_titles = pipeline.audio_track_titles();
    let muxer = if audio_refs.is_empty() {
        pipeline.video_encoder().open_mp4_muxer(output_mp4_path)?
    } else {
        pipeline.video_encoder().open_mp4_muxer_with_audio(
            output_mp4_path,
            &audio_refs,
            &audio_titles,
        )?
    };
    let snapshot_ms = t0.elapsed().as_secs_f64() * 1000.0;
    Ok((muxer, snap, snapshot_ms))
}

/// Writes the snapshotted video & multi-track audio packets to the opened MP4 muxer and finalizes `+faststart`.
/// Safe to execute on a background worker thread while capture continues uninterrupted.
pub fn write_clip_snapshot(
    mut muxer: MkvMuxer,
    snap: ClipSnapshot,
    snapshot_ms: f64,
) -> Result<SavedClipInfo> {
    let t0 = Instant::now();
    let out_path = muxer.path().to_path_buf();
    let audio_tracks = muxer.audio_track_count();
    let v_count = snap.video_packets.len();
    let a_count = snap.audio_packets.len();

    for vpkt in &snap.video_packets {
        muxer.write_packet(vpkt, snap.video_start_pts)?;
    }
    if audio_tracks > 0 {
        for (track_idx, apkt) in &snap.audio_packets {
            if *track_idx < audio_tracks {
                muxer.write_audio_packet(*track_idx, apkt, snap.audio_start_pts)?;
            }
        }
    }
    muxer.finish()?;

    let file_size_bytes = std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
    let write_ms = t0.elapsed().as_secs_f64() * 1000.0;

    Ok(SavedClipInfo {
        path: out_path,
        source_label: snap.source_label,
        duration_secs: snap.duration_secs,
        video_packets: v_count,
        audio_packets: a_count,
        audio_tracks,
        file_size_bytes,
        snapshot_ms,
        write_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use recorder_ffmpeg::FfmpegAudioEncoder;

    #[test]
    fn enforces_hard_ram_cap_under_heavy_load() {
        // Generate real AAC packets so we test actual FfPacket ref-counting & eviction.
        let mut aenc = FfmpegAudioEncoder::open_aac(48_000, 2, 192).unwrap();
        let silence = vec![0.0f32; aenc.frame_size() as usize * 2];
        let mut sample_pkts = Vec::new();
        for i in 0..40 {
            let pkts = aenc
                .encode_interleaved_f32(&silence, i * aenc.frame_size() as i64)
                .unwrap();
            sample_pkts.extend(pkts);
        }
        assert!(!sample_pkts.is_empty());

        // Set a strict 1 MB cap (minimum enforced floor) and push > 2 MB worth of packets.
        let cap = 1024 * 1024;
        let mut buf = ReplayBuffer::new(60, 300, cap);
        let mut pts = 0i64;
        for gop in 0..120 {
            for f in 0..60 {
                let mut pkt = sample_pkts[(gop + f) % sample_pkts.len()].clone();
                pkt.pts = pts;
                pkt.dts = pts;
                pkt.is_keyframe = f == 0;
                // Simulate a realistic ~16 KB compressed frame size in accounting
                pkt.size_bytes = 16_000;
                buf.push_video(&pkt, "TestGame");
                pts += 1;
            }
        }
        let st = buf.stats();
        assert!(
            st.used_bytes <= st.max_bytes,
            "Replay buffer exceeded hard RAM cap: {} > {}",
            st.used_bytes,
            st.max_bytes
        );
        assert!(st.evictions > 0, "Expected GOP evictions to keep within cap");
        assert!(
            buf.video.front().unwrap().pkt.is_keyframe,
            "Buffer front must always remain aligned to a keyframe after GOP eviction"
        );
    }

    #[test]
    fn replay_buffer_clip_preserves_wall_clock_duration_and_sync_across_stalls() {
        let mut aenc = FfmpegAudioEncoder::open_aac(AUDIO_SAMPLE_RATE, 2, 192).unwrap();
        let silence = vec![0.0f32; aenc.frame_size() as usize * 2];
        let mut audio_pkts = Vec::new();
        // 10 seconds of 48 kHz audio packets.
        for i in 0..470 {
            let pkts = aenc
                .encode_interleaved_f32(&silence, i * aenc.frame_size() as i64)
                .unwrap();
            audio_pkts.extend(pkts);
        }
        assert!(!audio_pkts.is_empty());

        let mut buf = ReplayBuffer::new(60, 300, 64 * 1024 * 1024);
        // Push 10.0 real seconds (600 ticks @ 60 FPS) with simulated 50-150 ms stalls so only ~540 frames exist.
        let mut pts: i64 = 0;
        let mut frame_idx: usize = 0;
        while pts < 600 {
            let mut vpkt = audio_pkts[frame_idx % audio_pkts.len()].clone();
            vpkt.pts = pts;
            vpkt.dts = pts;
            vpkt.is_keyframe = pts == 0 || (pts % 120) < 10 && (frame_idx == 0 || buf.video.back().map_or(true, |b| b.pkt.pts / 120 != pts / 120));
            vpkt.size_bytes = 8_000;
            buf.push_video(&vpkt, "Overwatch");
            frame_idx += 1;

            if pts % 100 == 30 {
                pts += 9; // 150 ms stall
            } else if pts % 100 == 70 {
                pts += 4; // 67 ms stall
            } else {
                pts += 1;
            }
        }
        for apkt in &audio_pkts {
            buf.push_audio(0, apkt);
        }

        let snap = buf.snapshot_clip(5).unwrap();
        assert!(snap.video_packets.first().unwrap().is_keyframe);
        // Verify strictly monotonic video PTS/DTS in snapshot.
        for w in snap.video_packets.windows(2) {
            assert!(w[1].pts > w[0].pts, "Non-monotonic clip video PTS");
            assert!(w[1].dts > w[0].dts, "Non-monotonic clip video DTS");
        }
        let expected_v_dur = (snap.video_packets.last().unwrap().pts - snap.video_start_pts + 1) as f64 / 60.0;
        assert!(
            (snap.duration_secs - expected_v_dur).abs() < 1e-6,
            "Clip duration should reflect QPC PTS span, not packet count"
        );
        assert!(
            snap.duration_secs >= 4.9,
            "Expected >= 4.9s clip duration, got {:.3}s",
            snap.duration_secs
        );
        // Verify audio packets span the exact same wall-clock duration as the video clip.
        let first_a_pts = snap.audio_packets.first().unwrap().1.pts;
        let last_a_pts = snap.audio_packets.last().unwrap().1.pts;
        let audio_span_secs = (last_a_pts - first_a_pts) as f64 / AUDIO_SAMPLE_RATE as f64;
        assert!(
            (audio_span_secs - snap.duration_secs).abs() <= 0.12,
            "Clip audio span ({:.3}s) drifted from video duration ({:.3}s)",
            audio_span_secs,
            snap.duration_secs
        );
    }

    #[test]
    fn replay_buffer_resets_cleanly_when_new_session_restarts_pts() {
        let mut aenc = FfmpegAudioEncoder::open_aac(AUDIO_SAMPLE_RATE, 2, 192).unwrap();
        let silence = vec![0.0f32; aenc.frame_size() as usize * 2];
        let mut base_pkt = None;
        for i in 0..4 {
            if let Some(pkt) = aenc
                .encode_interleaved_f32(&silence, i * aenc.frame_size() as i64)
                .unwrap()
                .pop()
            {
                base_pkt = Some(pkt);
                break;
            }
        }
        let base_pkt = base_pkt.expect("expected AAC encoder to emit a packet");

        let mut buf = ReplayBuffer::new(60, 300, 16 * 1024 * 1024);
        // Old session ends at PTS 10000..10120.
        for p in 10_000..10_120 {
            let mut pkt = base_pkt.clone();
            pkt.pts = p;
            pkt.dts = p;
            pkt.is_keyframe = p == 10_000;
            buf.push_video(&pkt, "OldSession");
        }
        assert!(buf.stats().buffered_secs >= 1.9);

        // Brand-new session starts fresh at PTS 0..120 (must auto-clear old session!).
        for p in 0..120 {
            let mut pkt = base_pkt.clone();
            pkt.pts = p;
            pkt.dts = p;
            pkt.is_keyframe = p == 0;
            buf.push_video(&pkt, "NewSession");
        }
        let st = buf.stats();
        assert!(
            st.buffered_secs >= 1.9 && st.buffered_secs <= 2.1,
            "Expected ~2.0s buffered after session restart, got {:.3}s",
            st.buffered_secs
        );
        let snap = buf.snapshot_clip(5).unwrap();
        assert_eq!(snap.source_label, "NewSession");
        assert_eq!(snap.video_start_pts, 0);
        for w in snap.video_packets.windows(2) {
            assert!(w[1].pts > w[0].pts);
        }
    }
}
