use parking_lot::Mutex;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::OnceLock;
use std::thread::{self, JoinHandle};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{
    WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, PostMessageW,
    PostQuitMessage, RegisterClassW, TranslateMessage, MSG, PBT_APMRESUMEAUTOMATIC,
    PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, WM_DESTROY, WM_DEVICECHANGE, WM_DISPLAYCHANGE,
    WM_POWERBROADCAST, WM_WTSSESSION_CHANGE, WNDCLASSW, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};
use windows_core::PCWSTR;

const DBT_DEVICEARRIVAL: usize = 0x8000;
const DBT_DEVICEREMOVECOMPLETE: usize = 0x8004;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemEvent {
    SleepSuspend,
    SleepResume,
    SessionLocked,
    SessionUnlocked,
    DisplayChanged,
    DeviceArrived,
    DeviceRemoved,
}

static SYS_EVENT_TX: OnceLock<Mutex<Option<Sender<SystemEvent>>>> = OnceLock::new();

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn emit(ev: SystemEvent) {
    if let Some(slot) = SYS_EVENT_TX.get() {
        if let Some(tx) = slot.lock().as_ref() {
            let _ = tx.send(ev);
        }
    }
}

unsafe extern "system" fn power_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_POWERBROADCAST => {
            let code = wparam.0 as u32;
            if code == PBT_APMSUSPEND {
                emit(SystemEvent::SleepSuspend);
            } else if code == PBT_APMRESUMEAUTOMATIC || code == PBT_APMRESUMESUSPEND {
                emit(SystemEvent::SleepResume);
            }
            LRESULT(1)
        }
        WM_WTSSESSION_CHANGE => {
            let code = wparam.0 as u32;
            if code == WTS_SESSION_LOCK {
                emit(SystemEvent::SessionLocked);
            } else if code == WTS_SESSION_UNLOCK {
                emit(SystemEvent::SessionUnlocked);
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            emit(SystemEvent::DisplayChanged);
            LRESULT(0)
        }
        WM_DEVICECHANGE => {
            if wparam.0 == DBT_DEVICEARRIVAL {
                emit(SystemEvent::DeviceArrived);
            } else if wparam.0 == DBT_DEVICEREMOVECOMPLETE {
                emit(SystemEvent::DeviceRemoved);
            }
            LRESULT(1)
        }
        WM_DESTROY => {
            let _ = WTSUnRegisterSessionNotification(hwnd);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Monitors Windows power (sleep/resume), lock screen (WTS), display resolution/monitor changes,
/// and removable drive (USB) connect/disconnect notifications so the recorder recovers gracefully.
pub struct SystemEventWatcher {
    rx: Receiver<SystemEvent>,
    hwnd_raw: isize,
    thread: Option<JoinHandle<()>>,
}

impl SystemEventWatcher {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel();
        let slot = SYS_EVENT_TX.get_or_init(|| Mutex::new(None));
        *slot.lock() = Some(tx);

        let (hwnd_tx, hwnd_rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("system-power-events".to_string())
            .spawn(move || unsafe {
                let hinst = GetModuleHandleW(None).unwrap_or_default();
                let class_name = to_wide_null("GameRecorderSystemEventWnd");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(power_wnd_proc),
                    hInstance: hinst.into(),
                    lpszClassName: PCWSTR(class_name.as_ptr()),
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);

                // Must be a top-level hidden window (not HWND_MESSAGE) so it receives broadcast
                // WM_POWERBROADCAST, WM_DISPLAYCHANGE, and WM_DEVICECHANGE messages!
                let Ok(hwnd) = CreateWindowExW(
                    Default::default(),
                    PCWSTR(class_name.as_ptr()),
                    PCWSTR(class_name.as_ptr()),
                    Default::default(),
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    Some(hinst.into()),
                    None,
                ) else {
                    let _ = hwnd_tx.send(0isize);
                    return;
                };

                let _ = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION);
                let _ = hwnd_tx.send(hwnd.0 as isize);

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            })
            .ok();

        let hwnd_raw = hwnd_rx.recv().unwrap_or(0);
        Self {
            rx,
            hwnd_raw,
            thread,
        }
    }

    pub fn drain_events(&self) -> Vec<SystemEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        out
    }
}

impl Drop for SystemEventWatcher {
    fn drop(&mut self) {
        if let Some(slot) = SYS_EVENT_TX.get() {
            *slot.lock() = None;
        }
        if self.hwnd_raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.hwnd_raw as *mut _)),
                    WM_DESTROY,
                    WPARAM(0),
                    LPARAM(0),
                );
                let _ = DestroyWindow(HWND(self.hwnd_raw as *mut _));
            }
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
