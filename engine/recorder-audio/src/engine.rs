use crate::devices::{
    active_audio_session_pids, classify_audio_pids, snapshot_process_tree, TrackPidAssignment,
};
use crate::ring::TimedPcmBuffer;
use crate::wasapi::{MicCaptureHandle, ProcessLoopbackHandle};
use anyhow::Result;
use parking_lot::Mutex;
use recorder_core::{qpc_delta_samples, qpc_now, AudioConfig};
use recorder_ffmpeg::{EncodedPacket, FfmpegAudioEncoder};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u32 = 2;
pub const AUDIO_TRACK_COUNT: usize = 5;
pub const AAC_FRAME_SAMPLES: usize = 1024;
/// 60 ms read-behind safety window so all WASAPI threads have delivered packets for `[t .. t + 1024)`.
const MIX_SAFETY_LATENCY_SAMPLES: i64 = 2880;

pub const TRACK_TITLES: [&str; AUDIO_TRACK_COUNT] = [
    "Full Mix",
    "Microphone",
    "Game",
    "Voice",
    "Desktop / Music",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum AudioTrackId {
    FullMix = 0,
    Mic = 1,
    Game = 2,
    Voice = 3,
    Desktop = 4,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct AudioTrackLevels {
    /// Peak amplitude (0.0..=1.0) for [FullMix, Mic, Game, Voice, Desktop].
    pub peak: [f32; AUDIO_TRACK_COUNT],
    /// RMS amplitude (0.0..=1.0) for [FullMix, Mic, Game, Voice, Desktop].
    pub rms: [f32; AUDIO_TRACK_COUNT],
}

pub struct MixedAudioBlock {
    pub pts_samples: i64,
    /// Interleaved stereo 48 kHz f32 buffers for all 5 tracks (`AAC_FRAME_SAMPLES * 2` floats each).
    pub tracks: [Vec<f32>; AUDIO_TRACK_COUNT],
}

struct DynamicCaptures {
    desired_game_pid: Option<u32>,
    game_capture: Option<ProcessLoopbackHandle>,
    voice_captures: HashMap<u32, ProcessLoopbackHandle>,
    desktop_captures: HashMap<u32, ProcessLoopbackHandle>,
    last_assignment: TrackPidAssignment,
}

/// Soft-limiting clip guard so Track 1 Full Mix never harsh-clips when multiple loud sources sum.
#[inline]
fn soft_limit(x: f32) -> f32 {
    if x.abs() <= 0.88 {
        x
    } else {
        let sign = x.signum();
        let excess = x.abs() - 0.88;
        sign * (0.88 + 0.12 * (excess / (0.12 + excess)))
    }
}

fn compute_peak_rms(interleaved: &[f32]) -> (f32, f32) {
    if interleaved.is_empty() {
        return (0.0, 0.0);
    }
    let mut peak = 0.0f32;
    let mut sum_sq = 0.0f64;
    for &s in interleaved {
        let a = s.abs();
        if a > peak {
            peak = a;
        }
        sum_sq += (s as f64) * (s as f64);
    }
    let rms = (sum_sq / interleaved.len() as f64).sqrt() as f32;
    (peak.min(1.0), rms.min(1.0))
}

/// Live 5-track WASAPI multi-track audio capture & QPC-synchronized mixer.
pub struct AudioEngine {
    cfg: AudioConfig,
    origin_qpc: i64,
    next_mix_sample: i64,
    mic_capture: Option<MicCaptureHandle>,
    captures: Arc<Mutex<DynamicCaptures>>,
    levels: Arc<Mutex<AudioTrackLevels>>,
    stop_watcher: Arc<AtomicBool>,
    watcher_thread: Option<JoinHandle<()>>,
    /// Optional extra injected buffers (indices 1..4) for deterministic test harnesses.
    test_buffers: [Arc<TimedPcmBuffer>; AUDIO_TRACK_COUNT],
}

impl AudioEngine {
    pub fn start(cfg: AudioConfig, origin_qpc: i64, initial_game_pid: Option<u32>) -> Self {
        let mic_capture = if cfg.enabled && cfg.record_mic {
            Some(MicCaptureHandle::spawn(cfg.mic_device_id.clone(), origin_qpc))
        } else {
            None
        };

        let captures = Arc::new(Mutex::new(DynamicCaptures {
            desired_game_pid: initial_game_pid,
            game_capture: None,
            voice_captures: HashMap::new(),
            desktop_captures: HashMap::new(),
            last_assignment: TrackPidAssignment::default(),
        }));
        let levels = Arc::new(Mutex::new(AudioTrackLevels::default()));
        let stop_watcher = Arc::new(AtomicBool::new(false));

        let watcher_thread = if cfg.enabled {
            let cap_bg = Arc::clone(&captures);
            let stop_bg = Arc::clone(&stop_watcher);
            let cfg_bg = cfg.clone();
            let self_pid = std::process::id();

            // Perform immediate synchronous refresh so initial game/voice/desktop captures start right away.
            refresh_dynamic_captures(&cap_bg, &cfg_bg, origin_qpc, self_pid);

            thread::Builder::new()
                .name("audio-session-watcher".to_string())
                .spawn(move || {
                    while !stop_bg.load(Ordering::Acquire) {
                        for _ in 0..7 {
                            if stop_bg.load(Ordering::Acquire) {
                                return;
                            }
                            thread::sleep(Duration::from_millis(50));
                        }
                        refresh_dynamic_captures(&cap_bg, &cfg_bg, origin_qpc, self_pid);
                    }
                })
                .ok()
        } else {
            None
        };

        Self {
            cfg,
            origin_qpc,
            next_mix_sample: 0,
            mic_capture,
            captures,
            levels,
            stop_watcher,
            watcher_thread,
            test_buffers: std::array::from_fn(|_| Arc::new(TimedPcmBuffer::new())),
        }
    }

    pub fn origin_qpc(&self) -> i64 {
        self.origin_qpc
    }

    pub fn current_assignment(&self) -> TrackPidAssignment {
        self.captures.lock().last_assignment.clone()
    }

    pub fn levels(&self) -> AudioTrackLevels {
        *self.levels.lock()
    }

    /// Retargets Track 3 (Game) seamlessly when switching between games or desktop mode.
    pub fn set_game_pid(&self, game_pid: Option<u32>) {
        {
            let mut st = self.captures.lock();
            st.desired_game_pid = game_pid;
        }
        if self.cfg.enabled {
            refresh_dynamic_captures(&self.captures, &self.cfg, self.origin_qpc, std::process::id());
        }
    }

    /// Returns a test buffer for injecting deterministic PCM on tracks 1..4 in automated tests.
    pub fn test_track_buffer(&self, track: AudioTrackId) -> Arc<TimedPcmBuffer> {
        Arc::clone(&self.test_buffers[track as usize])
    }

    /// Mixes all complete 1024-sample AAC frames ready up to `now_qpc - safety_latency`.
    pub fn drain_ready_blocks(&mut self) -> Vec<MixedAudioBlock> {
        let now = qpc_now();
        let wall_sample = qpc_delta_samples(self.origin_qpc, now, AUDIO_SAMPLE_RATE);
        let ready_limit = wall_sample - MIX_SAFETY_LATENCY_SAMPLES;
        self.drain_up_to_sample(ready_limit)
    }

    /// Drains remaining blocks up to `target_sample` (used during clean session flush).
    pub fn drain_up_to_sample(&mut self, target_sample: i64) -> Vec<MixedAudioBlock> {
        let mut blocks = Vec::new();
        while self.next_mix_sample + AAC_FRAME_SAMPLES as i64 <= target_sample {
            let start = self.next_mix_sample;
            self.next_mix_sample += AAC_FRAME_SAMPLES as i64;
            blocks.push(self.mix_one_block(start));
        }
        blocks
    }

    fn mix_one_block(&self, start_sample: i64) -> MixedAudioBlock {
        let len = AAC_FRAME_SAMPLES * AUDIO_CHANNELS as usize;
        let mut tracks: [Vec<f32>; AUDIO_TRACK_COUNT] = std::array::from_fn(|_| vec![0.0f32; len]);

        // Track 2: Microphone
        if self.cfg.record_mic {
            if let Some(mic) = &self.mic_capture {
                mic.buffer().sum_into(start_sample, &mut tracks[AudioTrackId::Mic as usize]);
            }
        }
        self.test_buffers[AudioTrackId::Mic as usize]
            .sum_into(start_sample, &mut tracks[AudioTrackId::Mic as usize]);

        // Tracks 3, 4, 5: Game, Voice, Desktop
        {
            let st = self.captures.lock();
            if self.cfg.record_game {
                if let Some(game) = &st.game_capture {
                    game.buffer()
                        .sum_into(start_sample, &mut tracks[AudioTrackId::Game as usize]);
                }
            }
            if self.cfg.record_voice {
                for h in st.voice_captures.values() {
                    h.buffer()
                        .sum_into(start_sample, &mut tracks[AudioTrackId::Voice as usize]);
                }
            }
            if self.cfg.record_desktop {
                for h in st.desktop_captures.values() {
                    h.buffer()
                        .sum_into(start_sample, &mut tracks[AudioTrackId::Desktop as usize]);
                }
            }
        }
        self.test_buffers[AudioTrackId::Game as usize]
            .sum_into(start_sample, &mut tracks[AudioTrackId::Game as usize]);
        self.test_buffers[AudioTrackId::Voice as usize]
            .sum_into(start_sample, &mut tracks[AudioTrackId::Voice as usize]);
        self.test_buffers[AudioTrackId::Desktop as usize]
            .sum_into(start_sample, &mut tracks[AudioTrackId::Desktop as usize]);

        // Track 1: Full Mix = soft-limited sum of Tracks 2..5 with configured gains.
        let g_mic = self.cfg.mic_gain;
        let g_game = self.cfg.game_gain;
        let g_voice = self.cfg.voice_gain;
        let g_desk = self.cfg.desktop_gain;
        for i in 0..len {
            let sum = tracks[1][i] * g_mic
                + tracks[2][i] * g_game
                + tracks[3][i] * g_voice
                + tracks[4][i] * g_desk;
            tracks[0][i] = soft_limit(sum);
        }

        // Update live level meters.
        let mut lv = AudioTrackLevels::default();
        for t in 0..AUDIO_TRACK_COUNT {
            let (p, r) = compute_peak_rms(&tracks[t]);
            lv.peak[t] = p;
            lv.rms[t] = r;
        }
        *self.levels.lock() = lv;

        MixedAudioBlock {
            pts_samples: start_sample,
            tracks,
        }
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.stop_watcher.store(true, Ordering::Release);
        if let Some(t) = self.watcher_thread.take() {
            let _ = t.join();
        }
        // Explicitly drop dynamic loopback captures and mic capture cleanly.
        let mut st = self.captures.lock();
        st.game_capture = None;
        st.voice_captures.clear();
        st.desktop_captures.clear();
    }
}

fn refresh_dynamic_captures(
    captures: &Mutex<DynamicCaptures>,
    cfg: &AudioConfig,
    origin_qpc: i64,
    self_pid: u32,
) {
    let active_pids = active_audio_session_pids();
    let tree = snapshot_process_tree();
    let desired_game_pid = captures.lock().desired_game_pid;

    let assignment = classify_audio_pids(
        &active_pids,
        &tree,
        desired_game_pid,
        &cfg.voice_app_executables,
        cfg.exclude_sonar_playback,
        self_pid,
    );

    let mut st = captures.lock();

    // Sync Track 3: Game capture
    if cfg.record_game {
        let current_gp = st.game_capture.as_ref().map(|h| h.pid());
        if current_gp != assignment.game_pid {
            st.game_capture = assignment
                .game_pid
                .map(|pid| ProcessLoopbackHandle::spawn(pid, origin_qpc));
        }
    } else {
        st.game_capture = None;
    }

    // Sync Track 4: Voice captures
    if cfg.record_voice {
        st.voice_captures
            .retain(|pid, _| assignment.voice_pids.contains(pid));
        for &pid in &assignment.voice_pids {
            st.voice_captures
                .entry(pid)
                .or_insert_with(|| ProcessLoopbackHandle::spawn(pid, origin_qpc));
        }
    } else {
        st.voice_captures.clear();
    }

    // Sync Track 5: Desktop captures
    if cfg.record_desktop {
        st.desktop_captures
            .retain(|pid, _| assignment.desktop_pids.contains(pid));
        for &pid in &assignment.desktop_pids {
            st.desktop_captures
                .entry(pid)
                .or_insert_with(|| ProcessLoopbackHandle::spawn(pid, origin_qpc));
        }
    } else {
        st.desktop_captures.clear();
    }

    st.last_assignment = assignment;
}

/// Manages 5 independent AAC encoders corresponding to TRACK_TITLES.
pub struct MultiTrackAudioEncoders {
    encoders: Vec<FfmpegAudioEncoder>,
}

impl MultiTrackAudioEncoders {
    pub fn open(bitrate_kbps: u32) -> Result<Self> {
        let mut encoders = Vec::with_capacity(AUDIO_TRACK_COUNT);
        for _ in 0..AUDIO_TRACK_COUNT {
            encoders.push(FfmpegAudioEncoder::open_aac(
                AUDIO_SAMPLE_RATE,
                AUDIO_CHANNELS,
                bitrate_kbps.clamp(64, 320),
            )?);
        }
        Ok(Self { encoders })
    }

    pub fn encoder_refs(&self) -> Vec<&FfmpegAudioEncoder> {
        self.encoders.iter().collect()
    }

    pub fn track_titles() -> &'static [&'static str] {
        &TRACK_TITLES
    }

    pub fn encode_block(&mut self, block: &MixedAudioBlock) -> Result<Vec<(u32, EncodedPacket)>> {
        let mut out = Vec::with_capacity(AUDIO_TRACK_COUNT);
        for (idx, enc) in self.encoders.iter_mut().enumerate() {
            let pkts = enc.encode_interleaved_f32(&block.tracks[idx], block.pts_samples)?;
            for pkt in pkts {
                out.push((idx as u32, pkt));
            }
        }
        Ok(out)
    }

    pub fn flush(&mut self) -> Result<Vec<(u32, EncodedPacket)>> {
        let mut out = Vec::new();
        for (idx, enc) in self.encoders.iter_mut().enumerate() {
            let pkts = enc.flush()?;
            for pkt in pkts {
                out.push((idx as u32, pkt));
            }
        }
        Ok(out)
    }
}
