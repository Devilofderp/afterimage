use crate::d3d11::{GpuContext, GpuScaler};
use crate::shared_ring::{keyed_mutex_acquire_strict, keyed_mutex_release};
use anyhow::{anyhow, Context, Result};
use parking_lot::Mutex;
use recorder_core::VideoQualityConfig;
use recorder_ffmpeg::{EncodedPacket, FfmpegHwDevice, FfmpegHwEncoder, VideoEncoder};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Instant;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{IDXGIKeyedMutex, IDXGIResource};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
};
use windows_core::Interface;

// 16-frame (~267 ms at 60 FPS) GPU handoff ring absorbs heavy 3D bursts without dropping frames.
pub const ASYNC_ENCODER_QUEUE_CAPACITY: usize = 16;

pub struct EncodedVideoBatch {
    pub packets: Vec<EncodedPacket>,
    pub encode_ms: f64,
    pub submitted_pts: i64,
}

pub struct CaptureHandoffSlot {
    pub slot_idx: usize,
    pub texture: ID3D11Texture2D,
    km: IDXGIKeyedMutex,
    released: bool,
}

impl CaptureHandoffSlot {
    fn mark_submitted(mut self) -> (usize, IDXGIKeyedMutex) {
        self.released = true;
        (self.slot_idx, self.km.clone())
    }
}

impl Drop for CaptureHandoffSlot {
    fn drop(&mut self) {
        if !self.released {
            let _ = keyed_mutex_release(&self.km, 0);
        }
    }
}

struct CaptureSlotEntry {
    texture: ID3D11Texture2D,
    km: IDXGIKeyedMutex,
}

enum VideoEncodeCmd {
    Encode {
        slot_idx: usize,
        pts: i64,
        force_keyframe: bool,
    },
    Flush,
}

struct SendEncGpu(GpuContext);
unsafe impl Send for SendEncGpu {}

impl SendEncGpu {
    fn into_inner(self) -> GpuContext {
        self.0
    }
}

// Runs NVENC on a sibling ID3D11Device so capture never contends on ID3D11Multithread or NvEncLockBitstream.
pub struct AsyncVideoEncoder {
    encoder_name: String,
    uses_bgra_input: bool,
    capture_slots: Vec<CaptureSlotEntry>,
    free_slot_rx: Receiver<usize>,
    cmd_tx: Option<SyncSender<VideoEncodeCmd>>,
    out_rx: Receiver<EncodedVideoBatch>,
    has_error: Arc<AtomicBool>,
    fatal_error: Arc<Mutex<Option<String>>>,
    thread: Option<JoinHandle<()>>,
}

impl AsyncVideoEncoder {
    pub fn start(
        capture_gpu: &GpuContext,
        enc_gpu: GpuContext,
        enc_hw: FfmpegHwDevice,
        mut encoder: FfmpegHwEncoder,
        video_cfg: &VideoQualityConfig,
    ) -> Result<Self> {
        let width = video_cfg.width;
        let height = video_cfg.height;
        let fps = video_cfg.fps;
        let encoder_name = encoder.encoder_name().to_string();
        let uses_bgra_input = encoder.uses_bgra_input();

        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32,
        };

        let mut capture_slots = Vec::with_capacity(ASYNC_ENCODER_QUEUE_CAPACITY);
        let mut shared_handles: Vec<isize> = Vec::with_capacity(ASYNC_ENCODER_QUEUE_CAPACITY);
        for _ in 0..ASYNC_ENCODER_QUEUE_CAPACITY {
            let mut cap_tex: Option<ID3D11Texture2D> = None;
            unsafe {
                capture_gpu
                    .device
                    .CreateTexture2D(&desc, None, Some(&mut cap_tex))
                    .context("CreateTexture2D failed for async encoder handoff ring")?;
            }
            let cap_tex = cap_tex.ok_or_else(|| anyhow!("CreateTexture2D returned null"))?;
            let dxgi_res: IDXGIResource = cap_tex
                .cast()
                .context("Failed to cast handoff texture to IDXGIResource")?;
            let handle = unsafe {
                dxgi_res
                    .GetSharedHandle()
                    .context("IDXGIResource::GetSharedHandle failed for async encoder ring")?
            };
            let cap_km: IDXGIKeyedMutex = cap_tex
                .cast()
                .context("Failed to cast capture handoff texture to IDXGIKeyedMutex")?;
            capture_slots.push(CaptureSlotEntry {
                texture: cap_tex,
                km: cap_km,
            });
            shared_handles.push(handle.0 as isize);
        }

        let (free_slot_tx, free_slot_rx): (Sender<usize>, Receiver<usize>) = mpsc::channel();
        for idx in 0..ASYNC_ENCODER_QUEUE_CAPACITY {
            let _ = free_slot_tx.send(idx);
        }

        let (cmd_tx, cmd_rx): (SyncSender<VideoEncodeCmd>, Receiver<VideoEncodeCmd>) =
            mpsc::sync_channel(ASYNC_ENCODER_QUEUE_CAPACITY + 2);
        let (out_tx, out_rx): (Sender<EncodedVideoBatch>, Receiver<EncodedVideoBatch>) =
            mpsc::channel();
        let has_error = Arc::new(AtomicBool::new(false));
        let has_error_bg = Arc::clone(&has_error);
        let fatal_error = Arc::new(Mutex::new(None));
        let fatal_error_bg = Arc::clone(&fatal_error);

        let (init_tx, init_rx) = mpsc::channel::<Result<()>>();
        let send_enc_gpu = SendEncGpu(enc_gpu);

        let thread = thread::Builder::new()
            .name("afterimage-video-encoder".to_string())
            .spawn(move || {
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
                }
                let enc_gpu = send_enc_gpu.into_inner();
                let mut enc_slots: Vec<(ID3D11Texture2D, IDXGIKeyedMutex)> =
                    Vec::with_capacity(shared_handles.len());
                for h_raw in shared_handles {
                    let h = HANDLE(h_raw as *mut _);
                    let mut opened: Option<ID3D11Texture2D> = None;
                    if let Err(e) = unsafe {
                        enc_gpu
                            .device
                            .OpenSharedResource::<ID3D11Texture2D>(h, &mut opened)
                    } {
                        let _ = init_tx.send(Err(anyhow!(
                            "OpenSharedResource failed on dedicated encoder GPU: {}",
                            e
                        )));
                        return;
                    }
                    let Some(enc_tex) = opened else {
                        let _ = init_tx.send(Err(anyhow!(
                            "OpenSharedResource returned null on dedicated encoder GPU"
                        )));
                        return;
                    };
                    let enc_km = match enc_tex.cast::<IDXGIKeyedMutex>() {
                        Ok(km) => km,
                        Err(e) => {
                            let _ = init_tx.send(Err(anyhow!(
                                "Failed to cast encoder handoff texture to IDXGIKeyedMutex: {}",
                                e
                            )));
                            return;
                        }
                    };
                    enc_slots.push((enc_tex, enc_km));
                }
                let _ = init_tx.send(Ok(()));

                let mut enc_scaler = GpuScaler::new(width, height, fps);
                let record_err = |msg: String| {
                    let mut guard = fatal_error_bg.lock();
                    if guard.is_none() {
                        *guard = Some(msg);
                    }
                    has_error_bg.store(true, Ordering::Release);
                };

                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        VideoEncodeCmd::Encode {
                            slot_idx,
                            pts,
                            force_keyframe,
                        } => {
                            let t0 = Instant::now();
                            let (ref enc_tex, ref enc_km) = enc_slots[slot_idx];
                            if !keyed_mutex_acquire_strict(enc_km, 1, 5000) {
                                record_err(format!(
                                    "Video encoder timed out acquiring handoff slot {} (pts={})",
                                    slot_idx, pts
                                ));
                                break;
                            }
                            let prep_res = encoder.acquire_gpu_frame().and_then(|gpu_frame| {
                                enc_scaler.prepare_encoder_frame(
                                    &enc_gpu,
                                    &enc_hw,
                                    enc_tex,
                                    None,
                                    gpu_frame.texture(),
                                    gpu_frame.array_index(),
                                    uses_bgra_input,
                                )?;
                                Ok(gpu_frame)
                            });
                            let _ = keyed_mutex_release(enc_km, 0);
                            // Return slot before entering NVENC encode so capture retains full ring headroom.
                            let _ = free_slot_tx.send(slot_idx);

                            let gpu_frame = match prep_res {
                                Ok(f) => f,
                                Err(e) => {
                                    record_err(format!("Video encoder frame prep failed: {}", e));
                                    break;
                                }
                            };

                            match encoder.encode_frame(gpu_frame, pts, force_keyframe) {
                                Ok(packets) => {
                                    let encode_ms = t0.elapsed().as_secs_f64() * 1000.0;
                                    let _ = out_tx.send(EncodedVideoBatch {
                                        packets,
                                        encode_ms,
                                        submitted_pts: pts,
                                    });
                                }
                                Err(e) => {
                                    record_err(format!("Video encode failed at pts={}: {}", pts, e));
                                    break;
                                }
                            }
                        }
                        VideoEncodeCmd::Flush => {
                            let t0 = Instant::now();
                            match encoder.flush() {
                                Ok(packets) => {
                                    let encode_ms = t0.elapsed().as_secs_f64() * 1000.0;
                                    let _ = out_tx.send(EncodedVideoBatch {
                                        packets,
                                        encode_ms,
                                        submitted_pts: -1,
                                    });
                                }
                                Err(e) => {
                                    record_err(format!("Video encoder flush failed: {}", e));
                                }
                            }
                            break;
                        }
                    }
                }
            })
            .context("Failed to spawn afterimage-video-encoder thread")?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                encoder_name,
                uses_bgra_input,
                capture_slots,
                free_slot_rx,
                cmd_tx: Some(cmd_tx),
                out_rx,
                has_error,
                fatal_error,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err(anyhow!(
                    "afterimage-video-encoder exited unexpectedly during initialization"
                ))
            }
        }
    }

    pub fn encoder_name(&self) -> &str {
        &self.encoder_name
    }

    pub fn uses_bgra_input(&self) -> bool {
        self.uses_bgra_input
    }

    #[inline]
    pub fn check_error(&self) -> Result<()> {
        if !self.has_error.load(Ordering::Acquire) {
            return Ok(());
        }
        let msg = self
            .fatal_error
            .lock()
            .clone()
            .unwrap_or_else(|| "Unknown async video encoder error".to_string());
        Err(anyhow!("{}", msg))
    }

    pub fn acquire_handoff_slot(&self) -> Result<CaptureHandoffSlot> {
        self.check_error()?;
        let slot_idx = self.free_slot_rx.recv().map_err(|_| {
            self.fatal_error
                .lock()
                .clone()
                .map(|m| anyhow!("{}", m))
                .unwrap_or_else(|| anyhow!("Async video encoder thread exited unexpectedly"))
        })?;
        self.check_error()?;

        let entry = &self.capture_slots[slot_idx];
        // Encoder calls ReleaseSync(0) before returning slot_idx.
        let mut acquired = false;
        for _ in 0..200 {
            if keyed_mutex_acquire_strict(&entry.km, 0, 25) {
                acquired = true;
                break;
            }
            self.check_error()?;
        }
        if !acquired {
            return Err(anyhow!(
                "Timed out acquiring capture handoff slot {} keyed mutex",
                slot_idx
            ));
        }

        Ok(CaptureHandoffSlot {
            slot_idx,
            texture: entry.texture.clone(),
            km: entry.km.clone(),
            released: false,
        })
    }

    pub fn submit_handoff_slot(
        &self,
        slot: CaptureHandoffSlot,
        pts: i64,
        force_keyframe: bool,
    ) -> Result<()> {
        self.check_error()?;
        let (slot_idx, km) = slot.mark_submitted();
        if !keyed_mutex_release(&km, 1) {
            return Err(anyhow!(
                "Failed to release capture handoff slot {} keyed mutex (key=1)",
                slot_idx
            ));
        }
        let tx = self
            .cmd_tx
            .as_ref()
            .ok_or_else(|| anyhow!("Async video encoder has already shut down"))?;
        tx.send(VideoEncodeCmd::Encode {
            slot_idx,
            pts,
            force_keyframe,
        })
        .map_err(|_| {
            self.fatal_error
                .lock()
                .clone()
                .map(|m| anyhow!("{}", m))
                .unwrap_or_else(|| anyhow!("Async video encoder thread exited unexpectedly"))
        })
    }

    pub fn drain_ready_batches(&self) -> Vec<EncodedVideoBatch> {
        let mut out = Vec::new();
        while let Ok(batch) = self.out_rx.try_recv() {
            out.push(batch);
        }
        out
    }

    pub fn flush_and_join(&mut self) -> Result<Vec<EncodedVideoBatch>> {
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(VideoEncodeCmd::Flush);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let mut remaining = Vec::new();
        while let Ok(batch) = self.out_rx.try_recv() {
            remaining.push(batch);
        }
        self.check_error()?;
        Ok(remaining)
    }
}

impl Drop for AsyncVideoEncoder {
    fn drop(&mut self) {
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(VideoEncodeCmd::Flush);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
