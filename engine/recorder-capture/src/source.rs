use crate::d3d11::{GpuContext, MultiMonitorCanvas};
use crate::wgc::{WgcCaptureOptions, WgcCaptureSession, WgcGpuFrame, WgcSessionDiagnostics};
use anyhow::{anyhow, Context, Result};
use recorder_core::display::virtual_desktop_bounds;
use recorder_core::{
    find_monitor_for_window, get_window_extended_bounds, is_window_minimized, MonitorInfo,
    OverlayIncludeStrategy, Rect,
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
    /// Keeps any WGC capture frame alive for the duration of GPU blitting.
    _keep_alive: Vec<WgcGpuFrame>,
}

enum SourceKind {
    SingleWindow {
        hwnd: HWND,
        session: WgcCaptureSession,
    },
    /// Monitor capture cropped to the target window (catches every visible external overlay).
    /// Also holds a window-capture fallback session so if the window loses foreground in Auto mode,
    /// unrelated covering windows never leak into the recording.
    CroppedMonitorWindow {
        hwnd: HWND,
        monitor: MonitorInfo,
        monitor_session: WgcCaptureSession,
        window_fallback: Option<WgcCaptureSession>,
        strict_foreground_gate: bool,
    },
    SingleMonitor {
        session: WgcCaptureSession,
    },
    AllMonitors {
        sessions: Vec<(MonitorInfo, WgcCaptureSession)>,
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

                if *include_overlays && matches!(strategy, OverlayIncludeStrategy::CroppedMonitorFallback) {
                    let monitor = find_monitor_for_window(hwnd)
                        .context("Failed to locate monitor for window cropped-monitor overlay mode")?;
                    let mon_opts = WgcCaptureOptions {
                        capture_cursor,
                        hide_capture_border,
                        include_secondary_windows: false,
                    };
                    let monitor_session = WgcCaptureSession::for_monitor(gpu, monitor.hmonitor(), mon_opts)?;
                    let win_opts = WgcCaptureOptions {
                        capture_cursor,
                        hide_capture_border,
                        include_secondary_windows: true,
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
                    // Auto mode uses cropped monitor while target window is foreground (catching unowned
                    // top-most overlays like Discord/Game Bar) and falls back to window capture when covered.
                    let monitor = find_monitor_for_window(hwnd)?;
                    let mon_opts = WgcCaptureOptions {
                        capture_cursor,
                        hide_capture_border,
                        include_secondary_windows: false,
                    };
                    let monitor_session = WgcCaptureSession::for_monitor(gpu, monitor.hmonitor(), mon_opts)?;
                    let win_opts = WgcCaptureOptions {
                        capture_cursor,
                        hide_capture_border,
                        include_secondary_windows: true,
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

                // Exclude overlays (default) or SecondaryWindowsOnly mode.
                let opts = WgcCaptureOptions {
                    capture_cursor,
                    hide_capture_border,
                    include_secondary_windows: *include_overlays,
                };
                let session = WgcCaptureSession::for_window(gpu, hwnd, opts)?;
                Ok(Self {
                    label,
                    kind: SourceKind::SingleWindow { hwnd, session },
                })
            }
            CaptureSourceSpec::Monitor { monitor, .. } => {
                let opts = WgcCaptureOptions {
                    capture_cursor,
                    hide_capture_border,
                    include_secondary_windows: false,
                };
                let session = WgcCaptureSession::for_monitor(gpu, monitor.hmonitor(), opts)?;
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
                let opts = WgcCaptureOptions {
                    capture_cursor,
                    hide_capture_border,
                    include_secondary_windows: false,
                };
                let mut sessions = Vec::with_capacity(monitors.len());
                for mon in monitors {
                    let s = WgcCaptureSession::for_monitor(gpu, mon.hmonitor(), opts)?;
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
            SourceKind::SingleWindow { session, .. }
            | SourceKind::SingleMonitor { session } => Some(session.diagnostics()),
            SourceKind::CroppedMonitorWindow { monitor_session, .. } => {
                Some(monitor_session.diagnostics())
            }
            SourceKind::AllMonitors { sessions, .. } => {
                sessions.first().map(|(_, s)| s.diagnostics())
            }
        }
    }

    pub fn has_real_frame(&self) -> bool {
        match &self.kind {
            SourceKind::SingleWindow { session, .. }
            | SourceKind::SingleMonitor { session } => session.has_frame(),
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
            SourceKind::SingleWindow { session, .. }
            | SourceKind::SingleMonitor { session } => {
                let frame = session.latest_frame()?;
                let crop = Some(Rect {
                    left: 0,
                    top: 0,
                    right: frame.content_width as i32,
                    bottom: frame.content_height as i32,
                });
                let texture = frame.texture.clone();
                let seq = frame.seq;
                Some(FrameSample {
                    texture,
                    crop,
                    frame_seq: seq,
                    _keep_alive: vec![frame],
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
                    if let (Some(mframe), Ok(win_rect)) = (
                        monitor_session.latest_frame(),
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
                            let texture = mframe.texture.clone();
                            let seq = mframe.seq;
                            return Some(FrameSample {
                                texture,
                                crop: Some(local_crop),
                                frame_seq: seq,
                                _keep_alive: vec![mframe],
                            });
                        }
                    }
                }
                // Fallback to direct window capture when covered or out of focus.
                let wframe = window_fallback.as_ref()?.latest_frame()?;
                let crop = Some(Rect {
                    left: 0,
                    top: 0,
                    right: wframe.content_width as i32,
                    bottom: wframe.content_height as i32,
                });
                let texture = wframe.texture.clone();
                let seq = wframe.seq;
                Some(FrameSample {
                    texture,
                    crop,
                    frame_seq: seq,
                    _keep_alive: vec![wframe],
                })
            }
            SourceKind::AllMonitors { sessions, canvas } => {
                let mut frames = Vec::with_capacity(sessions.len());
                let mut total_seq = 0u64;
                {
                    let _lock = hw_device.lock();
                    for (mon, sess) in sessions {
                        if let Some(f) = sess.latest_frame() {
                            canvas.blit_monitor(
                                gpu,
                                mon.bounds,
                                &f.texture,
                                f.content_width,
                                f.content_height,
                            );
                            total_seq = total_seq.wrapping_add(f.seq);
                            frames.push(f);
                        }
                    }
                }
                if frames.is_empty() {
                    return None;
                }
                Some(FrameSample {
                    texture: canvas.texture.clone(),
                    crop: None,
                    frame_seq: total_seq,
                    _keep_alive: frames,
                })
            }
        }
    }
}
