use parking_lot::Mutex;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIIF_INFO, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    GetSystemMetrics, PostMessageW, PostQuitMessage, RegisterClassW, SetForegroundWindow,
    TrackPopupMenu, TranslateMessage, HICON, ICONINFO, MF_CHECKED, MF_GRAYED, MF_SEPARATOR,
    MF_STRING, MF_UNCHECKED, MSG, SM_CXSMICON, TPM_BOTTOMALIGN, TPM_LEFTALIGN, WM_COMMAND,
    WM_DESTROY, WM_LBUTTONDBLCLK, WM_RBUTTONUP, WM_USER, WNDCLASSW,
};
use windows_core::PCWSTR;

const WM_TRAY_ICON: u32 = WM_USER + 100;
const WM_TRAY_UPDATE: u32 = WM_USER + 101;
const WM_TRAY_BALLOON: u32 = WM_USER + 102;
const TRAY_UID: u32 = 0x5245;

const CMD_OPEN_UI: usize = 1001;
const CMD_TOGGLE_RECORD: usize = 1002;
const CMD_CLIP_15: usize = 1010;
const CMD_CLIP_30: usize = 1011;
const CMD_CLIP_60: usize = 1012;
const CMD_CLIP_120: usize = 1013;
const CMD_CLIP_300: usize = 1014;
const CMD_TOGGLE_DESKTOP: usize = 1020;
const CMD_TOGGLE_OVERLAYS: usize = 1021;
const CMD_TOGGLE_KB_OVERLAY: usize = 1022;
const CMD_TOGGLE_KB_ON_SCREEN: usize = 1023;
const CMD_EXIT_APP: usize = 1099;

#[derive(Debug, Clone)]
pub enum TrayCommand {
    OpenApp,
    ToggleRecording,
    SaveClip(u32),
    ToggleDesktopMode,
    ToggleOverlays,
    ToggleKeyboardOverlay,
    ToggleKeyboardOnScreen,
    ExitApp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrayIconState {
    #[default]
    Idle,
    Recording,
    Clipping,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TrayVisualState {
    pub is_recording: bool,
    pub icon_state: TrayIconState,
    pub tooltip: String,
    pub desktop_fallback_enabled: bool,
    pub include_overlays: bool,
    pub kb_overlay_enabled: bool,
    pub kb_show_on_screen: bool,
}

struct SharedTrayState {
    visual: Mutex<TrayVisualState>,
    balloon: Mutex<Option<(String, String)>>,
    tx: Mutex<Option<Sender<TrayCommand>>>,
}

static SHARED_TRAY: OnceLock<Arc<SharedTrayState>> = OnceLock::new();

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn copy_wide_fixed<const N: usize>(dst: &mut [u16; N], text: &str) {
    dst.fill(0);
    for (i, ch) in text.encode_utf16().take(N.saturating_sub(1)).enumerate() {
        dst[i] = ch;
    }
}

const TRAY_IDLE_16: &[u8] = include_bytes!("../../../assets/tray_idle_16.bgra");
const TRAY_IDLE_24: &[u8] = include_bytes!("../../../assets/tray_idle_24.bgra");
const TRAY_IDLE_32: &[u8] = include_bytes!("../../../assets/tray_idle_32.bgra");
const TRAY_REC_16: &[u8] = include_bytes!("../../../assets/tray_recording_16.bgra");
const TRAY_REC_24: &[u8] = include_bytes!("../../../assets/tray_recording_24.bgra");
const TRAY_REC_32: &[u8] = include_bytes!("../../../assets/tray_recording_32.bgra");
const TRAY_CLIP_16: &[u8] = include_bytes!("../../../assets/tray_clipping_16.bgra");
const TRAY_CLIP_24: &[u8] = include_bytes!("../../../assets/tray_clipping_24.bgra");
const TRAY_CLIP_32: &[u8] = include_bytes!("../../../assets/tray_clipping_32.bgra");

/// Creates a DPI-appropriate Afterimage tray icon from embedded pixel-tuned BGRA assets.
unsafe fn create_tray_icon(state: TrayIconState) -> HICON {
    let sm_cx = GetSystemMetrics(SM_CXSMICON);
    let (dim, bgra): (i32, &[u8]) = if sm_cx <= 18 {
        (
            16,
            match state {
                TrayIconState::Idle => TRAY_IDLE_16,
                TrayIconState::Recording => TRAY_REC_16,
                TrayIconState::Clipping => TRAY_CLIP_16,
            },
        )
    } else if sm_cx <= 26 {
        (
            24,
            match state {
                TrayIconState::Idle => TRAY_IDLE_24,
                TrayIconState::Recording => TRAY_REC_24,
                TrayIconState::Clipping => TRAY_CLIP_24,
            },
        )
    } else {
        (
            32,
            match state {
                TrayIconState::Idle => TRAY_IDLE_32,
                TrayIconState::Recording => TRAY_REC_32,
                TrayIconState::Clipping => TRAY_CLIP_32,
            },
        )
    };

    let color_bmp = CreateBitmap(dim, dim, 1, 32, Some(bgra.as_ptr() as *const _));
    // Win32 CreateBitmap expects 1bpp scanlines padded to 16-bit WORD boundaries.
    let stride_bytes = (((dim + 15) / 16) * 2) as usize;
    let mask_bytes = vec![0u8; stride_bytes * dim as usize];
    let mask_bmp = CreateBitmap(dim, dim, 1, 1, Some(mask_bytes.as_ptr() as *const _));

    let ii = ICONINFO {
        fIcon: true.into(),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask_bmp,
        hbmColor: color_bmp,
    };
    let hicon = CreateIconIndirect(&ii).unwrap_or_default();
    let _ = DeleteObject(color_bmp.into());
    let _ = DeleteObject(mask_bmp.into());
    hicon
}

struct TrayIcons {
    idle_raw: isize,
    recording_raw: isize,
    clipping_raw: isize,
}

static TRAY_ICONS: OnceLock<Mutex<Option<TrayIcons>>> = OnceLock::new();

unsafe fn tray_icon_handle(state: TrayIconState) -> HICON {
    let slot = TRAY_ICONS.get_or_init(|| {
        Mutex::new(Some(TrayIcons {
            idle_raw: create_tray_icon(TrayIconState::Idle).0 as isize,
            recording_raw: create_tray_icon(TrayIconState::Recording).0 as isize,
            clipping_raw: create_tray_icon(TrayIconState::Clipping).0 as isize,
        }))
    });
    if let Some(icons) = slot.lock().as_ref() {
        let raw = match state {
            TrayIconState::Idle => icons.idle_raw,
            TrayIconState::Recording => icons.recording_raw,
            TrayIconState::Clipping => icons.clipping_raw,
        };
        HICON(raw as *mut _)
    } else {
        HICON::default()
    }
}

unsafe fn show_tray_context_menu(hwnd: HWND) {
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };
    let vis = SHARED_TRAY
        .get()
        .map(|s| s.visual.lock().clone())
        .unwrap_or_default();

    let add_item = |id: usize, label: &str, checked: Option<bool>, enabled: bool| {
        let wide = to_wide_null(label);
        let mut flags = MF_STRING;
        if let Some(c) = checked {
            flags |= if c { MF_CHECKED } else { MF_UNCHECKED };
        }
        if !enabled {
            flags |= MF_GRAYED;
        }
        let _ = AppendMenuW(menu, flags, id, PCWSTR(wide.as_ptr()));
    };

    add_item(CMD_OPEN_UI, "Open Afterimage", None, true);
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    add_item(
        CMD_TOGGLE_RECORD,
        if vis.is_recording {
            "Stop Recording"
        } else {
            "Start Desktop Recording"
        },
        None,
        true,
    );
    add_item(CMD_CLIP_15, "Save Clip (15s)", None, true);
    add_item(CMD_CLIP_30, "Save Clip (30s)", None, true);
    add_item(CMD_CLIP_60, "Save Clip (1m)", None, true);
    add_item(CMD_CLIP_120, "Save Clip (2m)", None, true);
    add_item(CMD_CLIP_300, "Save Clip (5m)", None, true);
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    add_item(
        CMD_TOGGLE_DESKTOP,
        "Auto Desktop Fallback",
        Some(vis.desktop_fallback_enabled),
        true,
    );
    add_item(
        CMD_TOGGLE_OVERLAYS,
        "Include Third-Party Overlays",
        Some(vis.include_overlays),
        true,
    );
    add_item(
        CMD_TOGGLE_KB_OVERLAY,
        "Keyboard & Mouse Overlay",
        Some(vis.kb_overlay_enabled),
        true,
    );
    add_item(
        CMD_TOGGLE_KB_ON_SCREEN,
        "    Show Overlay in Game",
        Some(vis.kb_overlay_enabled && vis.kb_show_on_screen),
        vis.kb_overlay_enabled,
    );
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    add_item(CMD_EXIT_APP, "Exit Afterimage", None, true);

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let _ = TrackPopupMenu(menu, TPM_BOTTOMALIGN | TPM_LEFTALIGN, pt.x, pt.y, Some(0), hwnd, None);
    let _ = DestroyMenu(menu);
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TRAY_ICON => {
            let ev = (lparam.0 & 0xFFFF) as u32;
            if ev == WM_RBUTTONUP {
                show_tray_context_menu(hwnd);
            } else if ev == WM_LBUTTONDBLCLK {
                if let Some(shared) = SHARED_TRAY.get() {
                    if let Some(tx) = shared.tx.lock().as_ref() {
                        let _ = tx.send(TrayCommand::OpenApp);
                    }
                }
            }
            LRESULT(0)
        }
        WM_TRAY_UPDATE => {
            if let Some(shared) = SHARED_TRAY.get() {
                let vis = shared.visual.lock().clone();
                let mut nid = NOTIFYICONDATAW::default();
                nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
                nid.hWnd = hwnd;
                nid.uID = TRAY_UID;
                nid.uFlags = NIF_ICON | NIF_TIP;
                nid.hIcon = tray_icon_handle(vis.icon_state);
                copy_wide_fixed(&mut nid.szTip, &vis.tooltip);
                let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
            }
            LRESULT(0)
        }
        WM_TRAY_BALLOON => {
            if let Some(shared) = SHARED_TRAY.get() {
                if let Some((title, body)) = shared.balloon.lock().take() {
                    let mut nid = NOTIFYICONDATAW::default();
                    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
                    nid.hWnd = hwnd;
                    nid.uID = TRAY_UID;
                    nid.uFlags = NIF_INFO;
                    nid.dwInfoFlags = NIIF_INFO;
                    copy_wide_fixed(&mut nid.szInfoTitle, &title);
                    copy_wide_fixed(&mut nid.szInfo, &body);
                    let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
                }
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd_id = wparam.0 & 0xFFFF;
            let cmd = match cmd_id {
                CMD_OPEN_UI => Some(TrayCommand::OpenApp),
                CMD_TOGGLE_RECORD => Some(TrayCommand::ToggleRecording),
                CMD_CLIP_15 => Some(TrayCommand::SaveClip(15)),
                CMD_CLIP_30 => Some(TrayCommand::SaveClip(30)),
                CMD_CLIP_60 => Some(TrayCommand::SaveClip(60)),
                CMD_CLIP_120 => Some(TrayCommand::SaveClip(120)),
                CMD_CLIP_300 => Some(TrayCommand::SaveClip(300)),
                CMD_TOGGLE_DESKTOP => Some(TrayCommand::ToggleDesktopMode),
                CMD_TOGGLE_OVERLAYS => Some(TrayCommand::ToggleOverlays),
                CMD_TOGGLE_KB_OVERLAY => Some(TrayCommand::ToggleKeyboardOverlay),
                CMD_TOGGLE_KB_ON_SCREEN => Some(TrayCommand::ToggleKeyboardOnScreen),
                CMD_EXIT_APP => Some(TrayCommand::ExitApp),
                _ => None,
            };
            if let Some(c) = cmd {
                if let Some(shared) = SHARED_TRAY.get() {
                    if let Some(tx) = shared.tx.lock().as_ref() {
                        let _ = tx.send(c);
                    }
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            let mut nid = NOTIFYICONDATAW::default();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = TRAY_UID;
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Manages the persistent Windows System Tray icon for `afterimage-engine.exe`.
pub struct TrayController {
    rx: Receiver<TrayCommand>,
    hwnd_raw: isize,
    thread: Option<JoinHandle<()>>,
}

impl TrayController {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel();
        let shared = SHARED_TRAY.get_or_init(|| {
            Arc::new(SharedTrayState {
                visual: Mutex::new(TrayVisualState {
                    is_recording: false,
                    icon_state: TrayIconState::Idle,
                    tooltip: "Afterimage — Ready".to_string(),
                    desktop_fallback_enabled: false,
                    include_overlays: false,
                    kb_overlay_enabled: false,
                    kb_show_on_screen: false,
                }),
                balloon: Mutex::new(None),
                tx: Mutex::new(None),
            })
        });
        *shared.tx.lock() = Some(tx);

        let (hwnd_tx, hwnd_rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("tray-icon-thread".to_string())
            .spawn(move || unsafe {
                let hinstance = GetModuleHandleW(None).unwrap_or_default();
                let class_name = to_wide_null("AfterimageTrayHiddenWnd");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(tray_wnd_proc),
                    hInstance: hinstance.into(),
                    lpszClassName: PCWSTR(class_name.as_ptr()),
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);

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
                    Some(hinstance.into()),
                    None,
                ) else {
                    let _ = hwnd_tx.send(0isize);
                    return;
                };

                let mut nid = NOTIFYICONDATAW::default();
                nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
                nid.hWnd = hwnd;
                nid.uID = TRAY_UID;
                nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
                nid.uCallbackMessage = WM_TRAY_ICON;
                nid.hIcon = tray_icon_handle(TrayIconState::Idle);
                copy_wide_fixed(&mut nid.szTip, "Afterimage — Ready");
                let _ = Shell_NotifyIconW(NIM_ADD, &nid);

                let _ = hwnd_tx.send(hwnd.0 as isize);

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                if let Some(slot) = TRAY_ICONS.get() {
                    if let Some(icons) = slot.lock().take() {
                        let _ = DestroyIcon(HICON(icons.idle_raw as *mut _));
                        let _ = DestroyIcon(HICON(icons.recording_raw as *mut _));
                        let _ = DestroyIcon(HICON(icons.clipping_raw as *mut _));
                    }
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

    pub fn update_state(&self, state: TrayVisualState) {
        if let Some(shared) = SHARED_TRAY.get() {
            *shared.visual.lock() = state;
        }
        if self.hwnd_raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.hwnd_raw as *mut _)),
                    WM_TRAY_UPDATE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    pub fn show_balloon(&self, title: &str, body: &str) {
        if let Some(shared) = SHARED_TRAY.get() {
            *shared.balloon.lock() = Some((title.to_string(), body.to_string()));
        }
        if self.hwnd_raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.hwnd_raw as *mut _)),
                    WM_TRAY_BALLOON,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    pub fn drain_commands(&self) -> Vec<TrayCommand> {
        let mut out = Vec::new();
        while let Ok(c) = self.rx.try_recv() {
            out.push(c);
        }
        out
    }
}

impl Drop for TrayController {
    fn drop(&mut self) {
        if let Some(shared) = SHARED_TRAY.get() {
            *shared.tx.lock() = None;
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
