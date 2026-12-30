use crate::d3d11::{GpuContext, MultiMonitorCanvas};
use crate::dxgi_dupl::DxgiDuplSession;
use crate::wgc::{WgcCaptureOptions, WgcCaptureSession, WgcSessionDiagnostics};
use anyhow::{anyhow, Context, Result};
use recorder_core::display::virtual_desktop_bounds;
use recorder_core::{
    find_monitor_for_window, get_window_extended_bounds, is_window_minimized, CaptureMethod,
    MonitorInfo, OverlayIncludeStrategy, Rect,
};
use recorder_ffmpeg::FfmpegHwDevice;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

#[derive(Debug, Clone)]
pub enum CaptureSourceSpec {
    Window {
        hwnd_raw: isize,
        label: String,
        include_overlays: bool,
        strategy: OverlayIncludeStrategy,
    },
    Monitor {
        monitor: MonitorInfo,
        label: String,
    },
    AllMonitors {
        monitors: Vec<MonitorInfo>,
        label: String,
    },
}

impl CaptureSourceSpec {
    pub fn label(&self) -> &str {
        match self {
            Self::Window { label, .. }
            | Self::Monitor { label, .. }
            | Self::AllMonitors { label, .. } => label,
        }
    }
}

pub struct FrameSample {
    pub texture: ID3D11Texture2D,
    pub crop: Option<Rect>,
    pub frame_seq: u64,
}

enum MonitorBackend {
    Dxgi(DxgiDuplSession),
    Wgc(WgcCaptureSession),
}

impl MonitorBackend {
    fn open(
        gpu: &GpuContext,
        monitor: &MonitorInfo,
        capture_cursor: bool,
        hide_capture_border: bool,
        method: CaptureMethod,
        target_fps: u32,
    ) -> Result<Self> {
        let wgc_opts = WgcCaptureOptions {
            capture_cursor,
            hide_capture_border,
            include_secondary_windows: false,
            target_fps,
            min_update_interval_100ns: 0,
        };
        if method != CaptureMethod::Wgc {
            match DxgiDuplSession::for_monitor(gpu, monitor.hmonitor()) {
                Ok(dupl) => return Ok(Self::Dxgi(dupl)),
                Err(e) => {
                    tracing::info!(
                        "DXGI Desktop Duplication unavailable for {} ({}); falling back to WGC",
                        monitor.device_name,
                        e
                    );
                }
            }
        }
        let session = WgcCaptureSession::for_monitor(gpu, monitor.hmonitor(), wgc_opts)?;
        Ok(Self::Wgc(session))
    }

    fn has_frame(&self) -> bool {
        match self {
            Self::Dxgi(s) => s.has_frame(),
            Self::Wgc(s) => s.has_frame(),
        }
    }

    fn is_closed(&self) -> bool {
        match self {
            Self::Dxgi(s) => s.is_closed(),
            Self::Wgc(s) => s.is_closed(),
        }
    }

    fn diagnostics(&self) -> Option<&WgcSessionDiagnostics> {
        match self {
            Self::Dxgi(_) => None,
            Self::Wgc(s) => Some(s.diagnostics()),
        }
    }

    fn sample_frame(
        &self,
        gpu: &GpuContext,
        hw_device: &FfmpegHwDevice,
    ) -> Option<(ID3D11Texture2D, u32, u32, u64)> {
        match self {
            Self::Dxgi(s) => s
                .sample_frame(gpu, hw_device)
                .map(|f| (f.texture, f.width, f.height, f.seq)),
            Self::Wgc(s) => s
                .sample_frame(gpu, hw_device)
                .map(|f| (f.texture, f.width, f.height, f.seq)),
        }
    }
}

enum SourceKind {
    SingleWindow {
        hwnd: HWND,
        session: WgcCaptureSession,
    },
    /// Monitor capture (DXGI Desktop Duplication or WGC) cropped to the target window,
    /// with optional WGC window fallback when covered in strict foreground gate mode.
    CroppedMonitorWindow {
        hwnd: HWND,
        monitor: MonitorInfo,
        monitor_session: MonitorBackend,
        window_fallback: Option<WgcCaptureSession>,
        strict_foreground_gate: bool,
    },
    SingleMonitor {
        session: MonitorBackend,
    },
    AllMonitors {
        sessions: Vec<(MonitorInfo, MonitorBackend)>,
        canvas: MultiMonitorCanvas,
    },
}

pub struct ActiveSource {
    label: String,
    kind: SourceKind,
}

impl ActiveSource {
    pub fn open(
        gpu: &GpuContext,
        spec: &CaptureSourceSpec,
        capture_cursor: bool,
        hide_capture_border: bool,
        capture_method: CaptureMethod,
        target_fps: u32,
    ) -> Result<Self> {
        let label = spec.label().to_string();
        match spec {
            CaptureSourceSpec::Window {
                hwnd_raw,
                include_overlays,
                strategy,
                ..
            } => {
                let hwnd = HWND(*hwnd_raw as *mut _);
                if is_window_minimized(hwnd) {
                    return Err(anyhow!("Target window '{}' is minimized", label));
                }

                // Explicit DXGI Desktop Duplication mode captures the monitor directly (cropped to window)
                // for lowest latency and zero DWM window throttling.
                if capture_method == CaptureMethod::DxgiDesktopDuplication {
                    let monitor = find_monitor_for_window(hwnd)
                        .context("Failed to locate monitor for DXGI window capture")?;
                    let monitor_session = MonitorBackend::open(
                        gpu,
                        &monitor,
                        capture_cursor,
                        hide_capture_border,
                        CaptureMethod::DxgiDesktopDuplication,
                        target_fps,
                    )?;
                    let win_opts = WgcCaptureOptions {
                        capture_cursor,
                        hide_capture_border,
                        include_secondary_windows: *include_overlays,
                        target_fps,
                        min_update_interval_100ns: 0,
                    };
                    let window_fallback = WgcCaptureSession::for_window(gpu, hwnd, win_opts).ok();
                    return Ok(Self {
                        label,
                        kind: SourceKind::CroppedMonitorWindow {
                            hwnd,
                            monitor,
                            monitor_session,
                            window_fallback,
                            strict_foreground_gate: false,
                        },
                    });
                }

                if *include_overlays
                    && matches!(strategy, OverlayIncludeStrategy::CroppedMonitorFallback)
                {
                    let monitor = find_monitor_for_window(hwnd).context(
                        "Failed to locate monitor for window cropped-monitor overlay mode",
                    )?;
                    let monitor_session = MonitorBackend::open(
                        gpu,
                        &monitor,
                        capture_cursor,
                        hide_capture_border,
                        capture_method,
                        target_fps,
                    )?;
                    let win_opts = WgcCaptureOptions {
                        capture_cursor,
                        hide_capture_border,
                        include_secondary_windows: true,
                        target_fps,
                        min_update_interval_100ns: 0,
                    };
                    let window_fallback = WgcCaptureSession::for_window(gpu, hwnd, win_opts).ok();
                    return Ok(Self {
                        label,
                        kind: SourceKind::CroppedMonitorWindow {
                            hwnd,
                            monitor,
                            monitor_session,
                            window_fallback,
                            strict_foreground_gate: false,
                        },
                    });
                }

                if *include_overlays && matches!(strategy, OverlayIncludeStrategy::Auto) {
                    let monitor = find_monitor_for_window(hwnd)?;
                    let monitor_session = MonitorBackend::open(
                        gpu,
                        &monitor,
                        capture_cursor,
                        hide_capture_border,
                        capture_method,
                        target_fps,
                    )?;
                    let win_opts = WgcCaptureOptions {
                        capture_cursor,
                        hide_capture_border,
                        include_secondary_windows: true,
                        target_fps,
                        min_update_interval_100ns: 0,
                    };
                    let window_fallback = WgcCaptureSession::for_window(gpu, hwnd, win_opts).ok();
                    return Ok(Self {
                        label,
                        kind: SourceKind::CroppedMonitorWindow {
                            hwnd,
                            monitor,
                            monitor_session,
                            window_fallback,
                            strict_foreground_gate: true,
                        },
                    });
                }

                // Exclude overlays (default) or SecondaryWindowsOnly mode: zero-starvation WGC window capture.
                let opts = WgcCaptureOptions {
                    capture_cursor,
                    hide_capture_border,
                    include_secondary_windows: *include_overlays,
                    target_fps,
                    min_update_interval_100ns: 0,
                };
                let session = WgcCaptureSession::for_window(gpu, hwnd, opts)?;
                Ok(Self {
                    label,
                    kind: SourceKind::SingleWindow { hwnd, session },
                })
            }
            CaptureSourceSpec::Monitor { monitor, .. } => {
                let session = MonitorBackend::open(
                    gpu,
                    monitor,
                    capture_cursor,
                    hide_capture_border,
                    capture_method,
                    target_fps,
                )?;
                Ok(Self {
                    label,
                    kind: SourceKind::SingleMonitor { session },
                })
            }
            CaptureSourceSpec::AllMonitors { monitors, .. } => {
                if monitors.is_empty() {
                    return Err(anyhow!("No monitors provided for AllMonitors capture"));
                }
                let vbounds = virtual_desktop_bounds(monitors);
                let canvas = MultiMonitorCanvas::new(gpu, vbounds)?;
                let mut sessions = Vec::with_capacity(monitors.len());
                for mon in monitors {
                    let s = MonitorBackend::open(
                        gpu,
                        mon,
                        capture_cursor,
                        hide_capture_border,
                        capture_method,
                        target_fps,
                    )?;
                    sessions.push((mon.clone(), s));
                }
                Ok(Self {
                    label,
                    kind: SourceKind::AllMonitors { sessions, canvas },
                })
            }
        }
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn primary_diagnostics(&self) -> Option<&WgcSessionDiagnostics> {
        match &self.kind {
            SourceKind::SingleWindow { session, .. } => Some(session.diagnostics()),
            SourceKind::SingleMonitor { session } => session.diagnostics(),
            SourceKind::CroppedMonitorWindow {
                monitor_session,
                window_fallback,
                ..
            } => monitor_session
                .diagnostics()
                .or_else(|| window_fallback.as_ref().map(|w| w.diagnostics())),
            SourceKind::AllMonitors { sessions, .. } => {
                sessions.first().and_then(|(_, s)| s.diagnostics())
            }
        }
    }

    pub fn has_real_frame(&self) -> bool {
        match &self.kind {
            SourceKind::SingleWindow { session, .. } => session.has_frame(),
            SourceKind::SingleMonitor { session } => session.has_frame(),
            SourceKind::CroppedMonitorWindow {
                monitor_session,
                window_fallback,
                ..
            } => {
                monitor_session.has_frame()
                    || window_fallback.as_ref().is_some_and(|w| w.has_frame())
            }
            SourceKind::AllMonitors { sessions, .. } => {
                sessions.iter().all(|(_, s)| s.has_frame())
            }
        }
    }

    pub fn is_closed_or_minimized(&self) -> bool {
        match &self.kind {
            SourceKind::SingleWindow { hwnd, session } => {
                session.is_closed() || is_window_minimized(*hwnd)
            }
            SourceKind::CroppedMonitorWindow {
                hwnd,
                monitor_session,
                window_fallback,
                ..
            } => {
                monitor_session.is_closed()
                    || window_fallback.as_ref().is_some_and(|w| w.is_closed())
                    || is_window_minimized(*hwnd)
            }
            SourceKind::SingleMonitor { session } => session.is_closed(),
            SourceKind::AllMonitors { sessions, .. } => sessions.iter().any(|(_, s)| s.is_closed()),
        }
    }

    pub fn sample_frame(
        &self,
        gpu: &GpuContext,
        hw_device: &FfmpegHwDevice,
    ) -> Option<FrameSample> {
        match &self.kind {
            SourceKind::SingleWindow { session, .. } => {
                let frame = session.sample_frame(gpu, hw_device)?;
                let crop = Some(Rect {
                    left: 0,
                    top: 0,
                    right: frame.width as i32,
                    bottom: frame.height as i32,
                });
                Some(FrameSample {
                    texture: frame.texture,
                    crop,
                    frame_seq: frame.seq,
                })
            }
            SourceKind::SingleMonitor { session } => {
                let (texture, w, h, seq) = session.sample_frame(gpu, hw_device)?;
                let crop = Some(Rect {
                    left: 0,
                    top: 0,
                    right: w as i32,
                    bottom: h as i32,
                });
                Some(FrameSample {
                    texture,
                    crop,
                    frame_seq: seq,
                })
            }
            SourceKind::CroppedMonitorWindow {
                hwnd,
                monitor,
                monitor_session,
                window_fallback,
                strict_foreground_gate,
            } => {
                let use_monitor = if *strict_foreground_gate {
                    unsafe { GetForegroundWindow() == *hwnd }
                } else {
                    true
                };
                if use_monitor {
                    if let (Some((texture, _mw, _mh, seq)), Ok(win_rect)) = (
                        monitor_session.sample_frame(gpu, hw_device),
                        get_window_extended_bounds(*hwnd),
                    ) {
                        let clipped = win_rect.intersect(monitor.bounds);
                        if !clipped.is_empty() {
                            let local_crop = Rect {
                                left: clipped.left - monitor.bounds.left,
                                top: clipped.top - monitor.bounds.top,
                                right: clipped.right - monitor.bounds.left,
                                bottom: clipped.bottom - monitor.bounds.top,
                            };
                            return Some(FrameSample {
                                texture,
                                crop: Some(local_crop),
                                frame_seq: seq,
                            });
                        }
                    }
                }
                let wframe = window_fallback.as_ref()?.sample_frame(gpu, hw_device)?;
                let crop = Some(Rect {
                    left: 0,
                    top: 0,
                    right: wframe.width as i32,
                    bottom: wframe.height as i32,
                });
                Some(FrameSample {
                    texture: wframe.texture,
                    crop,
                    frame_seq: wframe.seq,
                })
            }
            SourceKind::AllMonitors { sessions, canvas } => {
                let mut any_frame = false;
                let mut total_seq = 0u64;
                for (mon, sess) in sessions {
                    if let Some((tex, cw, ch, seq)) = sess.sample_frame(gpu, hw_device) {
                        let _lock = hw_device.lock();
                        canvas.blit_monitor(gpu, mon.bounds, &tex, cw, ch);
                        total_seq = total_seq.wrapping_add(seq);
                        any_frame = true;
                    }
                }
                if !any_frame {
                    return None;
                }
                Some(FrameSample {
                    texture: canvas.texture.clone(),
                    crop: None,
                    frame_seq: total_seq,
                })
            }
        }
    }
}
