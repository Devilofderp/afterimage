use crate::d3d11::GpuContext;
use anyhow::{anyhow, Context, Result};
use parking_lot::Mutex;
use recorder_core::{KeyboardOverlayConfig, KeyboardOverlayStyle};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread::{self, JoinHandle};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11BlendState, ID3D11PixelShader, ID3D11RenderTargetView, ID3D11SamplerState,
    ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE,
    D3D11_BLEND_OP_ADD, D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_COMPARISON_NEVER, D3D11_FILTER_MIN_MAG_MIP_LINEAR,
    D3D11_RENDER_TARGET_BLEND_DESC, D3D11_SAMPLER_DESC, D3D11_TEXTURE2D_DESC,
    D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, AC_SRC_ALPHA,
    AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE,
    RAWINPUTHEADER, RIDEV_INPUTSINK, RID_INPUT, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetSystemMetrics, GetWindowDisplayAffinity, PostMessageW, PostQuitMessage, RegisterClassW,
    SetWindowDisplayAffinity, ShowWindow, TranslateMessage, UpdateLayeredWindow, HWND_MESSAGE,
    MSG, RI_KEY_BREAK, RI_MOUSE_LEFT_BUTTON_DOWN, RI_MOUSE_LEFT_BUTTON_UP,
    RI_MOUSE_MIDDLE_BUTTON_DOWN, RI_MOUSE_MIDDLE_BUTTON_UP, RI_MOUSE_RIGHT_BUTTON_DOWN,
    RI_MOUSE_RIGHT_BUTTON_UP, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA,
    WDA_EXCLUDEFROMCAPTURE, WM_DESTROY, WM_INPUT, WM_USER, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows_core::{PCSTR, PCWSTR};

// Bitmask indices for the live pressed-key state (held strictly in volatile RAM, never logged or saved).
pub const KEY_BIT_TAB: u64 = 1 << 0;
pub const KEY_BIT_Q: u64 = 1 << 1;
pub const KEY_BIT_W: u64 = 1 << 2;
pub const KEY_BIT_E: u64 = 1 << 3;
pub const KEY_BIT_R: u64 = 1 << 4;
pub const KEY_BIT_F: u64 = 1 << 5;
pub const KEY_BIT_SHIFT: u64 = 1 << 6;
pub const KEY_BIT_A: u64 = 1 << 7;
pub const KEY_BIT_S: u64 = 1 << 8;
pub const KEY_BIT_D: u64 = 1 << 9;
pub const KEY_BIT_CTRL: u64 = 1 << 10;
pub const KEY_BIT_SPACE: u64 = 1 << 11;
pub const KEY_BIT_LMB: u64 = 1 << 12;
pub const KEY_BIT_RMB: u64 = 1 << 13;
pub const KEY_BIT_MMB: u64 = 1 << 14;

fn vk_to_key_bit(vk: u16) -> u64 {
    match vk {
        0x09 => KEY_BIT_TAB,
        0x51 => KEY_BIT_Q,
        0x57 => KEY_BIT_W,
        0x45 => KEY_BIT_E,
        0x52 => KEY_BIT_R,
        0x46 => KEY_BIT_F,
        0x10 | 0xA0 | 0xA1 => KEY_BIT_SHIFT,
        0x41 => KEY_BIT_A,
        0x53 => KEY_BIT_S,
        0x44 => KEY_BIT_D,
        0x11 | 0xA2 | 0xA3 => KEY_BIT_CTRL,
        0x20 => KEY_BIT_SPACE,
        _ => 0,
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Shared volatile bitmask updated via Windows Raw Input (`RIDEV_INPUTSINK` — zero hooks, zero logging).
static LIVE_KEY_MASK: AtomicU64 = AtomicU64::new(0);
static SYNTHETIC_TEST_MASK: AtomicU64 = AtomicU64::new(0);

pub fn current_pressed_key_mask() -> u64 {
    LIVE_KEY_MASK.load(Ordering::Acquire) | SYNTHETIC_TEST_MASK.load(Ordering::Acquire)
}

/// Sets a temporary synthetic key mask for automated Phase 7 rendering verification.
pub fn set_synthetic_key_mask_for_test(mask: u64) {
    SYNTHETIC_TEST_MASK.store(mask, Ordering::Release);
}

unsafe extern "system" fn raw_input_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_INPUT {
        let mut size: u32 = 0;
        let header_size = std::mem::size_of::<RAWINPUTHEADER>() as u32;
        let _ = GetRawInputData(
            HRAWINPUT(lparam.0 as *mut _),
            RID_INPUT,
            None,
            &mut size,
            header_size,
        );
        if size > 0 && size <= 512 {
            let mut buf = vec![0u8; size as usize];
            let got = GetRawInputData(
                HRAWINPUT(lparam.0 as *mut _),
                RID_INPUT,
                Some(buf.as_mut_ptr() as *mut _),
                &mut size,
                header_size,
            );
            if got != u32::MAX && (got as usize) >= std::mem::size_of::<RAWINPUTHEADER>() {
                let raw = &*(buf.as_ptr() as *const RAWINPUT);
                if raw.header.dwType == RIM_TYPEKEYBOARD.0 {
                    let kb = raw.data.keyboard;
                    let bit = vk_to_key_bit(kb.VKey);
                    if bit != 0 {
                        let is_up = (kb.Flags as u32 & RI_KEY_BREAK) != 0;
                        if is_up {
                            LIVE_KEY_MASK.fetch_and(!bit, Ordering::AcqRel);
                        } else {
                            LIVE_KEY_MASK.fetch_or(bit, Ordering::AcqRel);
                        }
                    }
                } else if raw.header.dwType == RIM_TYPEMOUSE.0 {
                    let flags = raw.data.mouse.Anonymous.Anonymous.usButtonFlags as u32;
                    if (flags & RI_MOUSE_LEFT_BUTTON_DOWN) != 0 {
                        LIVE_KEY_MASK.fetch_or(KEY_BIT_LMB, Ordering::AcqRel);
                    }
                    if (flags & RI_MOUSE_LEFT_BUTTON_UP) != 0 {
                        LIVE_KEY_MASK.fetch_and(!KEY_BIT_LMB, Ordering::AcqRel);
                    }
                    if (flags & RI_MOUSE_RIGHT_BUTTON_DOWN) != 0 {
                        LIVE_KEY_MASK.fetch_or(KEY_BIT_RMB, Ordering::AcqRel);
                    }
                    if (flags & RI_MOUSE_RIGHT_BUTTON_UP) != 0 {
                        LIVE_KEY_MASK.fetch_and(!KEY_BIT_RMB, Ordering::AcqRel);
                    }
                    if (flags & RI_MOUSE_MIDDLE_BUTTON_DOWN) != 0 {
                        LIVE_KEY_MASK.fetch_or(KEY_BIT_MMB, Ordering::AcqRel);
                    }
                    if (flags & RI_MOUSE_MIDDLE_BUTTON_UP) != 0 {
                        LIVE_KEY_MASK.fetch_and(!KEY_BIT_MMB, Ordering::AcqRel);
                    }
                }
            }
        }
        return LRESULT(0);
    }
    if msg == WM_DESTROY {
        PostQuitMessage(0);
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Anti-cheat-safe Windows Raw Input listener (no SetWindowsHookEx, no game hooks, zero key logging).
pub struct RawInputKeyTracker {
    hwnd_raw: isize,
    thread: Option<JoinHandle<()>>,
}

impl RawInputKeyTracker {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("raw-input-keys".to_string())
            .spawn(move || unsafe {
                let hinst = GetModuleHandleW(None).unwrap_or_default();
                let class_name = to_wide_null("AfterimageRawInputSink");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(raw_input_wnd_proc),
                    hInstance: hinst.into(),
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
                    Some(HWND_MESSAGE),
                    None,
                    Some(hinst.into()),
                    None,
                ) else {
                    let _ = tx.send(0isize);
                    return;
                };

                let devices = [
                    RAWINPUTDEVICE {
                        usUsagePage: 0x01,
                        usUsage: 0x06, // Keyboard
                        dwFlags: RIDEV_INPUTSINK,
                        hwndTarget: hwnd,
                    },
                    RAWINPUTDEVICE {
                        usUsagePage: 0x01,
                        usUsage: 0x02, // Mouse
                        dwFlags: RIDEV_INPUTSINK,
                        hwndTarget: hwnd,
                    },
                ];
                let _ = RegisterRawInputDevices(
                    &devices,
                    std::mem::size_of::<RAWINPUTDEVICE>() as u32,
                );

                let _ = tx.send(hwnd.0 as isize);

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            })
            .ok();

        let hwnd_raw = rx.recv().unwrap_or(0);
        Self { hwnd_raw, thread }
    }
}

impl Drop for RawInputKeyTracker {
    fn drop(&mut self) {
        if self.hwnd_raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.hwnd_raw as *mut _)),
                    WM_DESTROY,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/* ==================== SHARED CRISP KEYCAP RASTERIZER (3 PRESETS) ==================== */

struct KeycapDef {
    label: &'static str,
    bit: u64,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

const FULL_LAYOUT: &[KeycapDef] = &[
    KeycapDef { label: "TAB", bit: KEY_BIT_TAB, x: 10, y: 10, w: 58, h: 42 },
    KeycapDef { label: "Q", bit: KEY_BIT_Q, x: 74, y: 10, w: 46, h: 42 },
    KeycapDef { label: "W", bit: KEY_BIT_W, x: 126, y: 10, w: 46, h: 42 },
    KeycapDef { label: "E", bit: KEY_BIT_E, x: 178, y: 10, w: 46, h: 42 },
    KeycapDef { label: "R", bit: KEY_BIT_R, x: 230, y: 10, w: 46, h: 42 },
    KeycapDef { label: "LMB", bit: KEY_BIT_LMB, x: 294, y: 10, w: 56, h: 66 },
    KeycapDef { label: "RMB", bit: KEY_BIT_RMB, x: 356, y: 10, w: 56, h: 66 },

    KeycapDef { label: "SHF", bit: KEY_BIT_SHIFT, x: 10, y: 58, w: 68, h: 42 },
    KeycapDef { label: "A", bit: KEY_BIT_A, x: 84, y: 58, w: 46, h: 42 },
    KeycapDef { label: "S", bit: KEY_BIT_S, x: 136, y: 58, w: 46, h: 42 },
    KeycapDef { label: "D", bit: KEY_BIT_D, x: 188, y: 58, w: 46, h: 42 },
    KeycapDef { label: "F", bit: KEY_BIT_F, x: 240, y: 58, w: 36, h: 42 },

    KeycapDef { label: "CTRL", bit: KEY_BIT_CTRL, x: 10, y: 106, w: 68, h: 40 },
    KeycapDef { label: "SPACE", bit: KEY_BIT_SPACE, x: 84, y: 106, w: 192, h: 40 },
    KeycapDef { label: "MMB", bit: KEY_BIT_MMB, x: 294, y: 84, w: 118, h: 62 },
];

const COMPACT_LAYOUT: &[KeycapDef] = &[
    KeycapDef { label: "W", bit: KEY_BIT_W, x: 12, y: 12, w: 40, h: 40 },
    KeycapDef { label: "A", bit: KEY_BIT_A, x: 58, y: 12, w: 40, h: 40 },
    KeycapDef { label: "S", bit: KEY_BIT_S, x: 104, y: 12, w: 40, h: 40 },
    KeycapDef { label: "D", bit: KEY_BIT_D, x: 150, y: 12, w: 40, h: 40 },
    KeycapDef { label: "SHF", bit: KEY_BIT_SHIFT, x: 198, y: 12, w: 50, h: 40 },
    KeycapDef { label: "SPC", bit: KEY_BIT_SPACE, x: 254, y: 12, w: 56, h: 40 },
    KeycapDef { label: "LMB", bit: KEY_BIT_LMB, x: 318, y: 12, w: 48, h: 40 },
    KeycapDef { label: "RMB", bit: KEY_BIT_RMB, x: 372, y: 12, w: 48, h: 40 },
];

pub fn overlay_canvas_dimensions(style: KeyboardOverlayStyle) -> (u32, u32) {
    match style {
        KeyboardOverlayStyle::CompactKeys => (432, 64),
        KeyboardOverlayStyle::ObsidianCrimson | KeyboardOverlayStyle::MinimalGlass => (422, 156),
    }
}

/// Premultiplied BGRA pixel helper.
#[inline]
fn blend_px(buf: &mut [u8], width: i32, height: i32, x: i32, y: i32, r: u8, g: u8, b: u8, a: u8) {
    if x < 0 || y < 0 || x >= width || y >= height || a == 0 {
        return;
    }
    let idx = ((y * width + x) * 4) as usize;
    let sa = a as f32 / 255.0;
    let inv = 1.0 - sa;
    let sr = (r as f32 * sa).min(255.0);
    let sg = (g as f32 * sa).min(255.0);
    let sb = (b as f32 * sa).min(255.0);

    let db = buf[idx] as f32;
    let dg = buf[idx + 1] as f32;
    let dr = buf[idx + 2] as f32;
    let da = buf[idx + 3] as f32;

    buf[idx] = (sb + db * inv).min(255.0) as u8;
    buf[idx + 1] = (sg + dg * inv).min(255.0) as u8;
    buf[idx + 2] = (sr + dr * inv).min(255.0) as u8;
    buf[idx + 3] = (a as f32 + da * inv).min(255.0) as u8;
}

fn draw_rounded_rect(
    buf: &mut [u8],
    cw: i32,
    ch: i32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    fill: (u8, u8, u8, u8),
    border: (u8, u8, u8, u8),
) {
    let r = radius.min(w / 2).min(h / 2).max(0);
    for py in y..(y + h) {
        for px in x..(x + w) {
            let lx = px - x;
            let ly = py - y;
            // Corner distance check for crisp rounded corners
            let mut inside = true;
            let mut on_border = lx <= 1 || lx >= w - 2 || ly <= 1 || ly >= h - 2;
            if r > 0 {
                let cx = if lx < r {
                    r - lx
                } else if lx >= w - r {
                    lx - (w - r - 1)
                } else {
                    0
                };
                let cy = if ly < r {
                    r - ly
                } else if ly >= h - r {
                    ly - (h - r - 1)
                } else {
                    0
                };
                if cx > 0 && cy > 0 {
                    let d2 = cx * cx + cy * cy;
                    if d2 > r * r {
                        inside = false;
                    } else if d2 >= (r - 2).max(0) * (r - 2).max(0) {
                        on_border = true;
                    }
                }
            }
            if !inside {
                continue;
            }
            let c = if on_border { border } else { fill };
            blend_px(buf, cw, ch, px, py, c.0, c.1, c.2, c.3);
        }
    }
}

/// Compact crisp 5x7 uppercase glyph bitmap table (A-Z, space) for sharp zero-dependency keycap legends.
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'D' => [0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100],
        'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
        _ => [0; 7],
    }
}

fn draw_centered_text(
    buf: &mut [u8],
    cw: i32,
    ch: i32,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
    text: &str,
    scale: i32,
    color: (u8, u8, u8, u8),
) {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return;
    }
    let char_w = 5 * scale;
    let gap = scale.max(1) * 2;
    let total_w = (chars.len() as i32) * char_w + ((chars.len() as i32 - 1) * gap);
    let total_h = 7 * scale;
    let start_x = rx + (rw - total_w) / 2;
    let start_y = ry + (rh - total_h) / 2;

    for (ci, ch_val) in chars.iter().enumerate() {
        let g = glyph_5x7(*ch_val);
        let gx = start_x + (ci as i32) * (char_w + gap);
        for (row, &bits) in g.iter().enumerate() {
            for col in 0..5 {
                if (bits & (1 << (4 - col))) != 0 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            blend_px(
                                buf,
                                cw,
                                ch,
                                gx + col * scale + sx,
                                start_y + (row as i32) * scale + sy,
                                color.0,
                                color.1,
                                color.2,
                                color.3,
                            );
                        }
                    }
                }
            }
        }
    }
}

/// Renders premultiplied BGRA pixels for the chosen keyboard overlay style and pressed key bitmask.
pub fn render_keyboard_overlay_bgra(
    style: KeyboardOverlayStyle,
    key_mask: u64,
    opacity: f32,
) -> (u32, u32, Vec<u8>) {
    let (w, h) = overlay_canvas_dimensions(style);
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let op = opacity.clamp(0.25, 1.0);
    let scale_a = |a: u8| -> u8 { ((a as f32 * op).round().clamp(0.0, 255.0)) as u8 };

    let (layout, radius, bg_shell) = match style {
        KeyboardOverlayStyle::ObsidianCrimson => (
            FULL_LAYOUT,
            6,
            ((11, 12, 16, scale_a(210)), (40, 46, 62, scale_a(220))),
        ),
        KeyboardOverlayStyle::MinimalGlass => (
            FULL_LAYOUT,
            10,
            ((16, 22, 32, scale_a(140)), (180, 210, 240, scale_a(95))),
        ),
        KeyboardOverlayStyle::CompactKeys => (
            COMPACT_LAYOUT,
            18,
            ((12, 14, 20, scale_a(215)), (44, 50, 66, scale_a(215))),
        ),
    };

    // Draw sleek outer backdrop shell
    draw_rounded_rect(
        &mut buf,
        w as i32,
        h as i32,
        0,
        0,
        w as i32,
        h as i32,
        radius + 4,
        bg_shell.0,
        bg_shell.1,
    );

    for cap in layout {
        let active = (key_mask & cap.bit) != 0;
        let (fill, border, text_col) = match (style, active) {
            (KeyboardOverlayStyle::ObsidianCrimson, true) => (
                (220, 38, 38, scale_a(248)),
                (248, 113, 113, scale_a(255)),
                (255, 255, 255, scale_a(255)),
            ),
            (KeyboardOverlayStyle::ObsidianCrimson, false) => (
                (22, 26, 36, scale_a(235)),
                (52, 60, 80, scale_a(235)),
                (210, 218, 232, scale_a(240)),
            ),
            (KeyboardOverlayStyle::MinimalGlass, true) => (
                (56, 189, 248, scale_a(235)),
                (224, 242, 254, scale_a(255)),
                (11, 17, 32, scale_a(255)),
            ),
            (KeyboardOverlayStyle::MinimalGlass, false) => (
                (255, 255, 255, scale_a(42)),
                (255, 255, 255, scale_a(96)),
                (240, 246, 252, scale_a(235)),
            ),
            (KeyboardOverlayStyle::CompactKeys, true) => (
                (239, 68, 68, scale_a(250)),
                (254, 202, 202, scale_a(255)),
                (255, 255, 255, scale_a(255)),
            ),
            (KeyboardOverlayStyle::CompactKeys, false) => (
                (28, 32, 46, scale_a(235)),
                (56, 64, 86, scale_a(220)),
                (185, 195, 212, scale_a(230)),
            ),
        };

        draw_rounded_rect(
            &mut buf,
            w as i32,
            h as i32,
            cap.x,
            cap.y,
            cap.w,
            cap.h,
            radius,
            fill,
            border,
        );
        let text_scale = if cap.label.len() >= 4 { 1 } else { 2 };
        draw_centered_text(
            &mut buf,
            w as i32,
            h as i32,
            cap.x,
            cap.y,
            cap.w,
            cap.h,
            cap.label,
            text_scale,
            text_col,
        );
    }

    (w, h, buf)
}

/* ==================== OUTPUT 1: ON-SCREEN TRANSPARENT WINDOW (WDA_EXCLUDEFROMCAPTURE) ==================== */

const WM_HUD_REFRESH: u32 = WM_USER + 210;

struct SharedHudState {
    cfg: KeyboardOverlayConfig,
    is_game_active: bool,
    last_affinity: u32,
}

static SHARED_HUD: OnceLock<Arc<Mutex<SharedHudState>>> = OnceLock::new();

/// Returns true when the Keyboard & Mouse overlay should be burned into recorded frames.
/// Master switch (`burn_into_recording`) gates all overlay output; `disable_in_desktop_mode`
/// hides it automatically during desktop capture to protect typed passwords.
#[inline]
pub fn should_burn_in_overlay(cfg: &KeyboardOverlayConfig, is_game_active: bool) -> bool {
    cfg.burn_into_recording && (!cfg.disable_in_desktop_mode || is_game_active)
}

/// Returns true when the click-through on-screen overlay (`WDA_EXCLUDEFROMCAPTURE`) should be shown.
/// Master switch (`burn_into_recording`) OFF always hides the on-screen overlay while preserving
/// the user's `show_on_screen` and `disable_in_desktop_mode` sub-toggle choices.
#[inline]
pub fn should_show_on_screen_overlay(cfg: &KeyboardOverlayConfig, is_game_active: bool) -> bool {
    cfg.burn_into_recording && cfg.show_on_screen && (!cfg.disable_in_desktop_mode || is_game_active)
}

unsafe fn update_layered_hud(hwnd: HWND) {
    let Some(shared) = SHARED_HUD.get() else {
        return;
    };
    let (cfg, is_game_active) = {
        let st = shared.lock();
        (st.cfg.clone(), st.is_game_active)
    };

    let visible = should_show_on_screen_overlay(&cfg, is_game_active);
    if !visible {
        let _ = ShowWindow(hwnd, SW_HIDE);
        return;
    }

    let mask = current_pressed_key_mask();
    let (w, h, bgra) = render_keyboard_overlay_bgra(cfg.style, mask, cfg.opacity);

    let screen_w = GetSystemMetrics(SM_CXSCREEN).max(640);
    let screen_h = GetSystemMetrics(SM_CYSCREEN).max(480);
    let dst_x = ((screen_w as f32) * cfg.position_x_pct.clamp(0.0, 0.9)) as i32;
    let dst_y = ((screen_h as f32) * cfg.position_y_pct.clamp(0.0, 0.9)) as i32;

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -(h as i32), // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mem_dc = CreateCompatibleDC(None);
    if mem_dc.0.is_null() {
        return;
    }
    let mut bits_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
    if let Ok(hbmp) = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) {
        if !bits_ptr.is_null() {
            std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits_ptr as *mut u8, bgra.len());
            let old = SelectObject(mem_dc, hbmp.into());
            let pt_dst = POINT { x: dst_x, y: dst_y };
            let sz = SIZE {
                cx: w as i32,
                cy: h as i32,
            };
            let pt_src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let _ = UpdateLayeredWindow(
                hwnd,
                None,
                Some(&pt_dst),
                Some(&sz),
                Some(mem_dc),
                Some(&pt_src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            SelectObject(mem_dc, old);
        }
        let _ = DeleteObject(hbmp.into());
    }
    let _ = DeleteDC(mem_dc);
}

unsafe extern "system" fn hud_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_HUD_REFRESH => {
            update_layered_hud(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Transparent click-through on-screen keyboard overlay protected by `WDA_EXCLUDEFROMCAPTURE`
/// so it NEVER appears twice when "Burn into recording" is also enabled.
pub struct OnScreenKeyboardWindow {
    hwnd_raw: isize,
    thread: Option<JoinHandle<()>>,
}

impl OnScreenKeyboardWindow {
    pub fn start(initial_cfg: KeyboardOverlayConfig) -> Self {
        let shared = SHARED_HUD.get_or_init(|| {
            Arc::new(Mutex::new(SharedHudState {
                cfg: initial_cfg.clone(),
                is_game_active: false,
                last_affinity: 0,
            }))
        });
        shared.lock().cfg = initial_cfg;

        let (tx, rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("keyboard-hud-window".to_string())
            .spawn(move || unsafe {
                let hinst = GetModuleHandleW(None).unwrap_or_default();
                let class_name = to_wide_null("AfterimageKeyboardHudWnd");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(hud_wnd_proc),
                    hInstance: hinst.into(),
                    lpszClassName: PCWSTR(class_name.as_ptr()),
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);

                let ex_style = WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOPMOST
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW;

                let Ok(hwnd) = CreateWindowExW(
                    ex_style,
                    PCWSTR(class_name.as_ptr()),
                    PCWSTR(to_wide_null("Afterimage Keyboard HUD").as_ptr()),
                    WS_POPUP,
                    40,
                    800,
                    422,
                    156,
                    None,
                    None,
                    Some(hinst.into()),
                    None,
                ) else {
                    let _ = tx.send(0isize);
                    return;
                };

                // Critical: exclude this on-screen overlay from ALL Windows captures so it never doubles!
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
                let mut aff: u32 = 0;
                if GetWindowDisplayAffinity(hwnd, &mut aff).is_ok() {
                    if let Some(s) = SHARED_HUD.get() {
                        s.lock().last_affinity = aff;
                    }
                }

                let _ = tx.send(hwnd.0 as isize);

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            })
            .ok();

        let hwnd_raw = rx.recv().unwrap_or(0);
        Self { hwnd_raw, thread }
    }

    pub fn display_affinity_readback(&self) -> u32 {
        SHARED_HUD.get().map(|s| s.lock().last_affinity).unwrap_or(0)
    }

    pub fn update(&self, cfg: &KeyboardOverlayConfig, is_game_active: bool) {
        if let Some(s) = SHARED_HUD.get() {
            let mut st = s.lock();
            st.cfg = cfg.clone();
            st.is_game_active = is_game_active;
        }
        if self.hwnd_raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.hwnd_raw as *mut _)),
                    WM_HUD_REFRESH,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

impl Drop for OnScreenKeyboardWindow {
    fn drop(&mut self) {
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

/* ==================== OUTPUT 2: GPU D3D11 BURN-IN COMPOSITOR ==================== */

const OVERLAY_HLSL: &str = r#"
struct VSOut {
    float4 pos : SV_POSITION;
    float2 uv  : TEXCOORD0;
};
VSOut vs_main(uint vid : SV_VertexID) {
    float2 uvs[4] = { float2(0,0), float2(1,0), float2(0,1), float2(1,1) };
    float2 uv = uvs[vid];
    VSOut o;
    o.pos = float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    o.uv = uv;
    return o;
}
Texture2D overlayTex : register(t0);
SamplerState samp : register(s0);
float4 ps_main(VSOut i) : SV_TARGET {
    return overlayTex.Sample(samp, i.uv);
}
"#;

/// Zero-readback D3D11 GPU compositor that alpha-blends the keyboard overlay quad directly onto
/// an output-sized BGRA intermediate texture right before NV12 conversion & NVENC encoding.
pub struct GpuOverlayCompositor {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    blend: ID3D11BlendState,
    sampler: ID3D11SamplerState,
    composite_tex: ID3D11Texture2D,
    composite_rtv: ID3D11RenderTargetView,
    out_width: u32,
    out_height: u32,
    overlay_tex: Option<(u32, u32, ID3D11Texture2D, ID3D11ShaderResourceView)>,
    last_render_key: Option<(KeyboardOverlayStyle, u64, u32)>,
}

impl GpuOverlayCompositor {
    pub fn new(gpu: &GpuContext, out_width: u32, out_height: u32) -> Result<Self> {
        let src_bytes = OVERLAY_HLSL.as_bytes();
        let mut vs_blob = None;
        let mut ps_blob = None;
        unsafe {
            D3DCompile(
                src_bytes.as_ptr() as *const _,
                src_bytes.len(),
                PCSTR::null(),
                None,
                None,
                PCSTR(b"vs_main\0".as_ptr()),
                PCSTR(b"vs_4_0\0".as_ptr()),
                0,
                0,
                &mut vs_blob,
                None,
            )
            .context("D3DCompile(vs_main) for keyboard overlay failed")?;
            D3DCompile(
                src_bytes.as_ptr() as *const _,
                src_bytes.len(),
                PCSTR::null(),
                None,
                None,
                PCSTR(b"ps_main\0".as_ptr()),
                PCSTR(b"ps_4_0\0".as_ptr()),
                0,
                0,
                &mut ps_blob,
                None,
            )
            .context("D3DCompile(ps_main) for keyboard overlay failed")?;
        }
        let vs_blob = vs_blob.ok_or_else(|| anyhow!("VS blob null"))?;
        let ps_blob = ps_blob.ok_or_else(|| anyhow!("PS blob null"))?;

        let mut vs = None;
        let mut ps = None;
        unsafe {
            let vs_slice = std::slice::from_raw_parts(
                vs_blob.GetBufferPointer() as *const u8,
                vs_blob.GetBufferSize(),
            );
            let ps_slice = std::slice::from_raw_parts(
                ps_blob.GetBufferPointer() as *const u8,
                ps_blob.GetBufferSize(),
            );
            gpu.device
                .CreateVertexShader(vs_slice, None, Some(&mut vs))
                .context("CreateVertexShader failed")?;
            gpu.device
                .CreatePixelShader(ps_slice, None, Some(&mut ps))
                .context("CreatePixelShader failed")?;
        }

        // Premultiplied alpha blend: Dst = Src*1 + Dst*(1 - SrcA)
        let mut blend_desc = D3D11_BLEND_DESC::default();
        blend_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            SrcBlend: D3D11_BLEND_ONE,
            DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ONE,
            DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
        };
        let mut blend = None;
        unsafe {
            gpu.device
                .CreateBlendState(&blend_desc, Some(&mut blend))
                .context("CreateBlendState failed")?;
        }

        let samp_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MinLOD: 0.0,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let mut sampler = None;
        unsafe {
            gpu.device
                .CreateSamplerState(&samp_desc, Some(&mut sampler))
                .context("CreateSamplerState failed")?;
        }

        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: out_width,
            Height: out_height,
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
            MiscFlags: 0,
        };
        let mut composite_tex = None;
        let mut composite_rtv = None;
        unsafe {
            gpu.device
                .CreateTexture2D(&tex_desc, None, Some(&mut composite_tex))
                .context("CreateTexture2D(composite BGRA) failed")?;
            let ct = composite_tex.as_ref().unwrap();
            gpu.device
                .CreateRenderTargetView(ct, None, Some(&mut composite_rtv))
                .context("CreateRenderTargetView(composite BGRA) failed")?;
        }

        Ok(Self {
            vs: vs.unwrap(),
            ps: ps.unwrap(),
            blend: blend.unwrap(),
            sampler: sampler.unwrap(),
            composite_tex: composite_tex.unwrap(),
            composite_rtv: composite_rtv.unwrap(),
            out_width,
            out_height,
            overlay_tex: None,
            last_render_key: None,
        })
    }

    pub fn composite_texture(&self) -> &ID3D11Texture2D {
        &self.composite_tex
    }

    /// Uploads updated overlay texture only when key state/style changes, then alpha-blends it
    /// onto `composite_tex` at `(position_x_pct, position_y_pct, scale)`.
    pub fn draw_overlay_onto_composite(
        &mut self,
        gpu: &GpuContext,
        cfg: &KeyboardOverlayConfig,
        key_mask: u64,
    ) -> Result<()> {
        let opacity_q = (cfg.opacity.clamp(0.25, 1.0) * 100.0).round() as u32;
        let render_key = (cfg.style, key_mask, opacity_q);
        let (ov_w, ov_h) = overlay_canvas_dimensions(cfg.style);

        let needs_alloc = match &self.overlay_tex {
            Some((cw, ch, _, _)) => *cw != ov_w || *ch != ov_h,
            None => true,
        };
        if needs_alloc {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: ov_w,
                Height: ov_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex = None;
            let mut srv = None;
            unsafe {
                gpu.device
                    .CreateTexture2D(&desc, None, Some(&mut tex))
                    .context("CreateTexture2D(overlay) failed")?;
                let t = tex.as_ref().unwrap();
                gpu.device
                    .CreateShaderResourceView(t, None, Some(&mut srv))
                    .context("CreateShaderResourceView(overlay) failed")?;
            }
            self.overlay_tex = Some((ov_w, ov_h, tex.unwrap(), srv.unwrap()));
            self.last_render_key = None;
        }

        if self.last_render_key != Some(render_key) {
            let (_, _, bgra) = render_keyboard_overlay_bgra(cfg.style, key_mask, cfg.opacity);
            if let Some((_, _, ref tex, _)) = self.overlay_tex {
                unsafe {
                    gpu.context.UpdateSubresource(
                        tex,
                        0,
                        None,
                        bgra.as_ptr() as *const _,
                        ov_w * 4,
                        0,
                    );
                }
            }
            self.last_render_key = Some(render_key);
        }

        let Some((_, _, _, ref srv)) = self.overlay_tex else {
            return Ok(());
        };

        let scale = cfg.scale.clamp(0.5, 2.0);
        let draw_w = (ov_w as f32 * scale).min(self.out_width as f32);
        let draw_h = (ov_h as f32 * scale).min(self.out_height as f32);
        let draw_x = ((self.out_width as f32) * cfg.position_x_pct.clamp(0.0, 0.92))
            .min((self.out_width as f32 - draw_w).max(0.0));
        let draw_y = ((self.out_height as f32) * cfg.position_y_pct.clamp(0.0, 0.92))
            .min((self.out_height as f32 - draw_h).max(0.0));

        let vp = D3D11_VIEWPORT {
            TopLeftX: draw_x,
            TopLeftY: draw_y,
            Width: draw_w,
            Height: draw_h,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };

        unsafe {
            let rtvs = [Some(self.composite_rtv.clone())];
            let srvs = [Some(srv.clone())];
            let samps = [Some(self.sampler.clone())];
            gpu.context.OMSetRenderTargets(Some(&rtvs), None);
            gpu.context
                .OMSetBlendState(&self.blend, Some(&[0.0f32; 4]), 0xFFFF_FFFF);
            gpu.context.RSSetViewports(Some(&[vp]));
            gpu.context
                .IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            gpu.context.IASetInputLayout(None);
            gpu.context.VSSetShader(&self.vs, None);
            gpu.context.PSSetShader(&self.ps, None);
            gpu.context.PSSetShaderResources(0, Some(&srvs));
            gpu.context.PSSetSamplers(0, Some(&samps));
            gpu.context.Draw(4, 0);

            // Unbind SRV & RTV cleanly so VideoProcessorBlt can read composite_tex immediately.
            let null_srvs: [Option<ID3D11ShaderResourceView>; 1] = [None];
            let null_rtvs: [Option<ID3D11RenderTargetView>; 1] = [None];
            gpu.context.PSSetShaderResources(0, Some(&null_srvs));
            gpu.context.OMSetRenderTargets(Some(&null_rtvs), None);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_all_three_styles_and_highlights_pressed_keys() {
        for style in [
            KeyboardOverlayStyle::ObsidianCrimson,
            KeyboardOverlayStyle::MinimalGlass,
            KeyboardOverlayStyle::CompactKeys,
        ] {
            let (w, h, idle) = render_keyboard_overlay_bgra(style, 0, 0.92);
            let (w2, h2, pressed) =
                render_keyboard_overlay_bgra(style, KEY_BIT_W | KEY_BIT_D | KEY_BIT_LMB, 0.92);
            assert_eq!((w, h), (w2, h2));
            assert_eq!(idle.len(), (w * h * 4) as usize);
            assert_ne!(
                idle, pressed,
                "Pressed key visual must differ from idle for {:?}",
                style
            );
        }
    }

    #[test]
    fn master_switch_gates_both_burn_in_and_on_screen_visibility() {
        let mut cfg = KeyboardOverlayConfig {
            burn_into_recording: false, // Master OFF
            show_on_screen: true,       // Sub-toggle preserved ON
            disable_in_desktop_mode: false,
            ..Default::default()
        };

        // Master OFF suppresses BOTH burn-in and on-screen visibility regardless of sub-toggles or source.
        assert!(!should_burn_in_overlay(&cfg, true));
        assert!(!should_burn_in_overlay(&cfg, false));
        assert!(!should_show_on_screen_overlay(&cfg, true));
        assert!(!should_show_on_screen_overlay(&cfg, false));

        // Master ON enables burn-in and honors show_on_screen + disable_in_desktop_mode.
        cfg.burn_into_recording = true;
        cfg.disable_in_desktop_mode = true;
        assert!(should_burn_in_overlay(&cfg, true));
        assert!(!should_burn_in_overlay(&cfg, false));
        assert!(should_show_on_screen_overlay(&cfg, true));
        assert!(!should_show_on_screen_overlay(&cfg, false));

        // With show_on_screen OFF and Master ON: burns into recording, does not show on screen.
        cfg.show_on_screen = false;
        assert!(should_burn_in_overlay(&cfg, true));
        assert!(!should_show_on_screen_overlay(&cfg, true));

        // With disable_in_desktop_mode OFF and Master ON: active on both game and desktop.
        cfg.disable_in_desktop_mode = false;
        cfg.show_on_screen = true;
        assert!(should_burn_in_overlay(&cfg, false));
        assert!(should_show_on_screen_overlay(&cfg, false));
    }
}
