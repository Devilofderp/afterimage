use crate::d3d11::GpuContext;
use anyhow::{anyhow, Context, Result};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Once};
use std::time::Instant;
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
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_RESOURCE_MISC_SHARED, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGIResource};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};
use windows_core::{factory, IInspectable, Interface};

const WGC_RING_SLOTS: usize = 4;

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
    /// Target recording FPS used to cap redundant WGC DWM delivery callbacks (0 = unthrottled).
    pub target_fps: u32,
}

impl Default for WgcCaptureOptions {
    fn default() -> Self {
        Self {
            capture_cursor: true,
            hide_capture_border: true,
            include_secondary_windows: false,
            target_fps: 60,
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

/// Holds the most recent captured frame in our private 3-slot GPU ring texture
/// so WGC pool buffers are closed and returned to DWM in <0.1 ms with zero starvation.
#[derive(Clone)]
pub struct WgcGpuFrame {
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

struct SendD3dDevice(ID3D11Device);
unsafe impl Send for SendD3dDevice {}

struct SendD3dContext(ID3D11DeviceContext);
unsafe impl Send for SendD3dContext {}

struct RingSlot {
    wgc_tex: ID3D11Texture2D,
    consumer_tex: ID3D11Texture2D,
}

struct PrivateTextureRing {
    width: u32,
    height: u32,
    slots: Vec<RingSlot>,
    next_slot: usize,
}

unsafe impl Send for PrivateTextureRing {}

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

impl PrivateTextureRing {
    fn create(
        wgc_device: &ID3D11Device,
        consumer_device: &ID3D11Device,
        cross_device: bool,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        let w = width.max(2);
        let h = height.max(2);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: if cross_device {
                D3D11_RESOURCE_MISC_SHARED.0 as u32
            } else {
                0
            },
        };
        let mut slots = Vec::with_capacity(WGC_RING_SLOTS);
        for _ in 0..WGC_RING_SLOTS {
            let mut wgc_tex: Option<ID3D11Texture2D> = None;
            unsafe {
                wgc_device
                    .CreateTexture2D(&desc, None, Some(&mut wgc_tex))
                    .context("CreateTexture2D failed for WGC private ring")?;
            }
            let wgc_tex = wgc_tex.ok_or_else(|| anyhow!("CreateTexture2D returned null"))?;
            let consumer_tex = if cross_device {
                let dxgi_res: IDXGIResource = wgc_tex
                    .cast()
                    .context("Failed to cast WGC ring texture to IDXGIResource")?;
                let shared_handle = unsafe {
                    dxgi_res
                        .GetSharedHandle()
                        .context("IDXGIResource::GetSharedHandle failed for WGC ring")?
                };
                let mut opened: Option<ID3D11Texture2D> = None;
                unsafe {
                    consumer_device
                        .OpenSharedResource::<ID3D11Texture2D>(shared_handle, &mut opened)
                        .context("ID3D11Device::OpenSharedResource failed on consumer GPU for WGC")?;
                }
                opened.ok_or_else(|| anyhow!("OpenSharedResource returned null texture for WGC"))?
            } else {
                wgc_tex.clone()
            };
            slots.push(RingSlot {
                wgc_tex,
                consumer_tex,
            });
        }
        Ok(Self {
            width: w,
            height: h,
            slots,
            next_slot: 0,
        })
    }

    fn acquire_next(&mut self) -> (ID3D11Texture2D, ID3D11Texture2D) {
        let slot = &self.slots[self.next_slot];
        self.next_slot = (self.next_slot + 1) % self.slots.len();
        (slot.wgc_tex.clone(), slot.consumer_tex.clone())
    }
}

struct SharedState {
    latest: Mutex<Option<WgcGpuFrame>>,
    pool_size: Mutex<SizeInt32>,
    ring: Mutex<Option<PrivateTextureRing>>,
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

        // Use a dedicated D3D11 device + cross-device shared VRAM ring so high-FPS WGC FrameArrived
        // callbacks (144-240 Hz in games) NEVER lock-contend with VideoProcessorBlt or NVENC on
        // the consumer D3D11 immediate context.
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

        // 4 pool buffers + immediate GPU copy-out & frame.Close() so DWM never starves on 165Hz+ displays.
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
        // Cap WGC callback cadence to 2x recording FPS (e.g., 120 Hz for 60 FPS capture) on Windows 11 24H2+
        // so 240+ FPS games don't queue 4x redundant full-frame VRAM copies while keeping frames <8.3 ms fresh.
        let min_interval_100ns = if opts.target_fps > 0 {
            10_000_000i64 / (opts.target_fps.saturating_mul(2).max(60) as i64)
        } else {
            0
        };
        let _ = session.SetMinUpdateInterval(TimeSpan {
            Duration: min_interval_100ns,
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
            latest: Mutex::new(None),
            pool_size: Mutex::new(size),
            ring: Mutex::new(None),
            frame_seq: AtomicU64::new(0),
            closed: AtomicBool::new(false),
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
                let winrt_dev = winrt_device_clone.as_device();
                let Some(pool) = pool_opt.as_ref() else {
                    return Ok(());
                };
                // Drain to the freshest frame available while immediately closing skipped frames.
                let mut newest: Option<Direct3D11CaptureFrame> = None;
                while let Ok(frame) = pool.TryGetNextFrame() {
                    if let Some(prev) = newest.replace(frame) {
                        let _ = prev.Close();
                    }
                }
                let Some(frame) = newest else {
                    return Ok(());
                };

                let content_size = match frame.ContentSize() {
                    Ok(sz) if sz.Width > 0 && sz.Height > 0 => sz,
                    _ => {
                        let _ = frame.Close();
                        return Ok(());
                    }
                };

                // Copy WGC pool surface into our private 4-slot GPU ring and close `frame` immediately
                // so WGC pool slots are returned to DWM in <0.1 ms with zero lock contention on NVENC.
                let copy_result: Option<(ID3D11Texture2D, u32, u32)> = (|| {
                    let surface = frame.Surface().ok()?;
                    let access = surface.cast::<IDirect3DDxgiInterfaceAccess>().ok()?;
                    let src_tex = unsafe { access.GetInterface::<ID3D11Texture2D>().ok()? };
                    let mut src_desc = D3D11_TEXTURE2D_DESC::default();
                    unsafe { src_tex.GetDesc(&mut src_desc) };
                    let copy_w = (content_size.Width as u32).min(src_desc.Width);
                    let copy_h = (content_size.Height as u32).min(src_desc.Height);
                    if copy_w == 0 || copy_h == 0 {
                        return None;
                    }

                    let (wgc_dst, consumer_dst) = {
                        let mut ring_guard = state_for_frame.ring.lock();
                        let need_alloc = match ring_guard.as_ref() {
                            Some(r) => r.width != copy_w || r.height != copy_h,
                            None => true,
                        };
                        if need_alloc {
                            *ring_guard = PrivateTextureRing::create(
                                &wgc_dev_send.0,
                                &consumer_dev_send.0,
                                cross_device,
                                copy_w,
                                copy_h,
                            )
                            .ok();
                        }
                        ring_guard.as_mut()?.acquire_next()
                    };

                    unsafe {
                        if copy_w == src_desc.Width && copy_h == src_desc.Height {
                            wgc_ctx_send.0.CopyResource(&wgc_dst, &src_tex);
                        } else {
                            let src_box = D3D11_BOX {
                                left: 0,
                                top: 0,
                                front: 0,
                                right: copy_w,
                                bottom: copy_h,
                                back: 1,
                            };
                            wgc_ctx_send.0.CopySubresourceRegion(
                                &wgc_dst,
                                0,
                                0,
                                0,
                                0,
                                &src_tex,
                                0,
                                Some(&src_box),
                            );
                        }
                        if cross_device {
                            // Submit copy on dedicated WGC device before consumer GPU reads shared texture.
                            wgc_ctx_send.0.Flush();
                        }
                    }
                    Some((consumer_dst, copy_w, copy_h))
                })();

                // Always release the WGC pool frame immediately BEFORE checking resize or publishing.
                let _ = frame.Close();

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

                if let Some((texture, w, h)) = copy_result {
                    let seq = state_for_frame.frame_seq.fetch_add(1, Ordering::AcqRel) + 1;
                    let gpu_frame = WgcGpuFrame {
                        texture,
                        content_width: w,
                        content_height: h,
                        seq,
                        arrived_at: Instant::now(),
                    };
                    *state_for_frame.latest.lock() = Some(gpu_frame);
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
        *self.state.ring.lock() = None;
    }
}
