use crate::devices::{ComInitGuard, enumerate_audio_devices};
use crate::dsp::{MicDspChain, MicDspSettings};
use crate::ring::TimedPcmBuffer;
use anyhow::{anyhow, Context, Result};
use recorder_core::{qpc_delta_samples, qpc_now, qpc_now_100ns, qpc_to_100ns};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, eRender, ActivateAudioInterfaceAsync,
    IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient, IMMDevice,
    IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::{
    KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoTaskMemFree, IAgileObject, IAgileObject_Impl, BLOB, CLSCTX_ALL,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;
use windows_core::{implement, Interface, HRESULT, HSTRING};

const TARGET_SAMPLE_RATE: u32 = 48_000;
const TARGET_CHANNELS: u16 = 2;
const WAVE_FORMAT_PCM_TAG: u16 = 1;
/// Low-latency 20 ms shared WASAPI buffer (in 100-ns units) matching 2x Windows 10 ms period.
const WASAPI_BUFFER_100NS: i64 = 200_000;

fn make_target_float_waveformat() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
        nChannels: TARGET_CHANNELS,
        nSamplesPerSec: TARGET_SAMPLE_RATE,
        nAvgBytesPerSec: TARGET_SAMPLE_RATE * (TARGET_CHANNELS as u32) * 4,
        nBlockAlign: TARGET_CHANNELS * 4,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

#[derive(Clone, Copy)]
enum NativeSampleKind {
    F32,
    I16,
    I32,
}

#[derive(Clone, Copy)]
struct CaptureFormat {
    sample_rate: u32,
    channels: u16,
    kind: NativeSampleKind,
}

fn parse_waveformat(wfx: &WAVEFORMATEX) -> CaptureFormat {
    let mut kind = NativeSampleKind::F32;
    if wfx.wFormatTag == WAVE_FORMAT_IEEE_FLOAT as u16 {
        kind = NativeSampleKind::F32;
    } else if wfx.wFormatTag == WAVE_FORMAT_PCM_TAG {
        kind = if wfx.wBitsPerSample <= 16 {
            NativeSampleKind::I16
        } else {
            NativeSampleKind::I32
        };
    } else if wfx.wFormatTag as u32 == WAVE_FORMAT_EXTENSIBLE && wfx.cbSize >= 22 {
        let ext = unsafe { &*(wfx as *const WAVEFORMATEX as *const WAVEFORMATEXTENSIBLE) };
        let sub = ext.SubFormat;
        if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
            kind = NativeSampleKind::F32;
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
            kind = if wfx.wBitsPerSample <= 16 {
                NativeSampleKind::I16
            } else {
                NativeSampleKind::I32
            };
        }
    }
    CaptureFormat {
        sample_rate: wfx.nSamplesPerSec.max(8000),
        channels: wfx.nChannels.max(1),
        kind,
    }
}

/// Converts raw WASAPI capture bytes in `fmt` to 48 kHz interleaved stereo `f32`.
fn convert_to_48k_stereo_f32(
    data: *const u8,
    num_frames: usize,
    fmt: CaptureFormat,
    out: &mut Vec<f32>,
) {
    out.clear();
    if num_frames == 0 || data.is_null() {
        return;
    }

    let ch = fmt.channels as usize;
    let mut stereo_src = Vec::with_capacity(num_frames * 2);

    unsafe {
        match fmt.kind {
            NativeSampleKind::F32 => {
                let slice = std::slice::from_raw_parts(data as *const f32, num_frames * ch);
                for f in 0..num_frames {
                    let l = slice[f * ch];
                    let r = if ch >= 2 { slice[f * ch + 1] } else { l };
                    stereo_src.push(l);
                    stereo_src.push(r);
                }
            }
            NativeSampleKind::I16 => {
                let slice = std::slice::from_raw_parts(data as *const i16, num_frames * ch);
                const SCALE: f32 = 1.0 / 32768.0;
                for f in 0..num_frames {
                    let l = slice[f * ch] as f32 * SCALE;
                    let r = if ch >= 2 {
                        slice[f * ch + 1] as f32 * SCALE
                    } else {
                        l
                    };
                    stereo_src.push(l);
                    stereo_src.push(r);
                }
            }
            NativeSampleKind::I32 => {
                let slice = std::slice::from_raw_parts(data as *const i32, num_frames * ch);
                const SCALE: f32 = 1.0 / 2_147_483_648.0;
                for f in 0..num_frames {
                    let l = slice[f * ch] as f32 * SCALE;
                    let r = if ch >= 2 {
                        slice[f * ch + 1] as f32 * SCALE
                    } else {
                        l
                    };
                    stereo_src.push(l);
                    stereo_src.push(r);
                }
            }
        }
    }

    if fmt.sample_rate == TARGET_SAMPLE_RATE {
        out.extend_from_slice(&stereo_src);
        return;
    }

    let out_frames =
        ((num_frames as u64 * TARGET_SAMPLE_RATE as u64) / fmt.sample_rate as u64).max(1) as usize;
    out.reserve(out_frames * 2);
    let ratio = (num_frames as f64) / (out_frames as f64);
    for i in 0..out_frames {
        let pos = i as f64 * ratio;
        let idx0 = (pos.floor() as usize).min(num_frames - 1);
        let idx1 = (idx0 + 1).min(num_frames - 1);
        let frac = (pos - idx0 as f64) as f32;
        let l = stereo_src[idx0 * 2] * (1.0 - frac) + stereo_src[idx1 * 2] * frac;
        let r = stereo_src[idx0 * 2 + 1] * (1.0 - frac) + stereo_src[idx1 * 2 + 1] * frac;
        out.push(l);
        out.push(r);
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct LoopbackActivationHandler {
    event: HANDLE,
}

impl IAgileObject_Impl for LoopbackActivationHandler_Impl {}

impl IActivateAudioInterfaceCompletionHandler_Impl for LoopbackActivationHandler_Impl {
    fn ActivateCompleted(
        &self,
        _activateoperation: windows_core::Ref<'_, IActivateAudioInterfaceAsyncOperation>,
    ) -> windows_core::Result<()> {
        unsafe {
            let _ = SetEvent(self.event);
        }
        Ok(())
    }
}

fn activate_process_loopback_client(target_pid: u32) -> Result<IAudioClient> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: target_pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };

    let prop = PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                        pBlobData: (&mut params as *mut AUDIOCLIENT_ACTIVATION_PARAMS) as *mut u8,
                    },
                },
            }),
        },
    };

    let event = unsafe { CreateEventW(None, true, false, None).context("CreateEventW failed")? };
    let handler: IActivateAudioInterfaceCompletionHandler =
        LoopbackActivationHandler { event }.into();

    let op = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&prop as *const _),
            &handler,
        )
    };

    // Prevent PROPVARIANT Drop from trying to CoTaskMemFree our stack-allocated params struct.
    std::mem::forget(prop);

    let op = match op {
        Ok(o) => o,
        Err(e) => {
            unsafe {
                let _ = CloseHandle(event);
            }
            return Err(anyhow!(
                "ActivateAudioInterfaceAsync(pid={}) failed: {}",
                target_pid,
                e
            ));
        }
    };

    let wait_res = unsafe { WaitForSingleObject(event, 3000) };
    unsafe {
        let _ = CloseHandle(event);
    }
    if wait_res != WAIT_OBJECT_0 {
        return Err(anyhow!(
            "Timed out activating WASAPI process loopback for PID {}",
            target_pid
        ));
    }

    let mut activate_hr = HRESULT(0);
    let mut activated: Option<windows_core::IUnknown> = None;
    unsafe {
        op.GetActivateResult(&mut activate_hr, &mut activated)
            .context("GetActivateResult failed")?;
    }
    if activate_hr.is_err() {
        return Err(anyhow!(
            "Process loopback activation HR failed for PID {}: {:?}",
            target_pid,
            activate_hr
        ));
    }

    let client = activated
        .ok_or_else(|| anyhow!("Activated loopback interface was null"))?
        .cast::<IAudioClient>()
        .context("Failed to cast activated interface to IAudioClient")?;

    Ok(client)
}

#[derive(Clone, Copy)]
enum DefaultDeviceWatch {
    None,
    Capture,
    Render,
}

/// Computes the exact master-clock sample index of the FIRST frame in a WASAPI packet using
/// `pu64QPCPosition` (100-ns QPC units) whenever valid, eliminating wakeup and queue latency.
#[inline]
fn compute_packet_start_sample(
    origin_qpc: i64,
    origin_100ns: i64,
    qpc_pos_100ns: u64,
    out_frames: usize,
) -> i64 {
    let now_qpc = qpc_now();
    let now_100ns = qpc_now_100ns();
    if qpc_pos_100ns > 0 {
        let pos_i64 = qpc_pos_100ns as i64;
        // Sanity check: hardware QPC position should lie within +-500 ms of current QPC.
        if (now_100ns - pos_i64).abs() < 5_000_000 {
            let delta_100ns = pos_i64 - origin_100ns;
            return ((delta_100ns as i128 * TARGET_SAMPLE_RATE as i128) / 10_000_000i128) as i64;
        }
    }
    // Fallback if a virtual driver omits pu64QPCPosition.
    qpc_delta_samples(origin_qpc, now_qpc, TARGET_SAMPLE_RATE) - out_frames as i64
}

fn run_capture_loop(
    client: &IAudioClient,
    capture_fmt: CaptureFormat,
    buffer: &TimedPcmBuffer,
    origin_qpc: i64,
    stop: &AtomicBool,
    watch: DefaultDeviceWatch,
    expected_default_id: Option<&str>,
    mut dsp: Option<&mut MicDspChain>,
) -> Result<()> {
    let event = unsafe { CreateEventW(None, false, false, None).context("CreateEventW failed")? };
    unsafe {
        client
            .SetEventHandle(event)
            .context("IAudioClient::SetEventHandle failed")?;
    }
    let capture_client: IAudioCaptureClient = unsafe {
        client
            .GetService()
            .context("IAudioClient::GetService(IAudioCaptureClient) failed")?
    };

    unsafe {
        client.Start().context("IAudioClient::Start failed")?;
    }

    let origin_100ns = qpc_to_100ns(origin_qpc);
    let mut converted = Vec::with_capacity(4096);
    let mut last_default_check = Instant::now();
    let mut logged_timing = false;
    let mut loop_result: Result<()> = Ok(());

    while !stop.load(Ordering::Acquire) {
        let _wait = unsafe { WaitForSingleObject(event, 20) };

        // Periodically detect Windows default mic/output changes when user selected "Auto".
        if let Some(expected_id) = expected_default_id {
            if last_default_check.elapsed() >= Duration::from_secs(1) {
                last_default_check = Instant::now();
                let current_def = match watch {
                    DefaultDeviceWatch::Capture => crate::devices::default_capture_device_id(),
                    DefaultDeviceWatch::Render => crate::devices::default_render_device_id(),
                    DefaultDeviceWatch::None => None,
                };
                if let Some(current_def) = current_def {
                    if current_def != expected_id {
                        tracing::info!(
                            "Default audio device changed ({} -> {}), reinitializing capture",
                            expected_id,
                            current_def
                        );
                        break;
                    }
                }
            }
        }

        loop {
            let next_len = match unsafe { capture_client.GetNextPacketSize() } {
                Ok(n) => n,
                Err(e) => {
                    let code = e.code();
                    if code == AUDCLNT_E_DEVICE_INVALIDATED
                        || code == AUDCLNT_E_SERVICE_NOT_RUNNING
                    {
                        loop_result = Err(anyhow!("Audio device invalidated: {}", e));
                    } else {
                        loop_result = Err(anyhow!("GetNextPacketSize failed: {}", e));
                    }
                    break;
                }
            };
            if next_len == 0 {
                break;
            }

            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut frames_avail: u32 = 0;
            let mut flags: u32 = 0;
            let mut qpc_pos: u64 = 0;
            let get_res = unsafe {
                capture_client.GetBuffer(
                    &mut data_ptr,
                    &mut frames_avail,
                    &mut flags,
                    None,
                    Some(&mut qpc_pos),
                )
            };
            if let Err(e) = get_res {
                loop_result = Err(anyhow!("IAudioCaptureClient::GetBuffer failed: {}", e));
                break;
            }

            let is_silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0;
            if frames_avail > 0 {
                if !is_silent && !data_ptr.is_null() {
                    convert_to_48k_stereo_f32(
                        data_ptr as *const u8,
                        frames_avail as usize,
                        capture_fmt,
                        &mut converted,
                    );
                    let out_frames = converted.len() / 2;
                    if !logged_timing {
                        logged_timing = true;
                        let now_100ns = qpc_now_100ns();
                        let qpc_delta_ms = if qpc_pos > 0 {
                            (now_100ns - qpc_pos as i64) as f64 / 10_000.0
                        } else {
                            f64::NAN
                        };
                        tracing::debug!(
                            "WASAPI first audio packet: thread={} frames={} qpc_pos={} now_100ns={} age_ms={:.2}",
                            std::thread::current().name().unwrap_or("wasapi"),
                            out_frames,
                            qpc_pos,
                            now_100ns,
                            qpc_delta_ms
                        );
                    }
                    let mut expected_start =
                        compute_packet_start_sample(origin_qpc, origin_100ns, qpc_pos, out_frames);
                    if let Some(chain) = dsp.as_deref_mut() {
                        chain.process_in_place(&mut converted);
                        expected_start -= chain.latency_samples();
                    }
                    buffer.push_interleaved_at_start(&converted, expected_start);
                } else if let Some(chain) = dsp.as_deref_mut() {
                    if chain.is_active() {
                        let out_frames = ((frames_avail as u64 * TARGET_SAMPLE_RATE as u64)
                            / capture_fmt.sample_rate.max(8000) as u64)
                            .max(1) as usize;
                        converted.clear();
                        converted.resize(out_frames * 2, 0.0);
                        chain.process_in_place(&mut converted);
                    }
                }
            }

            let _ = unsafe { capture_client.ReleaseBuffer(frames_avail) };
        }

        if loop_result.is_err() {
            break;
        }
    }

    unsafe {
        let _ = client.Stop();
        let _ = CloseHandle(event);
    }
    loop_result
}

/// Manages a live WASAPI Process Loopback capture for a single target PID (+ its children).
pub struct ProcessLoopbackHandle {
    pid: u32,
    stop: Arc<AtomicBool>,
    buffer: Arc<TimedPcmBuffer>,
    thread: Option<JoinHandle<()>>,
}

impl ProcessLoopbackHandle {
    pub fn spawn(target_pid: u32, origin_qpc: i64) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let buffer = Arc::new(TimedPcmBuffer::new());
        let stop_bg = Arc::clone(&stop);
        let buf_bg = Arc::clone(&buffer);

        let thread = thread::Builder::new()
            .name(format!("wasapi-loopback-{}", target_pid))
            .spawn(move || {
                let _com = ComInitGuard::init_mta();
                let mut retries = 0u32;
                while !stop_bg.load(Ordering::Acquire) {
                    let client = match activate_process_loopback_client(target_pid) {
                        Ok(c) => c,
                        Err(e) => {
                            retries += 1;
                            if retries <= 2 {
                                tracing::debug!(
                                    "Process loopback activation for PID {} failed (attempt {}): {}",
                                    target_pid,
                                    retries,
                                    e
                                );
                            }
                            if retries >= 4 {
                                break;
                            }
                            thread::sleep(Duration::from_millis(250));
                            continue;
                        }
                    };

                    let wfx = make_target_float_waveformat();
                    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
                    // Low-latency 20 ms shared buffer; fall back to device default (0) if rejected.
                    let init_res = unsafe {
                        client
                            .Initialize(
                                AUDCLNT_SHAREMODE_SHARED,
                                flags,
                                WASAPI_BUFFER_100NS,
                                0,
                                &wfx,
                                None,
                            )
                            .or_else(|_| {
                                client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, &wfx, None)
                            })
                    };
                    if let Err(e) = init_res {
                        tracing::debug!(
                            "Process loopback Initialize failed for PID {}: {}",
                            target_pid,
                            e
                        );
                        break;
                    }

                    retries = 0;
                    let fmt = CaptureFormat {
                        sample_rate: TARGET_SAMPLE_RATE,
                        channels: TARGET_CHANNELS,
                        kind: NativeSampleKind::F32,
                    };
                    if let Err(e) = run_capture_loop(
                        &client,
                        fmt,
                        &buf_bg,
                        origin_qpc,
                        &stop_bg,
                        DefaultDeviceWatch::None,
                        None,
                        None,
                    ) {
                        tracing::debug!(
                            "Process loopback for PID {} ended ({}); will retry if still active",
                            target_pid,
                            e
                        );
                        thread::sleep(Duration::from_millis(250));
                    }
                }
            })
            .ok();

        Self {
            pid: target_pid,
            stop,
            buffer,
            thread,
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn buffer(&self) -> &Arc<TimedPcmBuffer> {
        &self.buffer
    }
}

impl Drop for ProcessLoopbackHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn open_endpoint_device(
    is_capture: bool,
    requested: Option<&str>,
) -> Result<(IMMDevice, String, bool)> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .context("CoCreateInstance(MMDeviceEnumerator) failed")?;

        if let Some(req) = requested.map(str::trim).filter(|s| !s.is_empty()) {
            // 1. Try direct IMMDevice ID lookup.
            let h_id = HSTRING::from(req);
            if let Ok(dev) = enumerator.GetDevice(&h_id) {
                return Ok((dev, req.to_string(), false));
            }
            // 2. Try case-insensitive friendly name lookup (portable across device re-enumeration).
            if let Ok(devs) = enumerate_audio_devices(is_capture) {
                if let Some(matched) = devs
                    .into_iter()
                    .find(|d| d.name.eq_ignore_ascii_case(req))
                {
                    let mh = HSTRING::from(matched.id.as_str());
                    if let Ok(dev) = enumerator.GetDevice(&mh) {
                        return Ok((dev, matched.id, false));
                    }
                }
            }
            tracing::warn!(
                "Configured {} device '{}' unavailable, falling back to system default",
                if is_capture { "mic" } else { "output" },
                req
            );
        }

        let dev = if is_capture {
            enumerator
                .GetDefaultAudioEndpoint(eCapture, eCommunications)
                .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eConsole))
                .context("No active default microphone found")?
        } else {
            enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .or_else(|_| enumerator.GetDefaultAudioEndpoint(eRender, eCommunications))
                .context("No active default output device found")?
        };
        let pwstr = dev.GetId()?;
        let id = pwstr.to_string().unwrap_or_default();
        CoTaskMemFree(Some(pwstr.0 as *const c_void));
        Ok((dev, id, true))
    }
}

fn init_client_for_capture(
    client: &IAudioClient,
    extra_flags: u32,
) -> Result<CaptureFormat> {
    let target_wfx = make_target_float_waveformat();
    let auto_flags = extra_flags
        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    let auto_ok = unsafe {
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                auto_flags,
                WASAPI_BUFFER_100NS,
                0,
                &target_wfx,
                None,
            )
            .or_else(|_| client.Initialize(AUDCLNT_SHAREMODE_SHARED, auto_flags, 0, 0, &target_wfx, None))
            .is_ok()
    };
    if auto_ok {
        return Ok(CaptureFormat {
            sample_rate: TARGET_SAMPLE_RATE,
            channels: TARGET_CHANNELS,
            kind: NativeSampleKind::F32,
        });
    }

    // Fallback: open with the device's native mix format and convert in software.
    let mix_ptr = unsafe { client.GetMixFormat().context("GetMixFormat failed")? };
    let native_fmt = unsafe { parse_waveformat(&*mix_ptr) };
    let native_flags = extra_flags | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
    let res = unsafe {
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                native_flags,
                WASAPI_BUFFER_100NS,
                0,
                mix_ptr,
                None,
            )
            .or_else(|_| client.Initialize(AUDCLNT_SHAREMODE_SHARED, native_flags, 0, 0, mix_ptr, None))
    };
    unsafe {
        CoTaskMemFree(Some(mix_ptr as *const c_void));
    }
    res.context("Native IAudioClient::Initialize failed")?;
    Ok(native_fmt)
}

/// Manages live WASAPI microphone capture with automatic hot-plug, headset disconnect,
/// default-device switch recovery, and optional zero-lag noise gate / spectral noise suppression.
pub struct MicCaptureHandle {
    stop: Arc<AtomicBool>,
    buffer: Arc<TimedPcmBuffer>,
    thread: Option<JoinHandle<()>>,
}

impl MicCaptureHandle {
    pub fn spawn(device_id: Option<String>, origin_qpc: i64) -> Self {
        Self::spawn_with_dsp(device_id, origin_qpc, MicDspSettings::default())
    }

    pub fn spawn_with_dsp(
        device_id: Option<String>,
        origin_qpc: i64,
        dsp_settings: MicDspSettings,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let buffer = Arc::new(TimedPcmBuffer::new());
        let stop_bg = Arc::clone(&stop);
        let buf_bg = Arc::clone(&buffer);

        let thread = thread::Builder::new()
            .name("wasapi-mic-capture".to_string())
            .spawn(move || {
                let _com = ComInitGuard::init_mta();
                while !stop_bg.load(Ordering::Acquire) {
                    let (dev, active_id, using_default) =
                        match open_endpoint_device(true, device_id.as_deref()) {
                            Ok(v) => v,
                            Err(e) => {
                                tracing::debug!("Mic open waiting for device: {}", e);
                                for _ in 0..10 {
                                    if stop_bg.load(Ordering::Acquire) {
                                        return;
                                    }
                                    thread::sleep(Duration::from_millis(50));
                                }
                                continue;
                            }
                        };

                    let client = match unsafe { dev.Activate::<IAudioClient>(CLSCTX_ALL, None) } {
                        Ok(c) => c,
                        Err(e) => {
                            tracing::warn!("Mic IAudioClient activate failed: {}", e);
                            thread::sleep(Duration::from_millis(300));
                            continue;
                        }
                    };

                    let capture_fmt = match init_client_for_capture(&client, 0) {
                        Ok(f) => f,
                        Err(e) => {
                            tracing::warn!("Mic Initialize failed: {}", e);
                            thread::sleep(Duration::from_millis(300));
                            continue;
                        }
                    };

                    let mut dsp_chain = MicDspChain::new(dsp_settings);
                    let check_id = if using_default {
                        Some(active_id.as_str())
                    } else {
                        None
                    };
                    if let Err(e) = run_capture_loop(
                        &client,
                        capture_fmt,
                        &buf_bg,
                        origin_qpc,
                        &stop_bg,
                        DefaultDeviceWatch::Capture,
                        check_id,
                        Some(&mut dsp_chain),
                    ) {
                        tracing::info!("Mic capture interrupted ({}); recovering cleanly", e);
                        thread::sleep(Duration::from_millis(250));
                    }
                }
            })
            .ok();

        Self {
            stop,
            buffer,
            thread,
        }
    }

    pub fn buffer(&self) -> &Arc<TimedPcmBuffer> {
        &self.buffer
    }
}

impl Drop for MicCaptureHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Manages live WASAPI render endpoint loopback capture (used in `AllPcAudio` mode)
/// with automatic default-output switch and disconnect recovery.
pub struct RenderLoopbackHandle {
    stop: Arc<AtomicBool>,
    buffer: Arc<TimedPcmBuffer>,
    thread: Option<JoinHandle<()>>,
}

impl RenderLoopbackHandle {
    pub fn spawn(device_id: Option<String>, origin_qpc: i64) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let buffer = Arc::new(TimedPcmBuffer::new());
        let stop_bg = Arc::clone(&stop);
        let buf_bg = Arc::clone(&buffer);

        let thread = thread::Builder::new()
            .name("wasapi-render-loopback".to_string())
            .spawn(move || {
                let _com = ComInitGuard::init_mta();
                while !stop_bg.load(Ordering::Acquire) {
                    let (dev, active_id, using_default) =
                        match open_endpoint_device(false, device_id.as_deref()) {
                            Ok(v) => v,
                            Err(e) => {
                                tracing::debug!("Render loopback waiting for output device: {}", e);
                                for _ in 0..10 {
                                    if stop_bg.load(Ordering::Acquire) {
                                        return;
                                    }
                                    thread::sleep(Duration::from_millis(50));
                                }
                                continue;
                            }
                        };

                    let client = match unsafe { dev.Activate::<IAudioClient>(CLSCTX_ALL, None) } {
                        Ok(c) => c,
                        Err(e) => {
                            tracing::warn!("Render loopback IAudioClient activate failed: {}", e);
                            thread::sleep(Duration::from_millis(300));
                            continue;
                        }
                    };

                    let capture_fmt =
                        match init_client_for_capture(&client, AUDCLNT_STREAMFLAGS_LOOPBACK) {
                            Ok(f) => f,
                            Err(e) => {
                                tracing::warn!("Render loopback Initialize failed: {}", e);
                                thread::sleep(Duration::from_millis(300));
                                continue;
                            }
                        };

                    let check_id = if using_default {
                        Some(active_id.as_str())
                    } else {
                        None
                    };
                    if let Err(e) = run_capture_loop(
                        &client,
                        capture_fmt,
                        &buf_bg,
                        origin_qpc,
                        &stop_bg,
                        DefaultDeviceWatch::Render,
                        check_id,
                        None,
                    ) {
                        tracing::info!("Render loopback interrupted ({}); recovering cleanly", e);
                        thread::sleep(Duration::from_millis(250));
                    }
                }
            })
            .ok();

        Self {
            stop,
            buffer,
            thread,
        }
    }

    pub fn buffer(&self) -> &Arc<TimedPcmBuffer> {
        &self.buffer
    }
}

impl Drop for RenderLoopbackHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
