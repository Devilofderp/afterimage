use crate::d3d11::GpuContext;
use anyhow::{anyhow, Context, Result};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Once};
use std::time::Instant;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem,
    GraphicsCaptureSession,
};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};
use windows_core::{factory, IInspectable, Interface};

static WINRT_INIT: Once = Once::new();

pub fn ensure_winrt_initialized() {
    WINRT_INIT.call_once(|| unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    });
}

#[derive(Debug, Clone, Copy)]
pub struct WgcCaptureOptions {
    pub capture_cursor: bool,
    pub hide_capture_border: bool,
    pub include_secondary_windows: bool,
}

impl Default for WgcCaptureOptions {
    fn default() -> Self {
        Self {
            capture_cursor: true,
            hide_capture_border: true,
            include_secondary_windows: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WgcSessionDiagnostics {
    pub item_display_name: String,
    pub initial_width: i32,
    pub initial_height: i32,
    pub is_border_required_requested: bool,
    pub is_border_required_set_ok: bool,
    pub is_border_required_readback: Option<bool>,
    pub is_border_required_error: Option<String>,
    pub include_secondary_windows_requested: bool,
    pub include_secondary_windows_set_ok: bool,
    pub include_secondary_windows_readback: Option<bool>,
    pub include_secondary_windows_error: Option<String>,
}

/// Holds the most recent WGC frame on the GPU until the 60 FPS pipeline consumes it.
#[derive(Clone)]
pub struct WgcGpuFrame {
    /// Kept alive so the underlying pool texture remains valid while scaled.
    _frame: Direct3D11CaptureFrame,
    pub texture: ID3D11Texture2D,
    pub content_width: u32,
    pub content_height: u32,
    pub seq: u64,
    pub arrived_at: Instant,
}

// Safe because WinRT is initialized with RO_INIT_MULTITHREADED and our D3D11 device has
// ID3D11Multithread::SetMultithreadProtected(true).
unsafe impl Send for WgcGpuFrame {}

struct SendDirect3DDevice(windows::Graphics::DirectX::Direct3D11::IDirect3DDevice);
unsafe impl Send for SendDirect3DDevice {}

impl SendDirect3DDevice {
    fn as_device(&self) -> &windows::Graphics::DirectX::Direct3D11::IDirect3DDevice {
        &self.0
    }
}

struct SharedState {
    latest: Mutex<Option<WgcGpuFrame>>,
    pool_size: Mutex<SizeInt32>,
    frame_seq: AtomicU64,
    closed: AtomicBool,
}

pub struct WgcCaptureSession {
    item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    frame_arrived_token: i64,
    closed_token: i64,
    state: Arc<SharedState>,
    diagnostics: WgcSessionDiagnostics,
}

impl WgcCaptureSession {
    pub fn for_window(
        gpu: &GpuContext,
        hwnd: HWND,
        opts: WgcCaptureOptions,
    ) -> Result<Self> {
        ensure_winrt_initialized();
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .context("Failed to acquire IGraphicsCaptureItemInterop factory")?;
        let item: GraphicsCaptureItem = unsafe {
            interop
                .CreateForWindow(hwnd)
                .with_context(|| format!("WGC CreateForWindow failed for HWND {:?}", hwnd.0))?
        };
        Self::from_item(gpu, item, opts)
    }

    pub fn for_monitor(
        gpu: &GpuContext,
        hmonitor: HMONITOR,
        opts: WgcCaptureOptions,
    ) -> Result<Self> {
        ensure_winrt_initialized();
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .context("Failed to acquire IGraphicsCaptureItemInterop factory")?;
        let item: GraphicsCaptureItem = unsafe {
            interop
                .CreateForMonitor(hmonitor)
                .with_context(|| format!("WGC CreateForMonitor failed for HMONITOR {:?}", hmonitor.0))?
        };
        Self::from_item(gpu, item, opts)
    }

    fn from_item(
        gpu: &GpuContext,
        item: GraphicsCaptureItem,
        opts: WgcCaptureOptions,
    ) -> Result<Self> {
        let size = item.Size().context("GraphicsCaptureItem::Size failed")?;
        if size.Width <= 0 || size.Height <= 0 {
            return Err(anyhow!(
                "Capture target has invalid size {}x{} (window may be minimized)",
                size.Width,
                size.Height
            ));
        }

        let display_name = item
            .DisplayName()
            .map(|s| s.to_string_lossy())
            .unwrap_or_default();

        // 3 pool buffers: 1 being read by VideoProcessorBlt, 1 latest arrived, 1 free for DWM delivery.
        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &gpu.winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            3,
            size,
        )
        .context("Direct3D11CaptureFramePool::CreateFreeThreaded failed")?;

        let session = frame_pool
            .CreateCaptureSession(&item)
            .context("Direct3D11CaptureFramePool::CreateCaptureSession failed")?;

        let _ = session.SetIsCursorCaptureEnabled(opts.capture_cursor);

        let border_req = !opts.hide_capture_border;
        let (border_ok, border_readback, border_err) = match session.SetIsBorderRequired(border_req)
        {
            Ok(()) => (true, session.IsBorderRequired().ok(), None),
            Err(e) => (false, session.IsBorderRequired().ok(), Some(e.to_string())),
        };

        let (sec_ok, sec_readback, sec_err) =
            match session.SetIncludeSecondaryWindows(opts.include_secondary_windows) {
                Ok(()) => (true, session.IncludeSecondaryWindows().ok(), None),
                Err(e) => (
                    false,
                    session.IncludeSecondaryWindows().ok(),
                    Some(e.to_string()),
                ),
            };

        let diagnostics = WgcSessionDiagnostics {
            item_display_name: display_name,
            initial_width: size.Width,
            initial_height: size.Height,
            is_border_required_requested: border_req,
            is_border_required_set_ok: border_ok,
            is_border_required_readback: border_readback,
            is_border_required_error: border_err,
            include_secondary_windows_requested: opts.include_secondary_windows,
            include_secondary_windows_set_ok: sec_ok,
            include_secondary_windows_readback: sec_readback,
            include_secondary_windows_error: sec_err,
        };

        let state = Arc::new(SharedState {
            latest: Mutex::new(None),
            pool_size: Mutex::new(size),
            frame_seq: AtomicU64::new(0),
            closed: AtomicBool::new(false),
        });

        let winrt_device_clone = SendDirect3DDevice(gpu.winrt_device.clone());
        let state_for_frame = Arc::clone(&state);
        let frame_arrived_token = frame_pool
            .FrameArrived(&TypedEventHandler::<
                Direct3D11CaptureFramePool,
                IInspectable,
            >::new(move |pool_opt, _| {
                let winrt_dev = winrt_device_clone.as_device();
                let Some(pool) = pool_opt.as_ref() else {
                    return Ok(());
                };
                // Drain to the freshest frame available in the pool so latency stays minimal.
                let mut newest: Option<Direct3D11CaptureFrame> = None;
                while let Ok(frame) = pool.TryGetNextFrame() {
                    newest = Some(frame);
                }
                let Some(frame) = newest else {
                    return Ok(());
                };

                let Ok(content_size) = frame.ContentSize() else {
                    return Ok(());
                };
                if content_size.Width <= 0 || content_size.Height <= 0 {
                    return Ok(());
                }

                // Handle dynamic window resize by recreating the frame pool.
                let needs_recreate = {
                    let mut current = state_for_frame.pool_size.lock();
                    if current.Width != content_size.Width || current.Height != content_size.Height
                    {
                        *current = content_size;
                        true
                    } else {
                        false
                    }
                };
                if needs_recreate {
                    let _ = pool.Recreate(
                        winrt_dev,
                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                        3,
                        content_size,
                    );
                }

                let Ok(surface) = frame.Surface() else {
                    return Ok(());
                };
                let Ok(access) = surface.cast::<IDirect3DDxgiInterfaceAccess>() else {
                    return Ok(());
                };
                let Ok(texture) = (unsafe { access.GetInterface::<ID3D11Texture2D>() }) else {
                    return Ok(());
                };

                let seq = state_for_frame.frame_seq.fetch_add(1, Ordering::AcqRel) + 1;
                let gpu_frame = WgcGpuFrame {
                    _frame: frame,
                    texture,
                    content_width: content_size.Width as u32,
                    content_height: content_size.Height as u32,
                    seq,
                    arrived_at: Instant::now(),
                };
                *state_for_frame.latest.lock() = Some(gpu_frame);
                Ok(())
            }))
            .context("Failed to register WGC FrameArrived handler")?;

        let state_for_closed = Arc::clone(&state);
        let closed_token = item
            .Closed(&TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(
                move |_, _| {
                    state_for_closed.closed.store(true, Ordering::Release);
                    Ok(())
                },
            ))
            .context("Failed to register WGC Closed handler")?;

        session
            .StartCapture()
            .context("GraphicsCaptureSession::StartCapture failed")?;

        Ok(Self {
            item,
            frame_pool,
            session,
            frame_arrived_token,
            closed_token,
            state,
            diagnostics,
        })
    }

    pub fn diagnostics(&self) -> &WgcSessionDiagnostics {
        &self.diagnostics
    }

    pub fn has_frame(&self) -> bool {
        self.state.frame_seq.load(Ordering::Acquire) > 0
    }

    pub fn frame_count(&self) -> u64 {
        self.state.frame_seq.load(Ordering::Acquire)
    }

    pub fn is_closed(&self) -> bool {
        self.state.closed.load(Ordering::Acquire)
    }

    pub fn latest_frame(&self) -> Option<WgcGpuFrame> {
        self.state.latest.lock().clone()
    }
}

impl Drop for WgcCaptureSession {
    fn drop(&mut self) {
        let _ = self.frame_pool.RemoveFrameArrived(self.frame_arrived_token);
        let _ = self.item.RemoveClosed(self.closed_token);
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
        *self.state.latest.lock() = None;
    }
}
