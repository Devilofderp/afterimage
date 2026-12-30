use crate::d3d11::GpuContext;
use anyhow::{anyhow, Context, Result};
use parking_lot::Mutex;
use recorder_ffmpeg::FfmpegHwDevice;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;
use windows::Win32::Foundation::S_OK;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{IDXGIKeyedMutex, IDXGIResource};
use windows_core::Interface;

/// 8-slot GPU texture ring gives ~48 ms of producer headroom on 164 Hz displays
/// so producer callbacks never block on consumer copies or overwrite an in-flight slot.
pub const CAPTURE_RING_SLOTS: usize = 8;

/// Strictly acquires an `IDXGIKeyedMutex`, checking raw `HRESULT == S_OK`.
/// Note: `WAIT_TIMEOUT` (`0x00000102`) and `WAIT_ABANDONED` (`0x00000080`) are positive
/// HRESULTs that `windows::core::HRESULT::ok()` treats as `Ok(())`; inspecting the raw
/// vtable return prevents silent unlocked GPU reads/writes.
#[inline]
pub fn keyed_mutex_acquire_strict(km: &IDXGIKeyedMutex, key: u64, timeout_ms: u32) -> bool {
    let hr = unsafe { (Interface::vtable(km).AcquireSync)(Interface::as_raw(km), key, timeout_ms) };
    hr == S_OK
}

#[inline]
pub fn keyed_mutex_release(km: &IDXGIKeyedMutex, key: u64) -> bool {
    let hr = unsafe { (Interface::vtable(km).ReleaseSync)(Interface::as_raw(km), key) };
    hr == S_OK
}

#[derive(Clone)]
pub struct SampledGpuFrame {
    pub texture: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    pub seq: u64,
    pub arrived_at: Instant,
}

unsafe impl Send for SampledGpuFrame {}

struct RingSlot {
    producer_tex: ID3D11Texture2D,
    producer_km: Option<IDXGIKeyedMutex>,
    consumer_tex: ID3D11Texture2D,
    consumer_km: Option<IDXGIKeyedMutex>,
    /// Keyed-mutex state: `0` = producer-free, `1` = producer-written (ready for consumer).
    key: u64,
    in_use_by_consumer: bool,
}

#[derive(Clone)]
struct LatestSlotMeta {
    slot_idx: usize,
    generation: u64,
    width: u32,
    height: u32,
    seq: u64,
    arrived_at: Instant,
}

struct RingInner {
    width: u32,
    height: u32,
    generation: u64,
    cross_device: bool,
    slots: Vec<RingSlot>,
    next_slot: usize,
    latest: Option<LatestSlotMeta>,
}

unsafe impl Send for RingInner {}

struct ConsumerCache {
    width: u32,
    height: u32,
    texture: ID3D11Texture2D,
    last_seq: u64,
    last_arrived_at: Instant,
    has_valid_frame: bool,
}

unsafe impl Send for ConsumerCache {}

/// Hardware-synchronized cross-device GPU frame ring (`D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX`)
/// with a plain consumer-device snapshot texture so:
/// - WDDM GPU fences strictly order every producer `CopyResource` before consumer reads (zero stale reads).
/// - Producer never overwrites a slot currently being read or pointed to as `latest`.
/// - Repeat consumer samples (`seq == last_seq`) reuse `consumer_cache` with zero GPU/mutex work.
pub struct CrossDeviceFrameRing {
    inner: Mutex<RingInner>,
    consumer_cache: Mutex<Option<ConsumerCache>>,
    frame_seq: AtomicU64,
}

unsafe impl Send for CrossDeviceFrameRing {}
unsafe impl Sync for CrossDeviceFrameRing {}

impl CrossDeviceFrameRing {
    pub fn new(cross_device: bool) -> Self {
        Self {
            inner: Mutex::new(RingInner {
                width: 0,
                height: 0,
                generation: 0,
                cross_device,
                slots: Vec::new(),
                next_slot: 0,
                latest: None,
            }),
            consumer_cache: Mutex::new(None),
            frame_seq: AtomicU64::new(0),
        }
    }

    pub fn frame_count(&self) -> u64 {
        self.frame_seq.load(Ordering::Acquire)
    }

    pub fn has_frame(&self) -> bool {
        self.frame_seq.load(Ordering::Acquire) > 0
    }

    pub fn clear(&self) {
        let mut inner = self.inner.lock();
        inner.slots.clear();
        inner.latest = None;
        inner.generation = inner.generation.wrapping_add(1);
        *self.consumer_cache.lock() = None;
    }

    fn allocate_slots(
        producer_device: &ID3D11Device,
        consumer_device: &ID3D11Device,
        cross_device: bool,
        width: u32,
        height: u32,
    ) -> Result<Vec<RingSlot>> {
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
                D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32
            } else {
                0
            },
        };

        let mut slots = Vec::with_capacity(CAPTURE_RING_SLOTS);
        for _ in 0..CAPTURE_RING_SLOTS {
            let mut producer_tex: Option<ID3D11Texture2D> = None;
            unsafe {
                producer_device
                    .CreateTexture2D(&desc, None, Some(&mut producer_tex))
                    .context("CreateTexture2D failed for synchronized capture ring")?;
            }
            let producer_tex =
                producer_tex.ok_or_else(|| anyhow!("CreateTexture2D returned null"))?;

            let (producer_km, consumer_tex, consumer_km) = if cross_device {
                let dxgi_res: IDXGIResource = producer_tex
                    .cast()
                    .context("Failed to cast ring texture to IDXGIResource")?;
                let shared_handle = unsafe {
                    dxgi_res
                        .GetSharedHandle()
                        .context("IDXGIResource::GetSharedHandle failed for capture ring")?
                };
                let mut opened: Option<ID3D11Texture2D> = None;
                unsafe {
                    consumer_device
                        .OpenSharedResource::<ID3D11Texture2D>(shared_handle, &mut opened)
                        .context("OpenSharedResource failed on consumer GPU for capture ring")?;
                }
                let consumer_tex = opened
                    .ok_or_else(|| anyhow!("OpenSharedResource returned null texture"))?;
                let p_km: IDXGIKeyedMutex = producer_tex
                    .cast()
                    .context("Failed to cast producer ring texture to IDXGIKeyedMutex")?;
                let c_km: IDXGIKeyedMutex = consumer_tex
                    .cast()
                    .context("Failed to cast consumer ring texture to IDXGIKeyedMutex")?;
                (Some(p_km), consumer_tex, Some(c_km))
            } else {
                (None, producer_tex.clone(), None)
            };

            slots.push(RingSlot {
                producer_tex,
                producer_km,
                consumer_tex,
                consumer_km,
                key: 0,
                in_use_by_consumer: false,
            });
        }
        Ok(slots)
    }

    /// Copies `src_tex` (cropped to `copy_w x copy_h` from `(0, 0)`) into an available ring slot
    /// on `producer_context`, releases the cross-device keyed mutex with key `1`, and atomically
    /// publishes it as `latest`.
    ///
    /// Caller MUST serialize producer calls (e.g., via callback mutex or single capture thread).
    pub fn publish_from_source(
        &self,
        producer_device: &ID3D11Device,
        producer_context: &ID3D11DeviceContext,
        consumer_device: &ID3D11Device,
        src_tex: &ID3D11Texture2D,
        copy_w: u32,
        copy_h: u32,
    ) -> Option<u64> {
        if copy_w == 0 || copy_h == 0 {
            return None;
        }
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            src_tex.GetDesc(&mut src_desc);
        }
        let w = copy_w.min(src_desc.Width);
        let h = copy_h.min(src_desc.Height);
        if w == 0 || h == 0 {
            return None;
        }

        let claimed = {
            let mut inner = self.inner.lock();
            if inner.slots.is_empty() || inner.width != w || inner.height != h {
                let slots = Self::allocate_slots(
                    producer_device,
                    consumer_device,
                    inner.cross_device,
                    w,
                    h,
                )
                .ok()?;
                inner.slots = slots;
                inner.width = w;
                inner.height = h;
                inner.generation = inner.generation.wrapping_add(1);
                inner.next_slot = 0;
                inner.latest = None;
            }

            let num_slots = inner.slots.len();
            let latest_idx = inner.latest.as_ref().map(|l| l.slot_idx);
            let cross = inner.cross_device;
            let mut chosen: Option<(usize, ID3D11Texture2D, Option<IDXGIKeyedMutex>, u64)> = None;

            for offset in 0..num_slots {
                let idx = (inner.next_slot + offset) % num_slots;
                if Some(idx) == latest_idx {
                    continue;
                }
                let slot = &inner.slots[idx];
                if slot.in_use_by_consumer {
                    continue;
                }
                if cross {
                    let Some(ref p_km) = slot.producer_km else {
                        continue;
                    };
                    if !keyed_mutex_acquire_strict(p_km, slot.key, 0) {
                        continue;
                    }
                    chosen = Some((
                        idx,
                        slot.producer_tex.clone(),
                        Some(p_km.clone()),
                        inner.generation,
                    ));
                    break;
                } else {
                    chosen = Some((idx, slot.producer_tex.clone(), None, inner.generation));
                    break;
                }
            }

            if let Some((idx, _, _, _)) = &chosen {
                inner.next_slot = (*idx + 1) % num_slots;
            }
            chosen
        };

        let (slot_idx, dst_tex, producer_km, generation) = claimed?;

        unsafe {
            if w == src_desc.Width && h == src_desc.Height {
                producer_context.CopyResource(&dst_tex, src_tex);
            } else {
                let src_box = D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: w,
                    bottom: h,
                    back: 1,
                };
                producer_context.CopySubresourceRegion(
                    &dst_tex,
                    0,
                    0,
                    0,
                    0,
                    src_tex,
                    0,
                    Some(&src_box),
                );
            }
        }

        if let Some(ref p_km) = producer_km {
            if !keyed_mutex_release(p_km, 1) {
                tracing::debug!("CrossDeviceFrameRing producer ReleaseSync(1) failed");
                return None;
            }
        }

        let seq = self.frame_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let arrived_at = Instant::now();
        {
            let mut inner = self.inner.lock();
            if inner.generation != generation {
                return None;
            }
            inner.slots[slot_idx].key = 1;
            inner.latest = Some(LatestSlotMeta {
                slot_idx,
                generation,
                width: w,
                height: h,
                seq,
                arrived_at,
            });
        }
        Some(seq)
    }

    /// Samples the freshest published frame into a plain consumer-device texture (`consumer_cache`),
    /// waiting via WDDM hardware fence (`IDXGIKeyedMutex::AcquireSync(1)`) when a new frame arrived.
    pub fn sample_latest(
        &self,
        gpu: &GpuContext,
        hw_device: &FfmpegHwDevice,
    ) -> Option<SampledGpuFrame> {
        let mut cache_guard = self.consumer_cache.lock();

        // Check `latest` and either fast-return cached repeat or claim the latest slot.
        let claim = {
            let mut inner = self.inner.lock();
            let latest = inner.latest.as_ref()?.clone();
            if let Some(ref cache) = *cache_guard {
                if cache.has_valid_frame
                    && cache.last_seq == latest.seq
                    && cache.width == latest.width
                    && cache.height == latest.height
                {
                    return Some(SampledGpuFrame {
                        texture: cache.texture.clone(),
                        width: cache.width,
                        height: cache.height,
                        seq: cache.last_seq,
                        arrived_at: cache.last_arrived_at,
                    });
                }
            }
            if inner.generation != latest.generation || latest.slot_idx >= inner.slots.len() {
                return cache_guard.as_ref().filter(|c| c.has_valid_frame).map(|c| {
                    SampledGpuFrame {
                        texture: c.texture.clone(),
                        width: c.width,
                        height: c.height,
                        seq: c.last_seq,
                        arrived_at: c.last_arrived_at,
                    }
                });
            }
            let cross = inner.cross_device;
            let slot = &mut inner.slots[latest.slot_idx];
            slot.in_use_by_consumer = true;
            let expected_key = slot.key;
            let consumer_tex = slot.consumer_tex.clone();
            let consumer_km = slot.consumer_km.clone();
            (latest, cross, expected_key, consumer_tex, consumer_km)
        };

        let (latest, cross_device, expected_key, consumer_tex, consumer_km) = claim;

        // Ensure plain consumer-device snapshot texture matches latest dimensions.
        let need_cache_alloc = match cache_guard.as_ref() {
            Some(c) => c.width != latest.width || c.height != latest.height,
            None => true,
        };
        if need_cache_alloc {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: latest.width.max(2),
                Height: latest.height.max(2),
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
            let created = unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut tex)) };
            if created.is_err() || tex.is_none() {
                let mut inner = self.inner.lock();
                if inner.generation == latest.generation && latest.slot_idx < inner.slots.len() {
                    inner.slots[latest.slot_idx].in_use_by_consumer = false;
                }
                return None;
            }
            *cache_guard = Some(ConsumerCache {
                width: latest.width,
                height: latest.height,
                texture: tex.unwrap(),
                last_seq: 0,
                last_arrived_at: latest.arrived_at,
                has_valid_frame: false,
            });
        }

        let cache = cache_guard.as_mut()?;
        let copy_ok = {
            let _lock = hw_device.lock();
            if cross_device {
                if let Some(ref c_km) = consumer_km {
                    if keyed_mutex_acquire_strict(c_km, expected_key, 250) {
                        unsafe {
                            gpu.context.CopyResource(&cache.texture, &consumer_tex);
                        }
                        let _ = keyed_mutex_release(c_km, 0);
                        true
                    } else {
                        tracing::debug!(
                            "CrossDeviceFrameRing consumer AcquireSync(key={}) timed out",
                            expected_key
                        );
                        false
                    }
                } else {
                    false
                }
            } else {
                unsafe {
                    gpu.context.CopyResource(&cache.texture, &consumer_tex);
                }
                true
            }
        };

        {
            let mut inner = self.inner.lock();
            if inner.generation == latest.generation && latest.slot_idx < inner.slots.len() {
                inner.slots[latest.slot_idx].in_use_by_consumer = false;
                if cross_device && copy_ok {
                    inner.slots[latest.slot_idx].key = 0;
                }
            }
        }

        if copy_ok {
            cache.last_seq = latest.seq;
            cache.last_arrived_at = latest.arrived_at;
            cache.has_valid_frame = true;
        }

        if cache.has_valid_frame {
            Some(SampledGpuFrame {
                texture: cache.texture.clone(),
                width: cache.width,
                height: cache.height,
                seq: cache.last_seq,
                arrived_at: cache.last_arrived_at,
            })
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;
    use windows::Win32::Graphics::Direct3D11::{
        ID3D11RenderTargetView, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ,
        D3D11_MAPPED_SUBRESOURCE, D3D11_USAGE_STAGING,
    };

    #[test]
    fn cross_device_keyed_mutex_ring_preserves_strict_monotonic_pixel_order() {
        let Ok(consumer_gpu) = GpuContext::new() else {
            return;
        };
        let Ok(producer_gpu) = consumer_gpu.new_sibling_on_same_adapter() else {
            return;
        };
        let Ok(hw_device) = FfmpegHwDevice::from_d3d11_device(&consumer_gpu.device) else {
            return;
        };

        let w = 128u32;
        let h = 128u32;
        let ring = Arc::new(CrossDeviceFrameRing::new(true));
        let stop = Arc::new(AtomicBool::new(false));

        // Create producer source texture on producer_gpu and staging readback texture on consumer_gpu.
        let src_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut src_tex: Option<ID3D11Texture2D> = None;
        unsafe {
            producer_gpu
                .device
                .CreateTexture2D(&src_desc, None, Some(&mut src_tex))
                .unwrap();
        }
        let src_tex = src_tex.unwrap();
        let mut src_rtv: Option<ID3D11RenderTargetView> = None;
        unsafe {
            producer_gpu
                .device
                .CreateRenderTargetView(&src_tex, None, Some(&mut src_rtv))
                .unwrap();
        }
        let src_rtv = src_rtv.unwrap();

        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        unsafe {
            consumer_gpu
                .device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                .unwrap();
        }
        let staging = staging.unwrap();

        struct SendProd {
            dev: ID3D11Device,
            ctx: ID3D11DeviceContext,
            cons_dev: ID3D11Device,
            tex: ID3D11Texture2D,
            rtv: ID3D11RenderTargetView,
        }
        unsafe impl Send for SendProd {}

        let prod = SendProd {
            dev: producer_gpu.device.clone(),
            ctx: producer_gpu.context.clone(),
            cons_dev: consumer_gpu.device.clone(),
            tex: src_tex,
            rtv: src_rtv,
        };
        let ring_prod = Arc::clone(&ring);
        let stop_prod = Arc::clone(&stop);

        // Producer rapidly publishes 240 monotonically increasing frame indices (encoded in R & G channels).
        let prod_thread = thread::spawn(move || {
            let p = prod;
            for frame_id in 1u32..=240 {
                let r = (frame_id & 0xFF) as f32 / 255.0;
                let g = ((frame_id >> 8) & 0xFF) as f32 / 255.0;
                unsafe {
                    p.ctx.ClearRenderTargetView(&p.rtv, &[r, g, 0.5, 1.0]);
                }
                ring_prod.publish_from_source(&p.dev, &p.ctx, &p.cons_dev, &p.tex, w, h);
                thread::sleep(Duration::from_millis(2));
            }
            stop_prod.store(true, Ordering::Release);
        });

        let mut prev_id = 0u32;
        let mut observed = 0u32;
        while !stop.load(Ordering::Acquire) || observed < 20 {
            if let Some(sampled) = ring.sample_latest(&consumer_gpu, &hw_device) {
                let frame_id = {
                    let _lock = hw_device.lock();
                    unsafe {
                        consumer_gpu.context.CopyResource(&staging, &sampled.texture);
                        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                        consumer_gpu
                            .context
                            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                            .unwrap();
                        let px = std::slice::from_raw_parts(mapped.pData as *const u8, 4);
                        // DXGI_FORMAT_B8G8R8A8_UNORM -> bytes [B, G, R, A]
                        let id = (px[2] as u32) | ((px[1] as u32) << 8);
                        consumer_gpu.context.Unmap(&staging, 0);
                        id
                    }
                };
                assert!(
                    frame_id >= prev_id,
                    "Backwards cross-device GPU read detected: frame_id {} < prev_id {}",
                    frame_id,
                    prev_id
                );
                if frame_id > prev_id {
                    observed += 1;
                    prev_id = frame_id;
                }
            }
            if stop.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(Duration::from_millis(4));
        }

        prod_thread.join().unwrap();
        assert!(
            observed >= 20,
            "Expected >= 20 strictly monotonic cross-device frames observed, got {}",
            observed
        );
    }
}
