use crate::d3d11::GpuContext;
use anyhow::{anyhow, Context, Result};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Instant;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_RESOURCE_MISC_SHARED, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    IDXGIAdapter, IDXGIDevice, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
};
use windows_core::Interface;

const RING_SLOTS: usize = 4;

/// Published GPU frame owned by a private 4-slot cross-device shared VRAM ring buffer
/// (zero CPU copies and zero lock contention with the NVENC / VideoProcessor D3D11 device).
#[derive(Clone)]
pub struct DxgiGpuFrame {
    pub texture: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    pub seq: u64,
    pub arrived_at: Instant,
}

unsafe impl Send for DxgiGpuFrame {}

struct SharedState {
    latest: Mutex<Option<DxgiGpuFrame>>,
    frame_seq: AtomicU64,
    closed: AtomicBool,
}

struct SendD3dDevice(ID3D11Device);
unsafe impl Send for SendD3dDevice {}

struct SendD3dContext(ID3D11DeviceContext);
unsafe impl Send for SendD3dContext {}

struct SendDuplication(IDXGIOutputDuplication);
unsafe impl Send for SendDuplication {}

struct SharedRingSlot {
    dupl_tex: ID3D11Texture2D,
    consumer_tex: ID3D11Texture2D,
}

fn create_dedicated_dupl_device(consumer_device: &ID3D11Device) -> Result<(ID3D11Device, ID3D11DeviceContext, IDXGIAdapter)> {
    let dxgi_device: IDXGIDevice = consumer_device
        .cast()
        .context("Failed to cast consumer ID3D11Device to IDXGIDevice")?;
    let adapter = unsafe {
        dxgi_device
            .GetAdapter()
            .context("IDXGIDevice::GetAdapter failed")?
    };

    let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut dupl_device: Option<ID3D11Device> = None;
    let mut dupl_context: Option<ID3D11DeviceContext> = None;
    unsafe {
        D3D11CreateDevice(
            Some(&adapter),
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE(std::ptr::null_mut()),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut dupl_device),
            None,
            Some(&mut dupl_context),
        )
        .context("Dedicated D3D11CreateDevice for DXGI Desktop Duplication failed")?;
    }
    let dupl_device =
        dupl_device.ok_or_else(|| anyhow!("Dedicated DXGI D3D11 device was null"))?;
    let dupl_context =
        dupl_context.ok_or_else(|| anyhow!("Dedicated DXGI D3D11 context was null"))?;
    if let Ok(dupl_dxgi) = dupl_device.cast::<IDXGIDevice>() {
        unsafe {
            for prio in [7i32, 5, 2] {
                if dupl_dxgi.SetGPUThreadPriority(prio).is_ok() {
                    break;
                }
            }
        }
    }
    Ok((dupl_device, dupl_context, adapter))
}

fn find_dxgi_output1_for_monitor(device: &ID3D11Device, hmonitor: HMONITOR) -> Result<IDXGIOutput1> {
    let dxgi_device: IDXGIDevice = device
        .cast()
        .context("Failed to cast ID3D11Device to IDXGIDevice")?;
    let adapter = unsafe {
        dxgi_device
            .GetAdapter()
            .context("IDXGIDevice::GetAdapter failed")?
    };

    let mut idx = 0u32;
    let mut first_output: Option<IDXGIOutput1> = None;
    loop {
        let output = match unsafe { adapter.EnumOutputs(idx) } {
            Ok(o) => o,
            Err(_) => break,
        };
        if let Ok(desc) = unsafe { output.GetDesc() } {
            if let Ok(out1) = output.cast::<IDXGIOutput1>() {
                if desc.Monitor == hmonitor {
                    return Ok(out1);
                }
                if first_output.is_none() {
                    first_output = Some(out1);
                }
            }
        }
        idx += 1;
    }

    first_output.ok_or_else(|| {
        anyhow!(
            "No DXGI output matching monitor {:?} found on selected GPU adapter",
            hmonitor.0
        )
    })
}

fn create_shared_ring(
    dupl_device: &ID3D11Device,
    consumer_device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<Vec<SharedRingSlot>> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width.max(2),
        Height: height.max(2),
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
        MiscFlags: D3D11_RESOURCE_MISC_SHARED.0 as u32,
    };

    let mut slots = Vec::with_capacity(RING_SLOTS);
    for _ in 0..RING_SLOTS {
        let mut dupl_tex: Option<ID3D11Texture2D> = None;
        unsafe {
            dupl_device
                .CreateTexture2D(&desc, None, Some(&mut dupl_tex))
                .context("CreateTexture2D failed for DXGI shared ring")?;
        }
        let dupl_tex = dupl_tex.ok_or_else(|| anyhow!("CreateTexture2D returned null"))?;
        let dxgi_res: IDXGIResource = dupl_tex
            .cast()
            .context("Failed to cast shared ring texture to IDXGIResource")?;
        let shared_handle = unsafe {
            dxgi_res
                .GetSharedHandle()
                .context("IDXGIResource::GetSharedHandle failed")?
        };
        let mut consumer_tex: Option<ID3D11Texture2D> = None;
        unsafe {
            consumer_device
                .OpenSharedResource::<ID3D11Texture2D>(shared_handle, &mut consumer_tex)
                .context("ID3D11Device::OpenSharedResource failed on consumer GPU")?;
        }
        let consumer_tex =
            consumer_tex.ok_or_else(|| anyhow!("OpenSharedResource returned null texture"))?;
        slots.push(SharedRingSlot {
            dupl_tex,
            consumer_tex,
        });
    }
    Ok(slots)
}

/// Zero-copy GPU Desktop Duplication capture (`IDXGIOutput1::DuplicateOutput`) running on its own
/// dedicated `ID3D11Device` and publishing frames into a 4-slot shared VRAM texture ring so
/// `AcquireNextFrame` never contends with `VideoProcessorBlt` or NVENC.
pub struct DxgiDuplSession {
    state: Arc<SharedState>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl DxgiDuplSession {
    pub fn for_monitor(gpu: &GpuContext, hmonitor: HMONITOR) -> Result<Self> {
        let (dupl_device, dupl_context, _adapter) = create_dedicated_dupl_device(&gpu.device)?;
        let output1 = find_dxgi_output1_for_monitor(&dupl_device, hmonitor)?;
        let initial_dupl = unsafe {
            output1
                .DuplicateOutput(&dupl_device)
                .context("IDXGIOutput1::DuplicateOutput failed")?
        };
        drop(output1);

        let state = Arc::new(SharedState {
            latest: Mutex::new(None),
            frame_seq: AtomicU64::new(0),
            closed: AtomicBool::new(false),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let state_bg = Arc::clone(&state);
        let stop_bg = Arc::clone(&stop);
        let dupl_dev_send = SendD3dDevice(dupl_device);
        let dupl_ctx_send = SendD3dContext(dupl_context);
        let consumer_dev_send = SendD3dDevice(gpu.device.clone());
        let initial_dupl_send = SendDuplication(initial_dupl);
        let hmon_raw = hmonitor.0 as isize;

        let thread = thread::Builder::new()
            .name("dxgi-desktop-dupl".to_string())
            .spawn(move || {
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
                }
                let dupl_device = dupl_dev_send.0;
                let dupl_context = dupl_ctx_send.0;
                let consumer_device = consumer_dev_send.0;
                let mut pending_dupl = Some(initial_dupl_send.0);
                let hmon = HMONITOR(hmon_raw as *mut _);
                let mut ring: Option<(u32, u32, Vec<SharedRingSlot>)> = None;
                let mut ring_idx: usize = 0;

                while !stop_bg.load(Ordering::Acquire) {
                    let dupl: IDXGIOutputDuplication = match pending_dupl.take() {
                        Some(d) => d,
                        None => match find_dxgi_output1_for_monitor(&dupl_device, hmon)
                            .and_then(|o| unsafe {
                                o.DuplicateOutput(&dupl_device)
                                    .context("DuplicateOutput recreate failed")
                            }) {
                            Ok(d) => d,
                            Err(e) => {
                                tracing::debug!("DXGI DuplicateOutput waiting to recover: {}", e);
                                thread::sleep(std::time::Duration::from_millis(50));
                                continue;
                            }
                        },
                    };

                    let mut got_initial = false;
                    while !stop_bg.load(Ordering::Acquire) {
                        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
                        let mut resource: Option<IDXGIResource> = None;
                        let hr = unsafe { dupl.AcquireNextFrame(8, &mut frame_info, &mut resource) };
                        match hr {
                            Ok(()) => {
                                let should_copy = !got_initial
                                    || frame_info.LastPresentTime != 0
                                    || frame_info.AccumulatedFrames > 0
                                    || frame_info.TotalMetadataBufferSize > 0
                                    || frame_info.LastMouseUpdateTime != 0;

                                let mut published: Option<DxgiGpuFrame> = None;
                                if should_copy {
                                    if let Some(res) = resource {
                                        if let Ok(src_tex) = res.cast::<ID3D11Texture2D>() {
                                            let mut desc = D3D11_TEXTURE2D_DESC::default();
                                            unsafe { src_tex.GetDesc(&mut desc) };
                                            if desc.Width > 0 && desc.Height > 0 {
                                                let need_alloc = match &ring {
                                                    Some((w, h, _)) => {
                                                        *w != desc.Width || *h != desc.Height
                                                    }
                                                    None => true,
                                                };
                                                if need_alloc {
                                                    match create_shared_ring(
                                                        &dupl_device,
                                                        &consumer_device,
                                                        desc.Width,
                                                        desc.Height,
                                                    ) {
                                                        Ok(slots) => {
                                                            ring = Some((
                                                                desc.Width,
                                                                desc.Height,
                                                                slots,
                                                            ));
                                                            ring_idx = 0;
                                                        }
                                                        Err(e) => {
                                                            tracing::warn!(
                                                                "DXGI shared ring alloc failed: {}",
                                                                e
                                                            );
                                                        }
                                                    }
                                                }
                                                if let Some((w, h, ref slots)) = ring {
                                                    let slot = &slots[ring_idx];
                                                    ring_idx = (ring_idx + 1) % slots.len();
                                                    unsafe {
                                                        dupl_context
                                                            .CopyResource(&slot.dupl_tex, &src_tex);
                                                        // Submit copy to GPU queue before consumer reads the shared texture.
                                                        dupl_context.Flush();
                                                    }
                                                    let seq = state_bg
                                                        .frame_seq
                                                        .fetch_add(1, Ordering::AcqRel)
                                                        + 1;
                                                    got_initial = true;
                                                    published = Some(DxgiGpuFrame {
                                                        texture: slot.consumer_tex.clone(),
                                                        width: w,
                                                        height: h,
                                                        seq,
                                                        arrived_at: Instant::now(),
                                                    });
                                                }
                                            }
                                        }
                                    }
                                }
                                let _ = unsafe { dupl.ReleaseFrame() };
                                if let Some(frame) = published {
                                    *state_bg.latest.lock() = Some(frame);
                                }
                            }
                            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                                continue;
                            }
                            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                                tracing::debug!(
                                    "DXGI Desktop Duplication access lost (mode switch); recreating"
                                );
                                thread::sleep(std::time::Duration::from_millis(25));
                                break;
                            }
                            Err(e) => {
                                tracing::debug!("DXGI AcquireNextFrame error ({}); recreating", e);
                                thread::sleep(std::time::Duration::from_millis(40));
                                break;
                            }
                        }
                    }
                }
                state_bg.closed.store(true, Ordering::Release);
            })
            .context("Failed to spawn DXGI Desktop Duplication thread")?;

        Ok(Self {
            state,
            stop,
            thread: Some(thread),
        })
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

    pub fn latest_frame(&self) -> Option<DxgiGpuFrame> {
        self.state.latest.lock().clone()
    }
}

impl Drop for DxgiDuplSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        *self.state.latest.lock() = None;
    }
}
