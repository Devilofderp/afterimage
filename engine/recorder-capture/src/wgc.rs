use crate::d3d11::GpuContext;
use crate::shared_ring::{CrossDeviceFrameRing, SampledGpuFrame};
use anyhow::{anyhow, Context, Result};
use parking_lot::Mutex;
use recorder_ffmpeg::FfmpegHwDevice;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Once};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem,
    GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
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
    /// Target recording FPS (metadata; `min_update_interval_100ns` controls WGC callback pacing).
    pub target_fps: u32,
    /// Optional explicit WGC `SetMinUpdateInterval` in 100ns units (`0` = unthrottled, recommended
    /// on 120-240 Hz displays to prevent Nyquist beat-frequency duplicate frames).
    pub min_update_interval_100ns: i64,
}

impl Default for WgcCaptureOptions {
    fn default() -> Self {
        Self {
            capture_cursor: true,
            hide_capture_border: true,
            include_secondary_windows: false,
            target_fps: 60,
            min_update_interval_100ns: 0,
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

/// Captured WGC frame already synchronized into a plain consumer-device D3D11 texture.
pub type WgcGpuFrame = SampledGpuFrame;

struct SendDirect3DDevice(windows::Graphics::DirectX::Direct3D11::IDirect3DDevice);
unsafe impl Send for SendDirect3DDevice {}

impl SendDirect3DDevice {
    fn as_device(&self) -> &windows::Graphics::DirectX::Direct3D11::IDirect3DDevice {
        &self.0
    }
}

struct SendD3dDevice(ID3D11Device);
unsafe impl Send for SendD3dDevice {}

struct SendD3dContext(ID3D11DeviceContext);
unsafe impl Send for SendD3dContext {}

fn create_dedicated_wgc_device(
    consumer_device: &ID3D11Device,
) -> Result<(ID3D11Device, ID3D11DeviceContext, IDirect3DDevice)> {
    let dxgi_device: IDXGIDevice = consumer_device
        .cast()
        .context("Failed to cast consumer ID3D11Device to IDXGIDevice")?;
    let adapter = unsafe {
        dxgi_device
            .GetAdapter()
            .context("IDXGIDevice::GetAdapter failed for WGC")?
    };

    let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut wgc_device: Option<ID3D11Device> = None;
    let mut wgc_context: Option<ID3D11DeviceContext> = None;
    unsafe {
        D3D11CreateDevice(
            Some(&adapter),
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE(std::ptr::null_mut()),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut wgc_device),
            None,
            Some(&mut wgc_context),
        )
        .context("Dedicated D3D11CreateDevice for WGC failed")?;
    }
    let wgc_device = wgc_device.ok_or_else(|| anyhow!("Dedicated WGC D3D11 device was null"))?;
    let wgc_context = wgc_context.ok_or_else(|| anyhow!("Dedicated WGC D3D11 context was null"))?;

    if let Ok(mt) = wgc_context.cast::<ID3D11Multithread>() {
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }
    let wgc_dxgi: IDXGIDevice = wgc_device
        .cast()
        .context("Failed to cast dedicated WGC ID3D11Device to IDXGIDevice")?;
    unsafe {
        let mut granted: Option<i32> = None;
        let mut last_err = None;
        for prio in [7i32, 5, 2] {
            match wgc_dxgi.SetGPUThreadPriority(prio) {
                Ok(()) => {
                    granted = Some(prio);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        match granted {
            Some(p) => tracing::info!("Dedicated WGC D3D11 SetGPUThreadPriority({}) succeeded", p),
            None => tracing::info!(
                "Dedicated WGC D3D11 SetGPUThreadPriority unavailable (non-elevated): {:?}",
                last_err
            ),
        }
    }
    let inspectable = unsafe {
        CreateDirect3D11DeviceFromDXGIDevice(&wgc_dxgi)
            .context("CreateDirect3D11DeviceFromDXGIDevice failed for WGC")?
    };
    let winrt_device: IDirect3DDevice = inspectable
        .cast()
        .context("Failed to cast dedicated WGC WinRT device to IDirect3DDevice")?;
    Ok((wgc_device, wgc_context, winrt_device))
}

struct SharedState {
    /// Serializes concurrent WinRT `CreateFreeThreaded` `FrameArrived` callbacks so an older
    /// preempted callback can NEVER race with or overwrite a newer frame (`A -> B -> A`).
    callback_lock: Mutex<()>,
    /// Strictly monotonic `Direct3D11CaptureFrame::SystemRelativeTime()` in 100ns ticks.
    last_rel_time_100ns: AtomicI64,
    pool_size: Mutex<SizeInt32>,
    ring: CrossDeviceFrameRing,
    closed: AtomicBool,
    dropped_non_monotonic: AtomicI64,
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
    pub fn for_window(gpu: &GpuContext, hwnd: HWND, opts: WgcCaptureOptions) -> Result<Self> {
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
                .with_context(|| {
                    format!("WGC CreateForMonitor failed for HMONITOR {:?}", hmonitor.0)
                })?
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

        // Dedicated D3D11 device + 8-slot `IDXGIKeyedMutex` cross-device ring:
        // zero lock contention with consumer/encoder D3D11 contexts AND 100% WDDM hardware-fenced
        // GPU execution ordering so consumer can NEVER read stale or partially-copied slots.
        let (wgc_device, wgc_context, wgc_winrt_device, cross_device) =
            match create_dedicated_wgc_device(&gpu.device) {
                Ok((d, c, w)) => (d, c, w, true),
                Err(e) => {
                    tracing::debug!(
                        "Dedicated WGC D3D11 device unavailable ({}); sharing consumer GPU context",
                        e
                    );
                    (
                        gpu.device.clone(),
                        gpu.context.clone(),
                        gpu.winrt_device.clone(),
                        false,
                    )
                }
            };

        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &wgc_winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            4,
            size,
        )
        .context("Direct3D11CaptureFramePool::CreateFreeThreaded failed")?;

        let session = frame_pool
            .CreateCaptureSession(&item)
            .context("Direct3D11CaptureFramePool::CreateCaptureSession failed")?;

        let _ = session.SetIsCursorCaptureEnabled(opts.capture_cursor);
        // Default `0` (unthrottled) avoids Nyquist beat-frequency aliasing on 144-240 Hz monitors
        // where an 8.33 ms cap rejects every other 6.1 ms (164 Hz) refresh and causes duplicate frames.
        let _ = session.SetMinUpdateInterval(TimeSpan {
            Duration: opts.min_update_interval_100ns.max(0),
        });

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
            callback_lock: Mutex::new(()),
            last_rel_time_100ns: AtomicI64::new(i64::MIN),
            pool_size: Mutex::new(size),
            ring: CrossDeviceFrameRing::new(cross_device),
            closed: AtomicBool::new(false),
            dropped_non_monotonic: AtomicI64::new(0),
        });

        let winrt_device_clone = SendDirect3DDevice(wgc_winrt_device);
        let wgc_dev_send = SendD3dDevice(wgc_device);
        let wgc_ctx_send = SendD3dContext(wgc_context);
        let consumer_dev_send = SendD3dDevice(gpu.device.clone());
        let state_for_frame = Arc::clone(&state);
        let frame_arrived_token = frame_pool
            .FrameArrived(&TypedEventHandler::<
                Direct3D11CaptureFramePool,
                IInspectable,
            >::new(move |pool_opt, _| {
                // Serialize all WinRT threadpool callbacks so frame timestamps and ring updates
                // execute strictly in-order with zero race conditions.
                let _cb_guard = state_for_frame.callback_lock.lock();
                if state_for_frame.closed.load(Ordering::Acquire) {
                    return Ok(());
                }
                let winrt_dev = winrt_device_clone.as_device();
                let Some(pool) = pool_opt.as_ref() else {
                    return Ok(());
                };

                // Drain the pool to the frame with the highest SystemRelativeTime, closing older
                // frames immediately so DWM never runs out of pool slots.
                let mut newest: Option<(Direct3D11CaptureFrame, i64)> = None;
                while let Ok(frame) = pool.TryGetNextFrame() {
                    let rel_time = frame
                        .SystemRelativeTime()
                        .map(|ts| ts.Duration)
                        .unwrap_or(i64::MIN);
                    match newest {
                        Some((_, best_ts)) if rel_time != i64::MIN && best_ts != i64::MIN && rel_time < best_ts => {
                            state_for_frame
                                .dropped_non_monotonic
                                .fetch_add(1, Ordering::Relaxed);
                            let _ = frame.Close();
                        }
                        _ => {
                            if let Some((prev, _)) = newest.replace((frame, rel_time)) {
                                let _ = prev.Close();
                            }
                        }
                    }
                }
                let Some((frame, rel_time)) = newest else {
                    return Ok(());
                };

                // Enforce strict SystemRelativeTime monotonicity across callbacks.
                let prev_rel = state_for_frame.last_rel_time_100ns.load(Ordering::Acquire);
                if rel_time != i64::MIN && prev_rel != i64::MIN && rel_time <= prev_rel {
                    state_for_frame
                        .dropped_non_monotonic
                        .fetch_add(1, Ordering::Relaxed);
                    let _ = frame.Close();
                    return Ok(());
                }

                let content_size = match frame.ContentSize() {
                    Ok(sz) if sz.Width > 0 && sz.Height > 0 => sz,
                    _ => {
                        let _ = frame.Close();
                        return Ok(());
                    }
                };

                let published_seq = (|| {
                    let surface = frame.Surface().ok()?;
                    let access = surface.cast::<IDirect3DDxgiInterfaceAccess>().ok()?;
                    let src_tex = unsafe { access.GetInterface::<ID3D11Texture2D>().ok()? };
                    state_for_frame.ring.publish_from_source(
                        &wgc_dev_send.0,
                        &wgc_ctx_send.0,
                        &consumer_dev_send.0,
                        &src_tex,
                        content_size.Width as u32,
                        content_size.Height as u32,
                    )
                })();

                // Always release the WGC pool frame immediately BEFORE checking resize.
                let _ = frame.Close();

                if published_seq.is_some() && rel_time != i64::MIN {
                    state_for_frame
                        .last_rel_time_100ns
                        .store(rel_time, Ordering::Release);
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
                        4,
                        content_size,
                    );
                }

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
        self.state.ring.has_frame()
    }

    pub fn frame_count(&self) -> u64 {
        self.state.ring.frame_count()
    }

    pub fn dropped_non_monotonic_count(&self) -> i64 {
        self.state.dropped_non_monotonic.load(Ordering::Relaxed)
    }

    pub fn is_closed(&self) -> bool {
        self.state.closed.load(Ordering::Acquire)
    }

    /// Samples the latest synchronized WGC frame into a plain consumer-device D3D11 texture.
    pub fn sample_frame(
        &self,
        gpu: &GpuContext,
        hw_device: &FfmpegHwDevice,
    ) -> Option<WgcGpuFrame> {
        self.state.ring.sample_latest(gpu, hw_device)
    }
}

impl Drop for WgcCaptureSession {
    fn drop(&mut self) {
        self.state.closed.store(true, Ordering::Release);
        let _ = self.frame_pool.RemoveFrameArrived(self.frame_arrived_token);
        let _ = self.item.RemoveClosed(self.closed_token);
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
        // Wait for any in-flight WinRT threadpool callback to exit before tearing down the ring.
        let _cb_guard = self.state.callback_lock.lock();
        self.state.ring.clear();
    }
}
