use parking_lot::Mutex;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Instant;
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

#[derive(Debug, Clone)]
pub struct ProcessMetricsSnapshot {
    pub elapsed_secs: f64,
    pub process_cpu_percent: f64,
    pub working_set_mb: f64,
    pub private_commit_mb: f64,
}

#[derive(Debug, Clone)]
pub struct GpuSample {
    pub gpu_util_percent: f64,
    pub encoder_util_percent: f64,
    pub vram_used_mb: f64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct TickStageBreakdown {
    pub sample_ms: f64,
    pub scale_ms: f64,
    pub encode_ms: f64,
    pub mux_ms: f64,
    pub audio_ms: f64,
}

#[derive(Debug, Clone)]
pub struct SessionMetricsReport {
    pub elapsed_secs: f64,
    pub total_ticks: u64,
    pub encoded_frames: u64,
    pub repeated_frames: u64,
    pub dropped_frames: u64,
    pub avg_frame_work_ms: f64,
    pub p99_frame_work_ms: f64,
    pub max_frame_work_ms: f64,
    pub avg_stages: TickStageBreakdown,
    pub max_stages: TickStageBreakdown,
    pub avg_process_cpu_percent: f64,
    pub peak_working_set_mb: f64,
    pub peak_private_commit_mb: f64,
    pub gpu_before: Option<GpuSample>,
    pub gpu_during: Option<GpuSample>,
}

pub struct MetricsTracker {
    started_at: Instant,
    start_cpu_100ns: u64,
    logical_cores: f64,
    frame_work_ms: Vec<f64>,
    stage_sum: TickStageBreakdown,
    stage_max: TickStageBreakdown,
    peak_ws_mb: f64,
    peak_private_mb: f64,
    total_ticks: u64,
    encoded_frames: u64,
    repeated_frames: u64,
    dropped_frames: u64,
    gpu_before: Arc<Mutex<Option<GpuSample>>>,
    gpu_during: Arc<Mutex<Option<GpuSample>>>,
}

impl MetricsTracker {
    pub fn start() -> Self {
        let logical_cores = std::thread::available_parallelism()
            .map(|n| n.get() as f64)
            .unwrap_or(1.0);
        let start_cpu_100ns = current_process_cpu_100ns();
        let gpu_before = Arc::new(Mutex::new(None));
        // Never spawn nvidia-smi synchronously on the capture thread (causes 80-130ms startup frame dups).
        let gb_bg = Arc::clone(&gpu_before);
        let _ = std::thread::Builder::new()
            .name("gpu-metrics-before".to_string())
            .spawn(move || {
                *gb_bg.lock() = sample_nvidia_smi();
            });
        Self {
            started_at: Instant::now(),
            start_cpu_100ns,
            logical_cores,
            frame_work_ms: Vec::with_capacity(1024),
            stage_sum: TickStageBreakdown::default(),
            stage_max: TickStageBreakdown::default(),
            peak_ws_mb: 0.0,
            peak_private_mb: 0.0,
            total_ticks: 0,
            encoded_frames: 0,
            repeated_frames: 0,
            dropped_frames: 0,
            gpu_before,
            gpu_during: Arc::new(Mutex::new(None)),
        }
    }

    pub fn record_tick(&mut self, work_ms: f64, is_repeat: bool, dropped_slots: u64) {
        self.record_tick_with_stages(work_ms, TickStageBreakdown::default(), is_repeat, dropped_slots);
    }

    pub fn record_tick_with_stages(
        &mut self,
        work_ms: f64,
        stages: TickStageBreakdown,
        is_repeat: bool,
        dropped_slots: u64,
    ) {
        self.total_ticks += 1;
        self.encoded_frames += 1;
        if is_repeat {
            self.repeated_frames += 1;
        }
        self.dropped_frames = self.dropped_frames.saturating_add(dropped_slots);
        self.stage_sum.sample_ms += stages.sample_ms;
        self.stage_sum.scale_ms += stages.scale_ms;
        self.stage_sum.encode_ms += stages.encode_ms;
        self.stage_sum.mux_ms += stages.mux_ms;
        self.stage_sum.audio_ms += stages.audio_ms;
        self.stage_max.sample_ms = self.stage_max.sample_ms.max(stages.sample_ms);
        self.stage_max.scale_ms = self.stage_max.scale_ms.max(stages.scale_ms);
        self.stage_max.encode_ms = self.stage_max.encode_ms.max(stages.encode_ms);
        self.stage_max.mux_ms = self.stage_max.mux_ms.max(stages.mux_ms);
        self.stage_max.audio_ms = self.stage_max.audio_ms.max(stages.audio_ms);
        // Keep a bounded sliding sample window so multi-hour sessions never grow unboundedly.
        if self.frame_work_ms.len() < 3600 {
            self.frame_work_ms.push(work_ms);
        } else {
            let slot = (self.total_ticks as usize) % 3600;
            self.frame_work_ms[slot] = work_ms;
        }
        if self.total_ticks % 60 == 0 {
            self.sample_memory();
        }
    }

    pub fn sample_gpu_during(&mut self) {
        let gd_bg = Arc::clone(&self.gpu_during);
        let _ = std::thread::Builder::new()
            .name("gpu-metrics-during".to_string())
            .spawn(move || {
                *gd_bg.lock() = sample_nvidia_smi();
            });
    }

    pub fn sample_memory(&mut self) {
        let (ws, priv_mb) = current_process_memory_mb();
        if ws > self.peak_ws_mb {
            self.peak_ws_mb = ws;
        }
        if priv_mb > self.peak_private_mb {
            self.peak_private_mb = priv_mb;
        }
    }

    pub fn snapshot(&mut self) -> ProcessMetricsSnapshot {
        self.sample_memory();
        let elapsed_secs = self.started_at.elapsed().as_secs_f64().max(0.001);
        let cpu_delta_secs =
            (current_process_cpu_100ns().saturating_sub(self.start_cpu_100ns)) as f64 / 10_000_000.0;
        let process_cpu_percent = (cpu_delta_secs / (elapsed_secs * self.logical_cores)) * 100.0;
        let (ws, priv_mb) = current_process_memory_mb();
        ProcessMetricsSnapshot {
            elapsed_secs,
            process_cpu_percent,
            working_set_mb: ws,
            private_commit_mb: priv_mb,
        }
    }

    pub fn finish(mut self) -> SessionMetricsReport {
        let snap = self.snapshot();
        let gpu_before = self.gpu_before.lock().clone();
        let gpu_during = self.gpu_during.lock().clone();
        let mut sorted = self.frame_work_ms;
        sorted.sort_by(|a, b| a.total_cmp(b));
        let avg = if sorted.is_empty() {
            0.0
        } else {
            sorted.iter().sum::<f64>() / sorted.len() as f64
        };
        let p99 = if sorted.is_empty() {
            0.0
        } else {
            let idx = ((sorted.len() as f64 * 0.99) as usize).min(sorted.len() - 1);
            sorted[idx]
        };
        let max = sorted.last().copied().unwrap_or(0.0);

        let denom = self.total_ticks.max(1) as f64;
        let avg_stages = TickStageBreakdown {
            sample_ms: self.stage_sum.sample_ms / denom,
            scale_ms: self.stage_sum.scale_ms / denom,
            encode_ms: self.stage_sum.encode_ms / denom,
            mux_ms: self.stage_sum.mux_ms / denom,
            audio_ms: self.stage_sum.audio_ms / denom,
        };

        SessionMetricsReport {
            elapsed_secs: snap.elapsed_secs,
            total_ticks: self.total_ticks,
            encoded_frames: self.encoded_frames,
            repeated_frames: self.repeated_frames,
            dropped_frames: self.dropped_frames,
            avg_frame_work_ms: avg,
            p99_frame_work_ms: p99,
            max_frame_work_ms: max,
            avg_stages,
            max_stages: self.stage_max,
            avg_process_cpu_percent: snap.process_cpu_percent,
            peak_working_set_mb: self.peak_ws_mb.max(snap.working_set_mb),
            peak_private_commit_mb: self.peak_private_mb.max(snap.private_commit_mb),
            gpu_before,
            gpu_during,
        }
    }
}

fn current_process_cpu_100ns() -> u64 {
    unsafe {
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        if GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
        .is_ok()
        {
            filetime_to_u64(kernel) + filetime_to_u64(user)
        } else {
            0
        }
    }
}

fn current_process_memory_mb() -> (f64, f64) {
    unsafe {
        let mut pmc = PROCESS_MEMORY_COUNTERS_EX::default();
        pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        if GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX as *mut _,
            pmc.cb,
        )
        .is_ok()
        {
            let ws = pmc.WorkingSetSize as f64 / (1024.0 * 1024.0);
            let priv_b = pmc.PrivateUsage as f64 / (1024.0 * 1024.0);
            (ws, priv_b)
        } else {
            (0.0, 0.0)
        }
    }
}

pub fn sample_nvidia_smi() -> Option<GpuSample> {
    let mut cmd = Command::new("nvidia-smi");
    cmd.args([
        "--query-gpu=utilization.gpu,utilization.encoder,memory.used",
        "--format=csv,noheader,nounits",
    ])
    .stdin(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let first_line = text.lines().next()?.trim();
    let parts: Vec<&str> = first_line.split(',').map(|s| s.trim()).collect();
    if parts.len() < 3 {
        return None;
    }
    Some(GpuSample {
        gpu_util_percent: parts[0].parse().ok()?,
        encoder_util_percent: parts[1].parse().ok()?,
        vram_used_mb: parts[2].parse().ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_nvidia_smi_runs_cleanly() {
        if let Some(sample) = sample_nvidia_smi() {
            assert!(sample.gpu_util_percent.is_finite() && sample.gpu_util_percent >= 0.0);
            assert!(sample.encoder_util_percent.is_finite() && sample.encoder_util_percent >= 0.0);
            assert!(sample.vram_used_mb.is_finite() && sample.vram_used_mb >= 0.0);
        }
    }

    #[cfg(windows)]
    #[test]
    fn create_no_window_flag_is_valid() {
        assert_eq!(CREATE_NO_WINDOW, 0x0800_0000);
    }
}
