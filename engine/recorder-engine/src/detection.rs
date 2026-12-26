use parking_lot::Mutex;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::OnceLock;
use std::thread::{self, JoinHandle};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, PostThreadMessageW, TranslateMessage, EVENT_OBJECT_DESTROY,
    EVENT_OBJECT_NAMECHANGE, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND,
    EVENT_SYSTEM_MINIMIZESTART, MSG, OBJID_WINDOW, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS, WM_QUIT,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowEventKind {
    ForegroundChanged,
    MinimizeStart,
    MinimizeEnd,
    WindowDestroyed,
    TitleChanged,
}

#[derive(Debug, Clone, Copy)]
pub struct WindowEvent {
    pub kind: WindowEventKind,
    pub hwnd_raw: isize,
}

static EVENT_TX: OnceLock<Mutex<Option<Sender<WindowEvent>>>> = OnceLock::new();

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if hwnd.0.is_null() {
        return;
    }
    // Filter object events strictly to top-level window objects (not child controls).
    if (event == EVENT_OBJECT_DESTROY || event == EVENT_OBJECT_NAMECHANGE)
        && (id_object != OBJID_WINDOW.0 || id_child != 0)
    {
        return;
    }
    let kind = match event {
        EVENT_SYSTEM_FOREGROUND => WindowEventKind::ForegroundChanged,
        EVENT_SYSTEM_MINIMIZESTART => WindowEventKind::MinimizeStart,
        EVENT_SYSTEM_MINIMIZEEND => WindowEventKind::MinimizeEnd,
        EVENT_OBJECT_DESTROY => WindowEventKind::WindowDestroyed,
        EVENT_OBJECT_NAMECHANGE => WindowEventKind::TitleChanged,
        _ => return,
    };

    if let Some(slot) = EVENT_TX.get() {
        if let Some(tx) = slot.lock().as_ref() {
            let _ = tx.send(WindowEvent {
                kind,
                hwnd_raw: hwnd.0 as isize,
            });
        }
    }
}

/// Event-driven Win32 window watcher backed by `SetWinEventHook` (zero polling, anti-cheat safe).
pub struct WinEventWatcher {
    rx: Receiver<WindowEvent>,
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl WinEventWatcher {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel();
        let slot = EVENT_TX.get_or_init(|| Mutex::new(None));
        *slot.lock() = Some(tx);

        let (tid_tx, tid_rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("win-event-hook".to_string())
            .spawn(move || unsafe {
                let tid = windows::Win32::System::Threading::GetCurrentThreadId();
                let _ = tid_tx.send(tid);

                let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
                let h1 = SetWinEventHook(
                    EVENT_SYSTEM_FOREGROUND,
                    EVENT_SYSTEM_FOREGROUND,
                    None,
                    Some(win_event_proc),
                    0,
                    0,
                    flags,
                );
                let h2 = SetWinEventHook(
                    EVENT_SYSTEM_MINIMIZESTART,
                    EVENT_SYSTEM_MINIMIZEEND,
                    None,
                    Some(win_event_proc),
                    0,
                    0,
                    flags,
                );
                let h3 = SetWinEventHook(
                    EVENT_OBJECT_DESTROY,
                    EVENT_OBJECT_DESTROY,
                    None,
                    Some(win_event_proc),
                    0,
                    0,
                    flags,
                );
                let h4 = SetWinEventHook(
                    EVENT_OBJECT_NAMECHANGE,
                    EVENT_OBJECT_NAMECHANGE,
                    None,
                    Some(win_event_proc),
                    0,
                    0,
                    flags,
                );

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                if !h1.0.is_null() {
                    let _ = UnhookWinEvent(h1);
                }
                if !h2.0.is_null() {
                    let _ = UnhookWinEvent(h2);
                }
                if !h3.0.is_null() {
                    let _ = UnhookWinEvent(h3);
                }
                if !h4.0.is_null() {
                    let _ = UnhookWinEvent(h4);
                }
            })
            .ok();

        let thread_id = tid_rx.recv().unwrap_or(0);
        Self {
            rx,
            thread_id,
            thread,
        }
    }

    pub fn try_recv(&self) -> Option<WindowEvent> {
        self.rx.try_recv().ok()
    }

    pub fn drain_events(&self) -> Vec<WindowEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        out
    }
}

impl Drop for WinEventWatcher {
    fn drop(&mut self) {
        if let Some(slot) = EVENT_TX.get() {
            *slot.lock() = None;
        }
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
