use parking_lot::Mutex;
use recorder_core::ClipHotkeyBinding;
use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, PostThreadMessageW, TranslateMessage, MSG, WM_HOTKEY, WM_QUIT,
    WM_USER,
};
use windows_core::PCWSTR;

const WM_RELOAD_HOTKEYS: u32 = WM_USER + 42;

#[derive(Debug, Clone)]
pub struct HotkeyTrigger {
    pub duration_secs: u32,
    pub display: String,
}

#[derive(Debug, Clone)]
pub struct HotkeyRegistrationStatus {
    pub duration_secs: u32,
    pub display: String,
    pub registered: bool,
}

/// Manages anti-cheat-safe global Win32 hotkeys (`RegisterHotKey` — zero keyboard hooks)
/// for all preset clip lengths (15s, 30s, 1m, 2m, 5m).
pub struct GlobalHotkeyManager {
    rx: Receiver<HotkeyTrigger>,
    desired: Arc<Mutex<Vec<ClipHotkeyBinding>>>,
    statuses: Arc<Mutex<Vec<HotkeyRegistrationStatus>>>,
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl GlobalHotkeyManager {
    pub fn start(initial_bindings: Vec<ClipHotkeyBinding>) -> Self {
        let (tx, rx) = mpsc::channel();
        let desired = Arc::new(Mutex::new(initial_bindings));
        let statuses = Arc::new(Mutex::new(Vec::new()));

        let desired_bg = Arc::clone(&desired);
        let statuses_bg = Arc::clone(&statuses);
        let (tid_tx, tid_rx) = mpsc::channel();

        let thread = thread::Builder::new()
            .name("global-hotkeys".to_string())
            .spawn(move || unsafe {
                let tid = windows::Win32::System::Threading::GetCurrentThreadId();
                let _ = tid_tx.send(tid);

                let mut active_map: HashMap<i32, ClipHotkeyBinding> = HashMap::new();
                register_all(&desired_bg.lock(), &mut active_map, &statuses_bg);

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    if msg.message == WM_HOTKEY {
                        let id = msg.wParam.0 as i32;
                        if let Some(binding) = active_map.get(&id) {
                            let _ = tx.send(HotkeyTrigger {
                                duration_secs: binding.duration_secs,
                                display: binding.display.clone(),
                            });
                        }
                    } else if msg.message == WM_RELOAD_HOTKEYS {
                        unregister_all(&mut active_map);
                        register_all(&desired_bg.lock(), &mut active_map, &statuses_bg);
                    } else {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }

                unregister_all(&mut active_map);
            })
            .ok();

        let thread_id = tid_rx.recv().unwrap_or(0);
        Self {
            rx,
            desired,
            statuses,
            thread_id,
            thread,
        }
    }

    pub fn update_bindings(&self, bindings: Vec<ClipHotkeyBinding>) {
        *self.desired.lock() = bindings;
        if self.thread_id != 0 {
            unsafe {
                let _ = PostThreadMessageW(
                    self.thread_id,
                    WM_RELOAD_HOTKEYS,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    pub fn registration_statuses(&self) -> Vec<HotkeyRegistrationStatus> {
        self.statuses.lock().clone()
    }

    pub fn drain_triggers(&self) -> Vec<HotkeyTrigger> {
        let mut out = Vec::new();
        while let Ok(t) = self.rx.try_recv() {
            out.push(t);
        }
        out
    }
}

impl Drop for GlobalHotkeyManager {
    fn drop(&mut self) {
        if self.thread_id != 0 {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

unsafe fn unregister_all(active_map: &mut HashMap<i32, ClipHotkeyBinding>) {
    for &id in active_map.keys() {
        let _ = UnregisterHotKey(None, id);
    }
    active_map.clear();
}

unsafe fn register_all(
    bindings: &[ClipHotkeyBinding],
    active_map: &mut HashMap<i32, ClipHotkeyBinding>,
    statuses: &Mutex<Vec<HotkeyRegistrationStatus>>,
) {
    let mut stat_list = Vec::with_capacity(bindings.len());
    for (idx, b) in bindings.iter().enumerate() {
        if !b.enabled || b.vk_code == 0 {
            stat_list.push(HotkeyRegistrationStatus {
                duration_secs: b.duration_secs,
                display: b.display.clone(),
                registered: false,
            });
            continue;
        }
        let id = 1000 + idx as i32;
        let mods = HOT_KEY_MODIFIERS(b.modifiers | MOD_NOREPEAT.0);
        let ok = RegisterHotKey(None, id, mods, b.vk_code).is_ok();
        if ok {
            active_map.insert(id, b.clone());
        } else {
            tracing::warn!(
                "Failed to register global hotkey {} ({}s) - may already be bound by another app",
                b.display,
                b.duration_secs
            );
        }
        stat_list.push(HotkeyRegistrationStatus {
            duration_secs: b.duration_secs,
            display: b.display.clone(),
            registered: ok,
        });
    }
    *statuses.lock() = stat_list;
}

/// Plays a subtle, soft in-memory synthesized two-tone confirmation chime asynchronously.
pub fn play_clip_saved_chime() {
    static CHIME_WAV: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    let wav = CHIME_WAV.get_or_init(build_soft_chime_wav);
    unsafe {
        let _ = PlaySoundW(
            PCWSTR(wav.as_ptr() as *const u16),
            None,
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
        );
    }
}

fn build_soft_chime_wav() -> Vec<u8> {
    let sr: u32 = 44_100;
    let total_samples = (sr as f32 * 0.16) as usize; // 160 ms crisp two-note chime
    let data_bytes = (total_samples * 2) as u32;
    let mut buf = Vec::with_capacity(44 + data_bytes as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
    buf.extend_from_slice(&1u16.to_le_bytes()); // Mono
    buf.extend_from_slice(&sr.to_le_bytes());
    buf.extend_from_slice(&(sr * 2).to_le_bytes());
    buf.extend_from_slice(&2u16.to_le_bytes());
    buf.extend_from_slice(&16u16.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_bytes.to_le_bytes());

    for i in 0..total_samples {
        let t = i as f32 / sr as f32;
        let freq = if t < 0.075 { 659.25 } else { 987.77 }; // E5 -> B5 gentle fifth
        let local_t = if t < 0.075 { t } else { t - 0.075 };
        let env = (local_t * 140.0).min(1.0) * (-local_t * 24.0).exp();
        let s = (2.0 * std::f32::consts::PI * freq * t).sin() * env * 0.14;
        let sample_i16 = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
        buf.extend_from_slice(&sample_i16.to_le_bytes());
    }
    buf
}
