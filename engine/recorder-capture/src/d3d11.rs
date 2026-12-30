use anyhow::{anyhow, Context, Result};
use recorder_core::{GpuAdapterInfo, Rect};
use recorder_ffmpeg::FfmpegHwDevice;
use std::collections::HashMap;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_RGBA, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2DARRAY,
    D3D11_TEX2D_ARRAY_VPOV, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1,
    DXGI_ADAPTER_FLAG_SOFTWARE,
};
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice;
use windows_core::Interface;

/// Enumerates all hardware DXGI GPU adapters on the machine (excluding WARP/software adapters).
pub fn enumerate_gpu_adapters() -> Vec<GpuAdapterInfo> {
    let mut out = Vec::new();
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return out;
    };
    let mut idx = 0u32;
    loop {
        let adapter: IDXGIAdapter1 = match unsafe { factory.EnumAdapters1(idx) } {
            Ok(a) => a,
            Err(_) => break,
        };
        idx += 1;
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        if (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0 {
            continue;
        }
        let nul = desc
            .Description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.Description.len());
        let name = String::from_utf16_lossy(&desc.Description[..nul])
            .trim()
            .to_string();
        if !name.is_empty() {
            out.push(GpuAdapterInfo {
                name,
                vendor_id: desc.VendorId,
                device_id: desc.DeviceId,
                dedicated_vram_mb: (desc.DedicatedVideoMemory as u64) / (1024 * 1024),
            });
        }
    }
    out
}

fn find_adapter_by_name(name: &str) -> Option<IDXGIAdapter> {
    let target = name.trim();
    if target.is_empty() {
        return None;
    }
    let factory = unsafe { CreateDXGIFactory1::<IDXGIFactory1>().ok()? };
    let mut idx = 0u32;
    loop {
        let adapter1: IDXGIAdapter1 = unsafe { factory.EnumAdapters1(idx).ok()? };
        idx += 1;
        if let Ok(desc) = unsafe { adapter1.GetDesc1() } {
            if (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0 {
                continue;
            }
            let nul = desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len());
            let found = String::from_utf16_lossy(&desc.Description[..nul]);
            if found.trim().eq_ignore_ascii_case(target) {
                return adapter1.cast::<IDXGIAdapter>().ok();
            }
        }
    }
}

/// Shared GPU context holding the single D3D11 device used across WGC, VideoProcessor scaling, and NVENC.
pub struct GpuContext {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub video_device: ID3D11VideoDevice,
    pub video_context: ID3D11VideoContext,
    pub video_context1: Option<ID3D11VideoContext1>,
    pub winrt_device: IDirect3DDevice,
    pub adapter_name: String,
    pub dedicated_vram_mb: u64,
}

impl GpuContext {
    pub fn new() -> Result<Self> {
        Self::new_for_adapter(None)
    }

    pub fn new_for_adapter(preferred_adapter_name: Option<&str>) -> Result<Self> {
        let chosen_adapter = preferred_adapter_name.and_then(find_adapter_by_name);
        Self::new_on_dxgi_adapter(chosen_adapter.as_ref())
    }

    /// Creates a separate independent `ID3D11Device` on the exact same GPU adapter as `self`
    /// so dedicated capture/encoder stages never contend on `ID3D11Multithread` locks.
    pub fn new_sibling_on_same_adapter(&self) -> Result<Self> {
        let dxgi_device: IDXGIDevice = self
            .device
            .cast()
            .context("Failed to cast ID3D11Device to IDXGIDevice")?;
        let adapter = unsafe {
            dxgi_device
                .GetAdapter()
                .context("IDXGIDevice::GetAdapter failed for sibling device")?
        };
        Self::new_on_dxgi_adapter(Some(&adapter))
    }

    fn new_on_dxgi_adapter(chosen_adapter: Option<&IDXGIAdapter>) -> Result<Self> {
        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;

        let driver_type = if chosen_adapter.is_some() {
            D3D_DRIVER_TYPE_UNKNOWN
        } else {
            D3D_DRIVER_TYPE_HARDWARE
        };

        unsafe {
            D3D11CreateDevice(
                chosen_adapter,
                driver_type,
                windows::Win32::Foundation::HMODULE(std::ptr::null_mut()),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("D3D11CreateDevice failed")?;
        }

        let device = device.ok_or_else(|| anyhow!("D3D11CreateDevice returned null device"))?;
        let context = context.ok_or_else(|| anyhow!("D3D11CreateDevice returned null context"))?;

        // Enable D3D11 multithread protection because WGC callbacks, scaling, and FFmpeg NVENC share the device.
        if let Ok(mt) = context.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }

        let video_device: ID3D11VideoDevice = device
            .cast()
            .context("GPU device does not expose ID3D11VideoDevice")?;
        let video_context: ID3D11VideoContext = context
            .cast()
            .context("GPU context does not expose ID3D11VideoContext")?;
        let video_context1: Option<ID3D11VideoContext1> = context.cast().ok();

        let dxgi_device: IDXGIDevice = device
            .cast()
            .context("Failed to cast ID3D11Device to IDXGIDevice")?;
        // Elevate WDDM GPU scheduling priority so lightweight capture/scaling work is not
        // queued behind a 99%-saturated 3D game frame queue.
        unsafe {
            let mut granted: Option<i32> = None;
            let mut last_err = None;
            for prio in [7i32, 5, 2] {
                match dxgi_device.SetGPUThreadPriority(prio) {
                    Ok(()) => {
                        granted = Some(prio);
                        break;
                    }
                    Err(e) => last_err = Some(e),
                }
            }
            match granted {
                Some(p) => tracing::info!("Consumer D3D11 SetGPUThreadPriority({}) succeeded", p),
                None => tracing::info!(
                    "Consumer D3D11 SetGPUThreadPriority unavailable (non-elevated): {:?}",
                    last_err
                ),
            }
        }
        let inspectable = unsafe {
            CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)
                .context("CreateDirect3D11DeviceFromDXGIDevice failed")?
        };
        let winrt_device: IDirect3DDevice = inspectable
            .cast()
            .context("Failed to cast WinRT D3D11 device to IDirect3DDevice")?;

        let (adapter_name, dedicated_vram_mb) = unsafe {
            if let Ok(adapter) = dxgi_device.GetAdapter() {
                if let Ok(desc) = adapter.GetDesc() {
                    let nul = desc
                        .Description
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(desc.Description.len());
                    let name = String::from_utf16_lossy(&desc.Description[..nul]);
                    (name, (desc.DedicatedVideoMemory as u64) / (1024 * 1024))
                } else {
                    ("Unknown GPU".to_string(), 0)
                }
            } else {
                ("Unknown GPU".to_string(), 0)
            }
        };

        Ok(Self {
            device,
            context,
            video_device,
            video_context,
            video_context1,
            winrt_device,
            adapter_name,
            dedicated_vram_mb,
        })
    }
}

/// Computes an aspect-preserving letterbox/pillarbox rect inside `dst_w x dst_h`,
/// even-aligned for clean NV12 4:2:0 chroma boundaries. Never stretches the image.
pub fn compute_letterbox_rect(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Rect {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return Rect {
            left: 0,
            top: 0,
            right: dst_w as i32,
            bottom: dst_h as i32,
        };
    }

    let lhs = (src_w as u64) * (dst_h as u64);
    let rhs = (dst_w as u64) * (src_h as u64);
    if lhs == rhs {
        return Rect {
            left: 0,
            top: 0,
            right: dst_w as i32,
            bottom: dst_h as i32,
        };
    }

    if lhs > rhs {
        // Source is wider than destination -> letterbox (top/bottom black bars)
        let mut h = ((dst_w as u64 * src_h as u64 + (src_w as u64 / 2)) / src_w as u64) as u32;
        h = (h & !1).clamp(2, dst_h);
        let top = ((dst_h - h) / 2) & !1;
        Rect {
            left: 0,
            top: top as i32,
            right: dst_w as i32,
            bottom: (top + h).min(dst_h) as i32,
        }
    } else {
        // Source is taller than destination -> pillarbox (left/right black bars)
        let mut w = ((dst_h as u64 * src_w as u64 + (src_h as u64 / 2)) / src_h as u64) as u32;
        w = (w & !1).clamp(2, dst_w);
        let left = ((dst_w - w) / 2) & !1;
        Rect {
            left: left as i32,
            top: 0,
            right: (left + w).min(dst_w) as i32,
            bottom: dst_h as i32,
        }
    }
}

/// Hardware GPU scaler + BT.709 BGRA->NV12 converter built on D3D11 VideoProcessor.
pub struct GpuScaler {
    out_width: u32,
    out_height: u32,
    fps: u32,
    cached_in_dims: (u32, u32),
    enumerator: Option<ID3D11VideoProcessorEnumerator>,
    processor: Option<ID3D11VideoProcessor>,
    input_view_cache: HashMap<usize, (ID3D11Texture2D, ID3D11VideoProcessorInputView)>,
    output_view_cache: HashMap<(usize, u32), (ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    bgra_cached_in_dims: (u32, u32),
    bgra_enumerator: Option<ID3D11VideoProcessorEnumerator>,
    bgra_processor: Option<ID3D11VideoProcessor>,
    fallback_copy_tex: Option<(u32, u32, ID3D11Texture2D)>,
}

impl GpuScaler {
    pub fn new(out_width: u32, out_height: u32, fps: u32) -> Self {
        Self {
            out_width,
            out_height,
            fps,
            cached_in_dims: (0, 0),
            enumerator: None,
            processor: None,
            input_view_cache: HashMap::new(),
            output_view_cache: HashMap::new(),
            bgra_cached_in_dims: (0, 0),
            bgra_enumerator: None,
            bgra_processor: None,
            fallback_copy_tex: None,
        }
    }

    /// Releases cached input views (called when hot-swapping capture sources so old ring textures drop promptly).
    pub fn clear_input_view_cache(&mut self) {
        self.input_view_cache.clear();
    }

    fn ensure_processor(&mut self, gpu: &GpuContext, in_w: u32, in_h: u32) -> Result<()> {
        if self.processor.is_some() && self.cached_in_dims == (in_w, in_h) {
            return Ok(());
        }

        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: windows::Win32::Graphics::Dxgi::Common::DXGI_RATIONAL {
                Numerator: self.fps,
                Denominator: 1,
            },
            InputWidth: in_w.max(2),
            InputHeight: in_h.max(2),
            OutputFrameRate: windows::Win32::Graphics::Dxgi::Common::DXGI_RATIONAL {
                Numerator: self.fps,
                Denominator: 1,
            },
            OutputWidth: self.out_width,
            OutputHeight: self.out_height,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };

        let enumerator = unsafe {
            gpu.video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .context("CreateVideoProcessorEnumerator failed")?
        };
        let processor = unsafe {
            gpu.video_device
                .CreateVideoProcessor(&enumerator, 0)
                .context("CreateVideoProcessor failed")?
        };

        unsafe {
            // Configure BT.709 RGB full-range input -> BT.709 YCbCr studio-range NV12 output.
            if let Some(vc1) = &gpu.video_context1 {
                vc1.VideoProcessorSetStreamColorSpace1(
                    &processor,
                    0,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
                vc1.VideoProcessorSetOutputColorSpace1(
                    &processor,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                );
            } else {
                let mut in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE::default();
                in_cs._bitfield = 0; // full-range RGB
                gpu.video_context
                    .VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);
                let mut out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE::default();
                // Nominal_Range = 1 (16-235), YCbCr_Matrix = 1 (BT.709)
                out_cs._bitfield = (1 << 2) | (1 << 4);
                gpu.video_context
                    .VideoProcessorSetOutputColorSpace(&processor, &out_cs);
            }

            // Fill letterbox / pillarbox margins with pure black.
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    RGBA: D3D11_VIDEO_COLOR_RGBA {
                        R: 0.0,
                        G: 0.0,
                        B: 0.0,
                        A: 1.0,
                    },
                },
            };
            gpu.video_context
                .VideoProcessorSetOutputBackgroundColor(&processor, false, &black);
            // Disable automatic stream filtering/processing enhancements that distort desktop/UI text.
            gpu.video_context
                .VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
        }

        self.cached_in_dims = (in_w, in_h);
        self.input_view_cache.clear();
        self.output_view_cache.clear();
        self.enumerator = Some(enumerator);
        self.processor = Some(processor);
        Ok(())
    }

    fn ensure_bgra_processor(&mut self, gpu: &GpuContext, in_w: u32, in_h: u32) -> Result<()> {
        if self.bgra_processor.is_some() && self.bgra_cached_in_dims == (in_w, in_h) {
            return Ok(());
        }
        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: windows::Win32::Graphics::Dxgi::Common::DXGI_RATIONAL {
                Numerator: self.fps,
                Denominator: 1,
            },
            InputWidth: in_w.max(2),
            InputHeight: in_h.max(2),
            OutputFrameRate: windows::Win32::Graphics::Dxgi::Common::DXGI_RATIONAL {
                Numerator: self.fps,
                Denominator: 1,
            },
            OutputWidth: self.out_width,
            OutputHeight: self.out_height,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let enumerator = unsafe {
            gpu.video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .context("CreateVideoProcessorEnumerator(BGRA) failed")?
        };
        let processor = unsafe {
            gpu.video_device
                .CreateVideoProcessor(&enumerator, 0)
                .context("CreateVideoProcessor(BGRA) failed")?
        };
        unsafe {
            if let Some(vc1) = &gpu.video_context1 {
                vc1.VideoProcessorSetStreamColorSpace1(
                    &processor,
                    0,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
                vc1.VideoProcessorSetOutputColorSpace1(
                    &processor,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
            }
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    RGBA: D3D11_VIDEO_COLOR_RGBA {
                        R: 0.0,
                        G: 0.0,
                        B: 0.0,
                        A: 1.0,
                    },
                },
            };
            gpu.video_context
                .VideoProcessorSetOutputBackgroundColor(&processor, false, &black);
            gpu.video_context
                .VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
        }
        self.bgra_cached_in_dims = (in_w, in_h);
        self.bgra_enumerator = Some(enumerator);
        self.bgra_processor = Some(processor);
        Ok(())
    }

    /// Zero-copy GPU scale + crop + aspect-preserving letterbox into a full-range BGRA render target
    /// (used right before alpha-blending the keyboard overlay quad).
    pub fn scale_to_bgra(
        &mut self,
        gpu: &GpuContext,
        src_tex: &ID3D11Texture2D,
        src_crop: Option<Rect>,
        dst_bgra_tex: &ID3D11Texture2D,
    ) -> Result<()> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            src_tex.GetDesc(&mut src_desc);
        }
        let tex_w = src_desc.Width;
        let tex_h = src_desc.Height;
        if tex_w == 0 || tex_h == 0 {
            return Err(anyhow!("Source texture has zero dimensions"));
        }
        let crop = match src_crop {
            Some(c) => Rect {
                left: c.left.clamp(0, tex_w as i32 - 1),
                top: c.top.clamp(0, tex_h as i32 - 1),
                right: c.right.clamp(1, tex_w as i32),
                bottom: c.bottom.clamp(1, tex_h as i32),
            },
            None => Rect {
                left: 0,
                top: 0,
                right: tex_w as i32,
                bottom: tex_h as i32,
            },
        };
        if crop.is_empty() {
            return Err(anyhow!("Computed crop rectangle is empty"));
        }
        let dst_rect = compute_letterbox_rect(
            crop.width() as u32,
            crop.height() as u32,
            self.out_width,
            self.out_height,
        );

        self.ensure_bgra_processor(gpu, tex_w, tex_h)?;
        let enumerator = self.bgra_enumerator.as_ref().unwrap().clone();
        let processor = self.bgra_processor.as_ref().unwrap().clone();

        let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut in_view: Option<ID3D11VideoProcessorInputView> = None;
        let direct_res = unsafe {
            gpu.video_device.CreateVideoProcessorInputView(
                src_tex,
                &enumerator,
                &in_view_desc,
                Some(&mut in_view),
            )
        };
        if direct_res.is_err() || in_view.is_none() {
            let copy_tex = self.get_or_create_fallback_copy(gpu, tex_w, tex_h)?;
            unsafe {
                gpu.context.CopyResource(&copy_tex, src_tex);
                gpu.video_device
                    .CreateVideoProcessorInputView(
                        &copy_tex,
                        &enumerator,
                        &in_view_desc,
                        Some(&mut in_view),
                    )
                    .context("CreateVideoProcessorInputView(BGRA fallback) failed")?;
            }
        }
        let in_view = in_view.ok_or_else(|| anyhow!("VideoProcessorInputView(BGRA) was null"))?;

        let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut out_view: Option<ID3D11VideoProcessorOutputView> = None;
        unsafe {
            gpu.video_device
                .CreateVideoProcessorOutputView(
                    dst_bgra_tex,
                    &enumerator,
                    &out_view_desc,
                    Some(&mut out_view),
                )
                .context("CreateVideoProcessorOutputView(BGRA) failed")?;
        }
        let out_view = out_view.ok_or_else(|| anyhow!("VideoProcessorOutputView(BGRA) was null"))?;

        let src_win = RECT { left: crop.left, top: crop.top, right: crop.right, bottom: crop.bottom };
        let dst_win = RECT { left: dst_rect.left, top: dst_rect.top, right: dst_rect.right, bottom: dst_rect.bottom };
        let target_win = RECT { left: 0, top: 0, right: self.out_width as i32, bottom: self.out_height as i32 };
        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: std::ptr::null_mut(),
            pInputSurface: std::mem::ManuallyDrop::new(Some(in_view.clone())),
            ppFutureSurfaces: std::ptr::null_mut(),
            ppPastSurfacesRight: std::ptr::null_mut(),
            pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
            ppFutureSurfacesRight: std::ptr::null_mut(),
        };
        unsafe {
            gpu.video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src_win));
            gpu.video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst_win));
            gpu.video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&target_win));
            let res = gpu.video_context.VideoProcessorBlt(&processor, &out_view, 0, &[stream]);
            drop(in_view);
            res.context("VideoProcessorBlt(BGRA) failed")?;
        }
        Ok(())
    }

    fn get_or_create_fallback_copy(
        &mut self,
        gpu: &GpuContext,
        w: u32,
        h: u32,
    ) -> Result<ID3D11Texture2D> {
        if let Some((cw, ch, ref tex)) = self.fallback_copy_tex {
            if cw == w && ch == h {
                return Ok(tex.clone());
            }
        }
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
            MiscFlags: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe {
            gpu.device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .context("CreateTexture2D fallback copy failed")?;
        }
        let tex = tex.ok_or_else(|| anyhow!("CreateTexture2D returned null"))?;
        self.fallback_copy_tex = Some((w, h, tex.clone()));
        Ok(tex)
    }

    /// Zero-copy GPU scale, crop, aspect-preserving letterbox/pillarbox, and BGRA->NV12 conversion.
    pub fn scale_to_nv12(
        &mut self,
        gpu: &GpuContext,
        hw_device: &FfmpegHwDevice,
        src_tex: &ID3D11Texture2D,
        src_crop: Option<Rect>,
        dst_nv12_tex: &ID3D11Texture2D,
        dst_array_index: u32,
    ) -> Result<()> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            src_tex.GetDesc(&mut src_desc);
        }
        let tex_w = src_desc.Width;
        let tex_h = src_desc.Height;
        if tex_w == 0 || tex_h == 0 {
            return Err(anyhow!("Source texture has zero dimensions"));
        }

        let crop = match src_crop {
            Some(c) => Rect {
                left: c.left.clamp(0, tex_w as i32 - 1),
                top: c.top.clamp(0, tex_h as i32 - 1),
                right: c.right.clamp(1, tex_w as i32),
                bottom: c.bottom.clamp(1, tex_h as i32),
            },
            None => Rect {
                left: 0,
                top: 0,
                right: tex_w as i32,
                bottom: tex_h as i32,
            },
        };
        if crop.is_empty() {
            return Err(anyhow!("Computed crop rectangle is empty"));
        }

        let dst_rect = compute_letterbox_rect(
            crop.width() as u32,
            crop.height() as u32,
            self.out_width,
            self.out_height,
        );

        let _lock = hw_device.lock();
        self.ensure_processor(gpu, tex_w, tex_h)?;

        let enumerator = self.enumerator.as_ref().unwrap().clone();
        let processor = self.processor.as_ref().unwrap().clone();

        let src_key = src_tex.as_raw() as usize;
        let in_view = if let Some((cached_tex, cached_view)) = self.input_view_cache.get(&src_key) {
            if cached_tex.as_raw() == src_tex.as_raw() {
                Some(cached_view.clone())
            } else {
                None
            }
        } else {
            None
        };

        let in_view = match in_view {
            Some(v) => v,
            None => {
                let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV {
                            MipSlice: 0,
                            ArraySlice: 0,
                        },
                    },
                };

                let mut created: Option<ID3D11VideoProcessorInputView> = None;
                let direct_res = unsafe {
                    gpu.video_device.CreateVideoProcessorInputView(
                        src_tex,
                        &enumerator,
                        &in_view_desc,
                        Some(&mut created),
                    )
                };
                if direct_res.is_ok() && created.is_some() {
                    let view = created.unwrap();
                    if self.input_view_cache.len() >= 16 {
                        self.input_view_cache.clear();
                    }
                    self.input_view_cache
                        .insert(src_key, (src_tex.clone(), view.clone()));
                    view
                } else {
                    // GPU-only copy fallback if a driver rejects binding a shared surface directly.
                    let copy_tex = self.get_or_create_fallback_copy(gpu, tex_w, tex_h)?;
                    unsafe {
                        gpu.context.CopyResource(&copy_tex, src_tex);
                        gpu.video_device
                            .CreateVideoProcessorInputView(
                                &copy_tex,
                                &enumerator,
                                &in_view_desc,
                                Some(&mut created),
                            )
                            .context("CreateVideoProcessorInputView failed on fallback GPU texture")?;
                    }
                    created.ok_or_else(|| anyhow!("VideoProcessorInputView was null"))?
                }
            }
        };

        let dst_key = (dst_nv12_tex.as_raw() as usize, dst_array_index);
        let out_view = if let Some((cached_tex, cached_view)) = self.output_view_cache.get(&dst_key) {
            if cached_tex.as_raw() == dst_nv12_tex.as_raw() {
                Some(cached_view.clone())
            } else {
                None
            }
        } else {
            None
        };

        let out_view = match out_view {
            Some(v) => v,
            None => {
                let mut dst_desc = D3D11_TEXTURE2D_DESC::default();
                unsafe {
                    dst_nv12_tex.GetDesc(&mut dst_desc);
                }
                let out_view_desc = if dst_desc.ArraySize > 1 || dst_array_index > 0 {
                    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2DARRAY,
                        Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                            Texture2DArray: D3D11_TEX2D_ARRAY_VPOV {
                                MipSlice: 0,
                                FirstArraySlice: dst_array_index,
                                ArraySize: 1,
                            },
                        },
                    }
                } else {
                    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                            Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                        },
                    }
                };

                let mut created: Option<ID3D11VideoProcessorOutputView> = None;
                unsafe {
                    gpu.video_device
                        .CreateVideoProcessorOutputView(
                            dst_nv12_tex,
                            &enumerator,
                            &out_view_desc,
                            Some(&mut created),
                        )
                        .context("CreateVideoProcessorOutputView(NV12) failed")?;
                }
                let view = created.ok_or_else(|| anyhow!("VideoProcessorOutputView was null"))?;
                if self.output_view_cache.len() >= 64 {
                    self.output_view_cache.clear();
                }
                self.output_view_cache
                    .insert(dst_key, (dst_nv12_tex.clone(), view.clone()));
                view
            }
        };

        let src_win = RECT {
            left: crop.left,
            top: crop.top,
            right: crop.right,
            bottom: crop.bottom,
        };
        let dst_win = RECT {
            left: dst_rect.left,
            top: dst_rect.top,
            right: dst_rect.right,
            bottom: dst_rect.bottom,
        };
        let target_win = RECT {
            left: 0,
            top: 0,
            right: self.out_width as i32,
            bottom: self.out_height as i32,
        };

        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: std::ptr::null_mut(),
            pInputSurface: std::mem::ManuallyDrop::new(Some(in_view.clone())),
            ppFutureSurfaces: std::ptr::null_mut(),
            ppPastSurfacesRight: std::ptr::null_mut(),
            pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
            ppFutureSurfacesRight: std::ptr::null_mut(),
        };

        unsafe {
            gpu.video_context
                .VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src_win));
            gpu.video_context
                .VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst_win));
            gpu.video_context
                .VideoProcessorSetOutputTargetRect(&processor, true, Some(&target_win));
            let blt_res = gpu.video_context.VideoProcessorBlt(
                &processor,
                &out_view,
                0,
                &[stream],
            );
            // Drop the ManuallyDrop reference cleanly.
            drop(in_view);
            blt_res.context("VideoProcessorBlt failed")?;
        }

        Ok(())
    }

    /// Zero-shader GPU `CopyResource` fast path into a BGRA encoder surface when source matches
    /// output dimensions with no crop; falls back to `scale_to_bgra` when scaling/letterboxing is needed.
    pub fn copy_or_scale_to_bgra(
        &mut self,
        gpu: &GpuContext,
        hw_device: &FfmpegHwDevice,
        src_tex: &ID3D11Texture2D,
        src_crop: Option<Rect>,
        dst_bgra_tex: &ID3D11Texture2D,
        dst_array_index: u32,
    ) -> Result<()> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            src_tex.GetDesc(&mut src_desc);
        }
        let full_frame = match src_crop {
            None => true,
            Some(c) => {
                c.left == 0
                    && c.top == 0
                    && c.right == src_desc.Width as i32
                    && c.bottom == src_desc.Height as i32
            }
        };

        let _lock = hw_device.lock();
        if full_frame
            && src_desc.Width == self.out_width
            && src_desc.Height == self.out_height
            && src_desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM
        {
            unsafe {
                if dst_array_index == 0 {
                    gpu.context.CopyResource(dst_bgra_tex, src_tex);
                } else {
                    gpu.context.CopySubresourceRegion(
                        dst_bgra_tex,
                        dst_array_index,
                        0,
                        0,
                        0,
                        src_tex,
                        0,
                        None,
                    );
                }
            }
            return Ok(());
        }

        self.scale_to_bgra(gpu, src_tex, src_crop, dst_bgra_tex)
    }

    /// Populates a pooled D3D11 encoder surface (BGRA direct copy/scale or NV12 VideoProcessorBlt).
    pub fn prepare_encoder_frame(
        &mut self,
        gpu: &GpuContext,
        hw_device: &FfmpegHwDevice,
        src_tex: &ID3D11Texture2D,
        src_crop: Option<Rect>,
        dst_tex: &ID3D11Texture2D,
        dst_array_index: u32,
        uses_bgra_input: bool,
    ) -> Result<()> {
        if uses_bgra_input {
            self.copy_or_scale_to_bgra(gpu, hw_device, src_tex, src_crop, dst_tex, dst_array_index)
        } else {
            self.scale_to_nv12(gpu, hw_device, src_tex, src_crop, dst_tex, dst_array_index)
        }
    }
}

/// GPU-only composite canvas for `DesktopTarget::AllMonitors` (e.g., triple-monitor 5760x1080).
pub struct MultiMonitorCanvas {
    pub bounds: Rect,
    pub texture: ID3D11Texture2D,
}

impl MultiMonitorCanvas {
    pub fn new(gpu: &GpuContext, virtual_bounds: Rect) -> Result<Self> {
        let w = virtual_bounds.width().max(2) as u32;
        let h = virtual_bounds.height().max(2) as u32;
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
            MiscFlags: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe {
            gpu.device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .context("CreateTexture2D for MultiMonitorCanvas failed")?;
        }
        Ok(Self {
            bounds: virtual_bounds,
            texture: tex.ok_or_else(|| anyhow!("MultiMonitorCanvas texture was null"))?,
        })
    }

    pub fn blit_monitor(
        &self,
        gpu: &GpuContext,
        monitor_bounds: Rect,
        src_tex: &ID3D11Texture2D,
        content_w: u32,
        content_h: u32,
    ) {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            src_tex.GetDesc(&mut src_desc);
        }
        let copy_w = content_w
            .min(src_desc.Width)
            .min(monitor_bounds.width().max(0) as u32);
        let copy_h = content_h
            .min(src_desc.Height)
            .min(monitor_bounds.height().max(0) as u32);
        if copy_w == 0 || copy_h == 0 {
            return;
        }
        let dst_x = (monitor_bounds.left - self.bounds.left).max(0) as u32;
        let dst_y = (monitor_bounds.top - self.bounds.top).max(0) as u32;
        let src_box = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: copy_w,
            bottom: copy_h,
            back: 1,
        };
        unsafe {
            gpu.context.CopySubresourceRegion(
                &self.texture,
                0,
                dst_x,
                dst_y,
                0,
                src_tex,
                0,
                Some(&src_box),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letterbox_same_aspect() {
        let r = compute_letterbox_rect(1920, 1080, 1920, 1080);
        assert_eq!((r.left, r.top, r.right, r.bottom), (0, 0, 1920, 1080));
    }

    #[test]
    fn letterbox_ultrawide_into_1080p() {
        let r = compute_letterbox_rect(5760, 1080, 1920, 1080);
        assert_eq!(r.left, 0);
        assert_eq!(r.right, 1920);
        assert_eq!(r.height(), 360);
        assert_eq!(r.top, 360);
    }

    #[test]
    fn pillarbox_4_3_into_1080p() {
        let r = compute_letterbox_rect(1024, 768, 1920, 1080);
        assert_eq!(r.top, 0);
        assert_eq!(r.bottom, 1080);
        assert_eq!(r.width(), 1440);
        assert_eq!(r.left, 240);
    }
}
