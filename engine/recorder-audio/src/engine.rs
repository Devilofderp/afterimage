use crate::devices::{
    active_audio_session_pids, classify_split_app_pids, snapshot_process_tree,
    SplitAppPidAssignment, TrackPidAssignment,
};
use crate::dsp::MicDspSettings;
use crate::ring::TimedPcmBuffer;
use crate::wasapi::{MicCaptureHandle, ProcessLoopbackHandle, RenderLoopbackHandle};
use anyhow::Result;
use parking_lot::Mutex;
use recorder_core::{
    qpc_delta_samples, qpc_now, AudioAppSource, AudioCaptureMode, AudioConfig,
};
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
pub const MAX_AUDIO_TRACKS: usize = 8;
pub const AAC_FRAME_SAMPLES: usize = 1024;
/// 40 ms read-behind safety window so all 20 ms WASAPI threads have delivered packets for `[t .. t + 1024)`.
const MIX_SAFETY_LATENCY_SAMPLES: i64 = 1920;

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
    /// Peak amplitude (0.0..=1.0) for [FullMix, Mic, Game, App1/Voice, Other/Desktop].
    pub peak: [f32; AUDIO_TRACK_COUNT],
    /// RMS amplitude (0.0..=1.0) for [FullMix, Mic, Game, App1/Voice, Other/Desktop].
    pub rms: [f32; AUDIO_TRACK_COUNT],
}

pub struct MixedAudioBlock {
    pub pts_samples: i64,
    /// Interleaved stereo 48 kHz f32 buffers for every configured output track (`AAC_FRAME_SAMPLES * 2` floats each).
    pub tracks: Vec<Vec<f32>>,
}

struct DynamicCaptures {
    desired_game_pid: Option<u32>,
    game_capture: Option<ProcessLoopbackHandle>,
    app_captures: Vec<HashMap<u32, ProcessLoopbackHandle>>,
    desktop_captures: HashMap<u32, ProcessLoopbackHandle>,
    last_split_assignment: SplitAppPidAssignment,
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

/// Computes the deterministic output track titles for an `AudioConfig`.
pub fn resolve_audio_track_titles(cfg: &AudioConfig) -> Vec<String> {
    if !cfg.enabled {
        return Vec::new();
    }
    if !cfg.multiple_audio_tracks {
        return vec!["Full Mix".to_string()];
    }
    match cfg.capture_mode {
        AudioCaptureMode::AllPcAudio => vec![
            "Full Mix".to_string(),
            "Microphone".to_string(),
            "PC Audio".to_string(),
        ],
        AudioCaptureMode::SplitByProcess => {
            let mut titles = vec![
                "Full Mix".to_string(),
                "Microphone".to_string(),
                "Game".to_string(),
            ];
            let apps = cfg.effective_app_sources();
            let max_apps = if cfg.record_desktop {
                MAX_AUDIO_TRACKS.saturating_sub(4) // reserve 1 slot for Desktop / Other
            } else {
                MAX_AUDIO_TRACKS.saturating_sub(3)
            };
            for app in apps.iter().take(max_apps) {
                if app.enabled {
                    titles.push(app.display_title());
                }
            }
            if cfg.record_desktop && titles.len() < MAX_AUDIO_TRACKS {
                titles.push("Desktop / Other".to_string());
            }
            titles
        }
    }
}

/// Live multi-track WASAPI audio capture & QPC-synchronized mixer supporting both
/// Split-by-Process (Game + customizable per-app tracks) and All PC Audio modes.
pub struct AudioEngine {
    cfg: AudioConfig,
    enabled_apps: Vec<AudioAppSource>,
    track_titles: Vec<String>,
    origin_qpc: i64,
    next_mix_sample: i64,
    mic_capture: Option<MicCaptureHandle>,
    render_capture: Option<RenderLoopbackHandle>,
    captures: Arc<Mutex<DynamicCaptures>>,
    levels: Arc<Mutex<AudioTrackLevels>>,
    stop_watcher: Arc<AtomicBool>,
    watcher_thread: Option<JoinHandle<()>>,
    /// Optional extra injected buffers (indices 0..4) for deterministic test harnesses.
    test_buffers: [Arc<TimedPcmBuffer>; AUDIO_TRACK_COUNT],
}

impl AudioEngine {
    pub fn start(cfg: AudioConfig, origin_qpc: i64, initial_game_pid: Option<u32>) -> Self {
        let dsp_settings = MicDspSettings {
            noise_gate_enabled: cfg.mic_noise_gate_enabled,
            noise_gate_threshold_db: cfg.mic_noise_gate_threshold_db,
            noise_suppression_enabled: cfg.mic_noise_suppression_enabled,
        };
        let mic_capture = if cfg.enabled && cfg.record_mic {
            Some(MicCaptureHandle::spawn_with_dsp(
                cfg.mic_device_id.clone(),
                origin_qpc,
                dsp_settings,
            ))
        } else {
            None
        };

        let render_capture = if cfg.enabled && cfg.capture_mode == AudioCaptureMode::AllPcAudio {
            Some(RenderLoopbackHandle::spawn(
                cfg.output_device_id.clone(),
                origin_qpc,
            ))
        } else {
            None
        };

        let track_titles = resolve_audio_track_titles(&cfg);
        let max_apps = if cfg.record_desktop {
            MAX_AUDIO_TRACKS.saturating_sub(4)
        } else {
            MAX_AUDIO_TRACKS.saturating_sub(3)
        };
        let enabled_apps: Vec<AudioAppSource> = if cfg.capture_mode == AudioCaptureMode::SplitByProcess
        {
            cfg.effective_app_sources()
                .into_iter()
                .filter(|a| a.enabled)
                .take(max_apps)
                .collect()
        } else {
            Vec::new()
        };

        let captures = Arc::new(Mutex::new(DynamicCaptures {
            desired_game_pid: initial_game_pid,
            game_capture: None,
            app_captures: (0..enabled_apps.len()).map(|_| HashMap::new()).collect(),
            desktop_captures: HashMap::new(),
            last_split_assignment: SplitAppPidAssignment::default(),
        }));
        let levels = Arc::new(Mutex::new(AudioTrackLevels::default()));
        let stop_watcher = Arc::new(AtomicBool::new(false));

        let watcher_thread =
            if cfg.enabled && cfg.capture_mode == AudioCaptureMode::SplitByProcess {
                let cap_bg = Arc::clone(&captures);
                let stop_bg = Arc::clone(&stop_watcher);
                let cfg_bg = cfg.clone();
                let apps_bg = enabled_apps.clone();
                let self_pid = std::process::id();

                thread::Builder::new()
                    .name("audio-session-watcher".to_string())
                    .spawn(move || {
                        // Run initial discovery immediately on the background thread so
                        // CapturePipeline::start_with_audio doesn't stall past `origin_qpc`.
                        refresh_dynamic_captures(
                            &cap_bg,
                            &cfg_bg,
                            &apps_bg,
                            origin_qpc,
                            self_pid,
                        );
                        while !stop_bg.load(Ordering::Acquire) {
                            for _ in 0..7 {
                                if stop_bg.load(Ordering::Acquire) {
                                    return;
                                }
                                thread::sleep(Duration::from_millis(50));
                            }
                            refresh_dynamic_captures(
                                &cap_bg,
                                &cfg_bg,
                                &apps_bg,
                                origin_qpc,
                                self_pid,
                            );
                        }
                    })
                    .ok()
            } else {
                None
            };

        Self {
            cfg,
            enabled_apps,
            track_titles,
            origin_qpc,
            next_mix_sample: 0,
            mic_capture,
            render_capture,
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

    pub fn track_titles(&self) -> &[String] {
        &self.track_titles
    }

    pub fn track_count(&self) -> usize {
        self.track_titles.len()
    }

    pub fn current_assignment(&self) -> TrackPidAssignment {
        let st = self.captures.lock();
        let voice_pids = st
            .last_split_assignment
            .app_pids
            .first()
            .cloned()
            .unwrap_or_default();
        TrackPidAssignment {
            game_pid: st.last_split_assignment.game_pid,
            voice_pids,
            desktop_pids: st.last_split_assignment.desktop_pids.clone(),
        }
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
        if self.cfg.enabled && self.cfg.capture_mode == AudioCaptureMode::SplitByProcess {
            refresh_dynamic_captures(
                &self.captures,
                &self.cfg,
                &self.enabled_apps,
                self.origin_qpc,
                std::process::id(),
            );
        }
    }

    /// Returns a test buffer for injecting deterministic PCM on tracks 1..4 in automated tests.
    pub fn test_track_buffer(&self, track: AudioTrackId) -> Arc<TimedPcmBuffer> {
        Arc::clone(&self.test_buffers[track as usize])
    }

    fn sync_offset_samples(&self) -> i64 {
        let clamped_ms = self.cfg.sync_offset_ms.clamp(-500, 500) as i64;
        (clamped_ms * AUDIO_SAMPLE_RATE as i64) / 1000
    }

    /// Mixes all complete 1024-sample AAC frames ready up to `now_qpc - safety_latency`.
    pub fn drain_ready_blocks(&mut self) -> Vec<MixedAudioBlock> {
        let now = qpc_now();
        let wall_sample = qpc_delta_samples(self.origin_qpc, now, AUDIO_SAMPLE_RATE);
        let offset = self.sync_offset_samples();
        // If user requests negative offset (advancing audio), wait slightly longer so future samples exist.
        let extra_advance = (-offset).max(0);
        let ready_limit = wall_sample - MIX_SAFETY_LATENCY_SAMPLES - extra_advance;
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
        let read_sample = start_sample - self.sync_offset_samples();

        // Always collect Microphone stem first.
        let mut mic_buf = vec![0.0f32; len];
        if self.cfg.record_mic {
            if let Some(mic) = &self.mic_capture {
                mic.buffer().sum_into(read_sample, &mut mic_buf);
            }
        }
        self.test_buffers[AudioTrackId::Mic as usize].sum_into(read_sample, &mut mic_buf);

        let mut full_mix = vec![0.0f32; len];
        let mut out_tracks: Vec<Vec<f32>> = Vec::with_capacity(self.track_titles.len().max(1));
        let mut lv = AudioTrackLevels::default();

        match self.cfg.capture_mode {
            AudioCaptureMode::AllPcAudio => {
                let mut pc_buf = vec![0.0f32; len];
                if let Some(render) = &self.render_capture {
                    render.buffer().sum_into(read_sample, &mut pc_buf);
                }
                self.test_buffers[AudioTrackId::Game as usize].sum_into(read_sample, &mut pc_buf);
                self.test_buffers[AudioTrackId::Voice as usize].sum_into(read_sample, &mut pc_buf);
                self.test_buffers[AudioTrackId::Desktop as usize]
                    .sum_into(read_sample, &mut pc_buf);

                let g_mic = self.cfg.mic_gain.clamp(0.0, 2.0);
                let g_out = self.cfg.output_gain.clamp(0.0, 2.0);
                for i in 0..len {
                    full_mix[i] = soft_limit(mic_buf[i] * g_mic + pc_buf[i] * g_out);
                }

                let (p0, r0) = compute_peak_rms(&full_mix);
                let (p1, r1) = compute_peak_rms(&mic_buf);
                let (p2, r2) = compute_peak_rms(&pc_buf);
                lv.peak[0] = p0;
                lv.rms[0] = r0;
                lv.peak[1] = p1;
                lv.rms[1] = r1;
                lv.peak[2] = p2;
                lv.rms[2] = r2;

                out_tracks.push(full_mix);
                if self.cfg.multiple_audio_tracks {
                    out_tracks.push(mic_buf);
                    out_tracks.push(pc_buf);
                }
            }
            AudioCaptureMode::SplitByProcess => {
                let mut game_buf = vec![0.0f32; len];
                let mut app_bufs: Vec<Vec<f32>> =
                    (0..self.enabled_apps.len()).map(|_| vec![0.0f32; len]).collect();
                let mut desk_buf = vec![0.0f32; len];

                {
                    let st = self.captures.lock();
                    if self.cfg.record_game {
                        if let Some(game) = &st.game_capture {
                            game.buffer().sum_into(read_sample, &mut game_buf);
                        }
                    }
                    for (idx, handles) in st.app_captures.iter().enumerate() {
                        if let Some(dst) = app_bufs.get_mut(idx) {
                            for h in handles.values() {
                                h.buffer().sum_into(read_sample, dst);
                            }
                        }
                    }
                    if self.cfg.record_desktop {
                        for h in st.desktop_captures.values() {
                            h.buffer().sum_into(read_sample, &mut desk_buf);
                        }
                    }
                }

                // Inject deterministic test buffers when present.
                self.test_buffers[AudioTrackId::Game as usize].sum_into(read_sample, &mut game_buf);
                if let Some(first_app) = app_bufs.first_mut() {
                    self.test_buffers[AudioTrackId::Voice as usize]
                        .sum_into(read_sample, first_app);
                }
                self.test_buffers[AudioTrackId::Desktop as usize]
                    .sum_into(read_sample, &mut desk_buf);

                let g_mic = self.cfg.mic_gain.clamp(0.0, 2.0);
                let g_game = self.cfg.game_gain.clamp(0.0, 2.0);
                let g_desk = self.cfg.desktop_gain.clamp(0.0, 2.0);
                for i in 0..len {
                    let mut sum = mic_buf[i] * g_mic + game_buf[i] * g_game;
                    for (idx, app) in self.enabled_apps.iter().enumerate() {
                        sum += app_bufs[idx][i] * app.volume.clamp(0.0, 2.0);
                    }
                    if self.cfg.record_desktop {
                        sum += desk_buf[i] * g_desk;
                    }
                    full_mix[i] = soft_limit(sum);
                }

                // Compute 5-slot dashboard levels cleanly.
                let (p0, r0) = compute_peak_rms(&full_mix);
                let (p1, r1) = compute_peak_rms(&mic_buf);
                let (p2, r2) = compute_peak_rms(&game_buf);
                lv.peak[0] = p0;
                lv.rms[0] = r0;
                lv.peak[1] = p1;
                lv.rms[1] = r1;
                lv.peak[2] = p2;
                lv.rms[2] = r2;
                if let Some(first_app) = app_bufs.first() {
                    let (p3, r3) = compute_peak_rms(first_app);
                    lv.peak[3] = p3;
                    lv.rms[3] = r3;
                }
                let (p4, r4) = if self.cfg.record_desktop {
                    compute_peak_rms(&desk_buf)
                } else if let Some(second_app) = app_bufs.get(1) {
                    compute_peak_rms(second_app)
                } else {
                    (0.0, 0.0)
                };
                lv.peak[4] = p4;
                lv.rms[4] = r4;

                out_tracks.push(full_mix);
                if self.cfg.multiple_audio_tracks {
                    out_tracks.push(mic_buf);
                    out_tracks.push(game_buf);
                    for ab in app_bufs {
                        out_tracks.push(ab);
                    }
                    if self.cfg.record_desktop && out_tracks.len() < MAX_AUDIO_TRACKS {
                        out_tracks.push(desk_buf);
                    }
                }
            }
        }

        *self.levels.lock() = lv;

        MixedAudioBlock {
            pts_samples: start_sample,
            tracks: out_tracks,
        }
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.stop_watcher.store(true, Ordering::Release);
        if let Some(t) = self.watcher_thread.take() {
            let _ = t.join();
        }
        let mut st = self.captures.lock();
        st.game_capture = None;
        for m in &mut st.app_captures {
            m.clear();
        }
        st.desktop_captures.clear();
    }
}

fn refresh_dynamic_captures(
    captures: &Mutex<DynamicCaptures>,
    cfg: &AudioConfig,
    enabled_apps: &[AudioAppSource],
    origin_qpc: i64,
    self_pid: u32,
) {
    let active_pids = active_audio_session_pids();
    let tree = snapshot_process_tree();
    let (desired_game_pid, existing_game_pid, existing_app_pids, existing_desktop_pids) = {
        let st = captures.lock();
        let app_sets: Vec<Vec<u32>> = st
            .app_captures
            .iter()
            .map(|m| m.keys().copied().collect())
            .collect();
        let desk_set: Vec<u32> = st.desktop_captures.keys().copied().collect();
        (
            st.desired_game_pid,
            st.game_capture.as_ref().map(|h| h.pid()),
            app_sets,
            desk_set,
        )
    };
    let app_exes: Vec<String> = enabled_apps.iter().map(|a| a.executable.clone()).collect();

    let assignment = classify_split_app_pids(
        &active_pids,
        &tree,
        desired_game_pid,
        &app_exes,
        cfg.exclude_sonar_playback,
        self_pid,
    );

    // Spawn any newly needed WASAPI loopback threads OUTSIDE `captures.lock()` so the 60 FPS
    // video/audio mixer thread is never blocked on OS thread creation.
    let new_game_handle = if cfg.record_game && existing_game_pid != assignment.game_pid {
        assignment
            .game_pid
            .map(|pid| ProcessLoopbackHandle::spawn(pid, origin_qpc))
    } else {
        None
    };

    let mut new_app_handles: Vec<(usize, u32, ProcessLoopbackHandle)> = Vec::new();
    for (idx, pids) in assignment.app_pids.iter().enumerate() {
        let existing = existing_app_pids.get(idx);
        for &pid in pids {
            if !existing.is_some_and(|v| v.contains(&pid)) {
                new_app_handles.push((idx, pid, ProcessLoopbackHandle::spawn(pid, origin_qpc)));
            }
        }
    }

    let mut new_desktop_handles: Vec<(u32, ProcessLoopbackHandle)> = Vec::new();
    if cfg.record_desktop {
        for &pid in &assignment.desktop_pids {
            if !existing_desktop_pids.contains(&pid) {
                new_desktop_handles.push((pid, ProcessLoopbackHandle::spawn(pid, origin_qpc)));
            }
        }
    }

    // Swap handles inside a microsecond lock and collect removed handles to drop/join AFTER unlocking!
    let mut dropped_handles: Vec<ProcessLoopbackHandle> = Vec::new();
    {
        let mut st = captures.lock();

        if cfg.record_game {
            let current_gp = st.game_capture.as_ref().map(|h| h.pid());
            if current_gp != assignment.game_pid {
                if let Some(old) = st.game_capture.take() {
                    dropped_handles.push(old);
                }
                st.game_capture = new_game_handle;
            } else if let Some(unused) = new_game_handle {
                dropped_handles.push(unused);
            }
        } else {
            if let Some(old) = st.game_capture.take() {
                dropped_handles.push(old);
            }
            if let Some(unused) = new_game_handle {
                dropped_handles.push(unused);
            }
        }

        for (idx, pids) in assignment.app_pids.iter().enumerate() {
            if let Some(bucket) = st.app_captures.get_mut(idx) {
                let stale: Vec<u32> = bucket
                    .keys()
                    .copied()
                    .filter(|pid| !pids.contains(pid))
                    .collect();
                for pid in stale {
                    if let Some(old) = bucket.remove(&pid) {
                        dropped_handles.push(old);
                    }
                }
            }
        }
        for (idx, pid, handle) in new_app_handles {
            if let Some(bucket) = st.app_captures.get_mut(idx) {
                if let Some(old) = bucket.insert(pid, handle) {
                    dropped_handles.push(old);
                }
            } else {
                dropped_handles.push(handle);
            }
        }

        if cfg.record_desktop {
            let stale: Vec<u32> = st
                .desktop_captures
                .keys()
                .copied()
                .filter(|pid| !assignment.desktop_pids.contains(pid))
                .collect();
            for pid in stale {
                if let Some(old) = st.desktop_captures.remove(&pid) {
                    dropped_handles.push(old);
                }
            }
            for (pid, handle) in new_desktop_handles {
                if let Some(old) = st.desktop_captures.insert(pid, handle) {
                    dropped_handles.push(old);
                }
            }
        } else {
            for (_, old) in st.desktop_captures.drain() {
                dropped_handles.push(old);
            }
            for (_, unused) in new_desktop_handles {
                dropped_handles.push(unused);
            }
        }

        st.last_split_assignment = assignment;
    }

    // Drop and join stopped WASAPI capture threads completely outside `captures.lock()`.
    drop(dropped_handles);
}

/// Manages 1..=8 independent AAC encoders matching the configured track titles.
pub struct MultiTrackAudioEncoders {
    encoders: Vec<FfmpegAudioEncoder>,
    titles: Vec<String>,
}

impl MultiTrackAudioEncoders {
    pub fn open(bitrate_kbps: u32) -> Result<Self> {
        let titles: Vec<String> = TRACK_TITLES.iter().map(|s| s.to_string()).collect();
        Self::open_with_titles(bitrate_kbps, titles)
    }

    pub fn open_with_titles(bitrate_kbps: u32, titles: Vec<String>) -> Result<Self> {
        let count = titles.len().min(MAX_AUDIO_TRACKS);
        let mut encoders = Vec::with_capacity(count);
        for _ in 0..count {
            encoders.push(FfmpegAudioEncoder::open_aac(
                AUDIO_SAMPLE_RATE,
                AUDIO_CHANNELS,
                bitrate_kbps.clamp(64, 320),
            )?);
        }
        Ok(Self {
            encoders,
            titles: titles.into_iter().take(count).collect(),
        })
    }

    pub fn encoder_refs(&self) -> Vec<&FfmpegAudioEncoder> {
        self.encoders.iter().collect()
    }

    pub fn titles(&self) -> &[String] {
        &self.titles
    }

    pub fn track_title_strs(&self) -> Vec<&str> {
        self.titles.iter().map(String::as_str).collect()
    }

    pub fn track_count(&self) -> usize {
        self.encoders.len()
    }

    pub fn track_titles() -> &'static [&'static str] {
        &TRACK_TITLES
    }

    pub fn encode_block(&mut self, block: &MixedAudioBlock) -> Result<Vec<(u32, EncodedPacket)>> {
        let mut out = Vec::with_capacity(self.encoders.len());
        for (idx, enc) in self.encoders.iter_mut().enumerate() {
            if let Some(pcm) = block.tracks.get(idx) {
                let pkts = enc.encode_interleaved_f32(pcm, block.pts_samples)?;
                for pkt in pkts {
                    out.push((idx as u32, pkt));
                }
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
