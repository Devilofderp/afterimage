use crate::d3d11::GpuContext;
use crate::overlay_render::{OverlayFrameKey, OverlayRenderer, OverlayWorker};
use anyhow::{anyhow, Context, Result};
use parking_lot::Mutex;
use recorder_core::{KeyboardOverlayConfig, Rect};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Instant;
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
use windows::Win32::Graphics::Gdi::{AC_SRC_ALPHA, AC_SRC_OVER, BLENDFUNCTION};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VIRTUAL_KEY, VK_A, VK_CONTROL, VK_D, VK_E, VK_F, VK_LBUTTON, VK_LCONTROL,
    VK_LSHIFT, VK_MBUTTON, VK_Q, VK_R, VK_RBUTTON, VK_RCONTROL, VK_RSHIFT, VK_S, VK_SHIFT,
    VK_SPACE, VK_TAB, VK_W, VK_XBUTTON1, VK_XBUTTON2,
};
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE,
    RAWINPUTHEADER, RIDEV_INPUTSINK, RID_INPUT, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowDisplayAffinity, KillTimer, PostMessageW, PostQuitMessage, RegisterClassW, SetTimer,
    SetWindowDisplayAffinity, ShowWindow, TranslateMessage, UpdateLayeredWindow, HWND_MESSAGE,
    MSG, RI_KEY_BREAK, RI_MOUSE_BUTTON_4_DOWN, RI_MOUSE_BUTTON_5_DOWN, RI_MOUSE_LEFT_BUTTON_DOWN,
    RI_MOUSE_MIDDLE_BUTTON_DOWN, RI_MOUSE_RIGHT_BUTTON_DOWN, RI_MOUSE_WHEEL, SW_HIDE,
    SW_SHOWNOACTIVATE, ULW_ALPHA, WDA_EXCLUDEFROMCAPTURE, WM_DESTROY, WM_INPUT, WM_TIMER, WM_USER,
    WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};
use windows_core::{PCSTR, PCWSTR};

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
pub const KEY_BIT_M4: u64 = 1 << 15;
pub const KEY_BIT_M5: u64 = 1 << 16;
pub const KEY_BIT_SCROLL_UP: u64 = 1 << 17;
pub const KEY_BIT_SCROLL_DOWN: u64 = 1 << 18;
const KEY_BIT_COUNT: usize = 19;

const TAP_HOLD_US: u64 = 65_000;
const SCROLL_HOLD_US: u64 = 120_000;

const POLLED_KEYS: [(VIRTUAL_KEY, u64); 17] = [
    (VK_TAB, KEY_BIT_TAB),
    (VK_Q, KEY_BIT_Q),
    (VK_W, KEY_BIT_W),
    (VK_E, KEY_BIT_E),
    (VK_R, KEY_BIT_R),
    (VK_F, KEY_BIT_F),
    (VK_SHIFT, KEY_BIT_SHIFT),
    (VK_A, KEY_BIT_A),
    (VK_S, KEY_BIT_S),
    (VK_D, KEY_BIT_D),
    (VK_CONTROL, KEY_BIT_CTRL),
    (VK_SPACE, KEY_BIT_SPACE),
    (VK_LBUTTON, KEY_BIT_LMB),
    (VK_RBUTTON, KEY_BIT_RMB),
    (VK_MBUTTON, KEY_BIT_MMB),
    (VK_XBUTTON1, KEY_BIT_M4),
    (VK_XBUTTON2, KEY_BIT_M5),
];

fn vk_to_key_bit(vk: u16) -> u64 {
    let vk = match VIRTUAL_KEY(vk) {
        VK_LSHIFT | VK_RSHIFT => VK_SHIFT,
        VK_LCONTROL | VK_RCONTROL => VK_CONTROL,
        other => other,
    };
    POLLED_KEYS
        .iter()
        .find(|(k, _)| *k == vk)
        .map_or(0, |(_, bit)| *bit)
}

fn poll_key_mask(async_state: impl Fn(i32) -> i16) -> u64 {
    // Only the high bit means "down now"; the low bit is a stale since-last-call flag.
    POLLED_KEYS
        .iter()
        .filter(|(vk, _)| async_state(vk.0 as i32) as u16 & 0x8000 != 0)
        .fold(0, |mask, (_, bit)| mask | bit)
}

// Press timestamps that expire by themselves, so a lost release event can never leave a key lit.
struct InputPulses {
    pressed_at_us: [AtomicU64; KEY_BIT_COUNT],
}

impl InputPulses {
    const fn new() -> Self {
        Self {
            pressed_at_us: [const { AtomicU64::new(0) }; KEY_BIT_COUNT],
        }
    }

    fn press(&self, bit: u64, now_us: u64) {
        if let Some(slot) = self.pressed_at_us.get(bit.trailing_zeros() as usize) {
            slot.store(now_us.max(1), Ordering::Release);
        }
    }

    fn scroll(&self, delta: i16, now_us: u64) {
        let (on, off) = match delta {
            0 => return,
            d if d > 0 => (KEY_BIT_SCROLL_UP, KEY_BIT_SCROLL_DOWN),
            _ => (KEY_BIT_SCROLL_DOWN, KEY_BIT_SCROLL_UP),
        };
        self.pressed_at_us[off.trailing_zeros() as usize].store(0, Ordering::Release);
        self.press(on, now_us);
    }

    fn active_mask(&self, now_us: u64) -> u64 {
        let mut mask = 0;
        for (idx, slot) in self.pressed_at_us.iter().enumerate() {
            let bit = 1u64 << idx;
            let hold = if bit & (KEY_BIT_SCROLL_UP | KEY_BIT_SCROLL_DOWN) != 0 {
                SCROLL_HOLD_US
            } else {
                TAP_HOLD_US
            };
            let at = slot.load(Ordering::Acquire);
            if at != 0 && now_us.saturating_sub(at) < hold {
                mask |= bit;
            }
        }
        mask
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

static PULSES: InputPulses = InputPulses::new();
static SYNTHETIC_TEST_MASK: AtomicU64 = AtomicU64::new(0);

fn now_us() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

pub fn current_pressed_key_mask() -> u64 {
    poll_key_mask(|vk| unsafe { GetAsyncKeyState(vk) })
        | PULSES.active_mask(now_us())
        | SYNTHETIC_TEST_MASK.load(Ordering::Acquire)
}

pub fn set_synthetic_key_mask_for_test(mask: u64) {
    SYNTHETIC_TEST_MASK.store(mask, Ordering::Release);
}

unsafe fn record_raw_input(raw: &RAWINPUT) {
    if raw.header.dwType == RIM_TYPEKEYBOARD.0 {
        let kb = raw.data.keyboard;
        let bit = vk_to_key_bit(kb.VKey);
        if bit != 0 && (kb.Flags as u32 & RI_KEY_BREAK) == 0 {
            PULSES.press(bit, now_us());
        }
    } else if raw.header.dwType == RIM_TYPEMOUSE.0 {
        let buttons = raw.data.mouse.Anonymous.Anonymous;
        let flags = buttons.usButtonFlags as u32;
        if flags == 0 {
            return;
        }
        for (down, bit) in [
            (RI_MOUSE_LEFT_BUTTON_DOWN, KEY_BIT_LMB),
            (RI_MOUSE_RIGHT_BUTTON_DOWN, KEY_BIT_RMB),
            (RI_MOUSE_MIDDLE_BUTTON_DOWN, KEY_BIT_MMB),
            (RI_MOUSE_BUTTON_4_DOWN, KEY_BIT_M4),
            (RI_MOUSE_BUTTON_5_DOWN, KEY_BIT_M5),
        ] {
            if flags & down != 0 {
                PULSES.press(bit, now_us());
            }
        }
        if flags & RI_MOUSE_WHEEL != 0 {
            PULSES.scroll(buttons.usButtonData as i16, now_us());
        }
    }
}

unsafe extern "system" fn raw_input_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_INPUT {
        let mut raw = RAWINPUT::default();
        let mut size = std::mem::size_of::<RAWINPUT>() as u32;
        let got = GetRawInputData(
            HRAWINPUT(lparam.0 as *mut _),
            RID_INPUT,
            Some(&mut raw as *mut _ as *mut _),
            &mut size,
            std::mem::size_of::<RAWINPUTHEADER>() as u32,
        );
        if got != u32::MAX && got > 0 {
            record_raw_input(&raw);
        }
        return LRESULT(0);
    }
    if msg == WM_DESTROY {
        PostQuitMessage(0);
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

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

const WM_HUD_REFRESH: u32 = WM_USER + 210;
const HUD_TIMER_ID: usize = 1;
const HUD_POLL_MS: u32 = 15;

struct SharedHudState {
    cfg: KeyboardOverlayConfig,
    is_game_active: bool,
    monitor: Rect,
    last_affinity: u32,
}

static SHARED_HUD: OnceLock<Arc<Mutex<SharedHudState>>> = OnceLock::new();

#[inline]
pub fn should_burn_in_overlay(cfg: &KeyboardOverlayConfig, is_game_active: bool) -> bool {
    cfg.burn_into_recording && (!cfg.disable_in_desktop_mode || is_game_active)
}

#[inline]
pub fn should_show_on_screen_overlay(cfg: &KeyboardOverlayConfig, is_game_active: bool) -> bool {
    cfg.burn_into_recording && cfg.show_on_screen && (!cfg.disable_in_desktop_mode || is_game_active)
}

fn overlay_origin(cfg: &KeyboardOverlayConfig, area: (i32, i32), size: (u32, u32)) -> (i32, i32) {
    let place = |area: i32, pct: f32, size: u32| {
        let wanted = (area as f32 * pct.clamp(0.0, 0.92)).round() as i32;
        wanted.min(area - size as i32).max(0)
    };
    (
        place(area.0, cfg.position_x_pct, size.0),
        place(area.1, cfg.position_y_pct, size.1),
    )
}

struct HudPainter {
    hwnd: HWND,
    renderer: Option<OverlayRenderer>,
    shown: Option<(OverlayFrameKey, i32, i32)>,
    polling: bool,
}

impl HudPainter {
    unsafe fn refresh(&mut self) {
        let Some(shared) = SHARED_HUD.get() else {
            return;
        };
        let (cfg, is_game_active, monitor) = {
            let st = shared.lock();
            (st.cfg.clone(), st.is_game_active, st.monitor)
        };

        if !should_show_on_screen_overlay(&cfg, is_game_active) || monitor.is_empty() {
            if self.polling {
                let _ = KillTimer(Some(self.hwnd), HUD_TIMER_ID);
                self.polling = false;
            }
            if self.shown.take().is_some() {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            return;
        }
        if !self.polling {
            self.polling = SetTimer(Some(self.hwnd), HUD_TIMER_ID, HUD_POLL_MS, None) != 0;
        }

        let key = OverlayFrameKey::new(&cfg, current_pressed_key_mask());
        let (w, h) = key.pixel_size();
        let (dx, dy) = overlay_origin(&cfg, (monitor.width(), monitor.height()), (w, h));
        let next = (key, monitor.left + dx, monitor.top + dy);
        if self.shown == Some(next) {
            return;
        }

        if self.renderer.is_none() {
            self.renderer = OverlayRenderer::new().ok();
        }
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        if let Err(e) = renderer.render(key) {
            tracing::warn!("Keyboard HUD render failed: {}", e);
            return;
        }
        let Some(dc) = renderer.image_dc() else {
            return;
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let updated = UpdateLayeredWindow(
            self.hwnd,
            None,
            Some(&POINT { x: next.1, y: next.2 }),
            Some(&SIZE {
                cx: w as i32,
                cy: h as i32,
            }),
            Some(dc),
            Some(&POINT { x: 0, y: 0 }),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );
        if updated.is_ok() {
            if self.shown.is_none() {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
            self.shown = Some(next);
        }
    }
}

unsafe extern "system" fn hud_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_DESTROY {
        PostQuitMessage(0);
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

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
                monitor: Rect::default(),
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
                    0,
                    0,
                    1,
                    1,
                    None,
                    None,
                    Some(hinst.into()),
                    None,
                ) else {
                    let _ = tx.send(0isize);
                    return;
                };

                // Exclude on-screen HUD from Windows capture so burn-in never doubles it.
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
                let mut aff: u32 = 0;
                if GetWindowDisplayAffinity(hwnd, &mut aff).is_ok() {
                    if let Some(s) = SHARED_HUD.get() {
                        s.lock().last_affinity = aff;
                    }
                }

                let _ = tx.send(hwnd.0 as isize);

                let mut painter = HudPainter {
                    hwnd,
                    renderer: None,
                    shown: None,
                    polling: false,
                };
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    if msg.message == WM_HUD_REFRESH || msg.message == WM_TIMER {
                        painter.refresh();
                        continue;
                    }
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

    pub fn update(&self, cfg: &KeyboardOverlayConfig, is_game_active: bool, monitor: Rect) {
        if let Some(s) = SHARED_HUD.get() {
            let mut st = s.lock();
            st.cfg = cfg.clone();
            st.is_game_active = is_game_active;
            st.monitor = monitor;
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

pub struct GpuOverlayCompositor {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    blend: ID3D11BlendState,
    sampler: ID3D11SamplerState,
    composite_tex: ID3D11Texture2D,
    composite_rtv: ID3D11RenderTargetView,
    out_width: u32,
    out_height: u32,
    worker: OverlayWorker,
    overlay_tex: Option<(u32, u32, ID3D11Texture2D, ID3D11ShaderResourceView)>,
    uploaded_key: Option<OverlayFrameKey>,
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

        // Premultiplied alpha: Dst = Src + Dst*(1 - SrcA)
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
            worker: OverlayWorker::start()?,
            overlay_tex: None,
            uploaded_key: None,
        })
    }

    pub fn composite_texture(&self) -> &ID3D11Texture2D {
        &self.composite_tex
    }

    pub fn request_overlay(&mut self, cfg: &KeyboardOverlayConfig, key_mask: u64) {
        self.worker.request(OverlayFrameKey::new(cfg, key_mask));
    }

    fn upload_overlay(&mut self, gpu: &GpuContext) -> Result<()> {
        let Some(image) = self.worker.latest() else {
            return Ok(());
        };
        if self.uploaded_key == Some(image.key) {
            return Ok(());
        }
        let (w, h) = (image.width, image.height);
        let fits = matches!(&self.overlay_tex, Some((cw, ch, _, _)) if *cw == w && *ch == h);
        if !fits {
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
            self.overlay_tex = Some((w, h, tex.unwrap(), srv.unwrap()));
        }
        if let Some((_, _, tex, _)) = &self.overlay_tex {
            unsafe {
                gpu.context.UpdateSubresource(
                    tex,
                    0,
                    None,
                    image.bgra.as_ptr() as *const _,
                    w * 4,
                    0,
                );
            }
        }
        self.uploaded_key = Some(image.key);
        Ok(())
    }

    pub fn draw_overlay_onto_composite(
        &mut self,
        gpu: &GpuContext,
        cfg: &KeyboardOverlayConfig,
    ) -> Result<()> {
        self.upload_overlay(gpu)?;
        let Some((w, h, _, srv)) = &self.overlay_tex else {
            return Ok(());
        };

        // Whole-pixel origin at native size keeps the text exactly as rasterized.
        let (x, y) = overlay_origin(
            cfg,
            (self.out_width as i32, self.out_height as i32),
            (*w, *h),
        );
        let vp = D3D11_VIEWPORT {
            TopLeftX: x as f32,
            TopLeftY: y as f32,
            Width: *w as f32,
            Height: *h as f32,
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

            // Unbind SRV/RTV so VideoProcessorBlt can read composite_tex immediately.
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
    fn polled_state_lights_only_keys_that_are_down_now() {
        let down = i16::MIN;
        for (vk, bit) in POLLED_KEYS {
            let state = |v: i32| if v == vk.0 as i32 { down } else { 0 };
            assert_eq!(poll_key_mask(state), bit);
        }
        assert_eq!(poll_key_mask(|_| 0), 0);
        assert_eq!(poll_key_mask(|_| 1), 0, "since-last-call flag must not light a key");
        assert_eq!(poll_key_mask(|_| down | 1).count_ones(), 17);
    }

    #[test]
    fn left_and_right_modifiers_share_a_key() {
        assert_eq!(vk_to_key_bit(VK_LSHIFT.0), KEY_BIT_SHIFT);
        assert_eq!(vk_to_key_bit(VK_RSHIFT.0), KEY_BIT_SHIFT);
        assert_eq!(vk_to_key_bit(VK_RCONTROL.0), KEY_BIT_CTRL);
        assert_eq!(vk_to_key_bit(0x5A), 0);
    }

    #[test]
    fn taps_expire_without_a_release_event() {
        let p = InputPulses::new();
        assert_eq!(p.active_mask(0), 0);
        p.press(KEY_BIT_LMB, 1_000);
        assert_eq!(p.active_mask(1_000), KEY_BIT_LMB);
        assert_eq!(p.active_mask(1_000 + TAP_HOLD_US - 1), KEY_BIT_LMB);
        assert_eq!(p.active_mask(1_000 + TAP_HOLD_US), 0);
        assert_eq!(p.active_mask(16 * 60 * 1_000_000), 0);
    }

    #[test]
    fn scroll_follows_signed_delta_and_decays() {
        let p = InputPulses::new();
        p.scroll(120, 5_000);
        assert_eq!(p.active_mask(5_000), KEY_BIT_SCROLL_UP);
        p.scroll(0, 6_000);
        assert_eq!(p.active_mask(6_000), KEY_BIT_SCROLL_UP);
        p.scroll(-120, 7_000);
        assert_eq!(p.active_mask(7_000), KEY_BIT_SCROLL_DOWN);
        assert_eq!(p.active_mask(7_000 + SCROLL_HOLD_US), 0);
    }

    #[test]
    fn hud_follows_the_target_monitor_and_scale_then_hides() {
        use std::time::Duration;
        use windows::Win32::Foundation::RECT;
        use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsWindowVisible};

        let mut cfg = KeyboardOverlayConfig {
            burn_into_recording: true,
            show_on_screen: true,
            position_x_pct: 0.0,
            position_y_pct: 0.0,
            ..Default::default()
        };
        let hud = OnScreenKeyboardWindow::start(cfg.clone());
        let hwnd = HWND(hud.hwnd_raw as *mut _);
        let wait_for = |want: Option<(i32, i32, i32, i32)>| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let mut r = RECT::default();
                let shown = unsafe {
                    let _ = GetWindowRect(hwnd, &mut r);
                    IsWindowVisible(hwnd).as_bool()
                };
                let got = shown.then(|| (r.left, r.top, r.right - r.left, r.bottom - r.top));
                if got == want {
                    return;
                }
                assert!(Instant::now() < deadline, "HUD is at {:?}, wanted {:?}", got, want);
                thread::sleep(Duration::from_millis(5));
            }
        };

        let monitor = Rect {
            left: 40,
            top: 60,
            right: 1960,
            bottom: 1140,
        };
        hud.update(&cfg, true, monitor);
        wait_for(Some((40, 60, 430, 176)));
        cfg.scale = 0.5;
        hud.update(&cfg, true, monitor);
        wait_for(Some((40, 60, 215, 88)));
        hud.update(&cfg, false, monitor);
        wait_for(None);
    }

    #[test]
    fn overlay_stays_inside_the_target_area() {
        let cfg = KeyboardOverlayConfig {
            position_x_pct: 0.03,
            position_y_pct: 0.78,
            ..Default::default()
        };
        assert_eq!(overlay_origin(&cfg, (1920, 1080), (430, 176)), (58, 842));
        assert_eq!(overlay_origin(&cfg, (1920, 1080), (860, 352)), (58, 728));
        assert_eq!(overlay_origin(&cfg, (300, 100), (430, 176)), (0, 0));
    }

    #[test]
    fn master_switch_gates_both_burn_in_and_on_screen_visibility() {
        let mut cfg = KeyboardOverlayConfig {
            burn_into_recording: false,
            show_on_screen: true,
            disable_in_desktop_mode: false,
            ..Default::default()
        };

        assert!(!should_burn_in_overlay(&cfg, true));
        assert!(!should_burn_in_overlay(&cfg, false));
        assert!(!should_show_on_screen_overlay(&cfg, true));
        assert!(!should_show_on_screen_overlay(&cfg, false));

        cfg.burn_into_recording = true;
        cfg.disable_in_desktop_mode = true;
        assert!(should_burn_in_overlay(&cfg, true));
        assert!(!should_burn_in_overlay(&cfg, false));
        assert!(should_show_on_screen_overlay(&cfg, true));
        assert!(!should_show_on_screen_overlay(&cfg, false));

        cfg.show_on_screen = false;
        assert!(should_burn_in_overlay(&cfg, true));
        assert!(!should_show_on_screen_overlay(&cfg, true));

        cfg.disable_in_desktop_mode = false;
        cfg.show_on_screen = true;
        assert!(should_burn_in_overlay(&cfg, false));
        assert!(should_show_on_screen_overlay(&cfg, false));
    }
}
