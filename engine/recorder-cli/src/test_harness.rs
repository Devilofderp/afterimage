use anyhow::{anyhow, Context, Result};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateSolidBrush, DeleteDC,
    DeleteObject, EndPaint, FillRect, GetDC, GetDIBits, InvalidateRect, ReleaseDC, SelectObject,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS, PAINTSTRUCT, SRCCOPY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, PeekMessageW,
    PostQuitMessage, RegisterClassW, SetLayeredWindowAttributes, SetWindowPos, ShowWindow,
    TranslateMessage, CS_HREDRAW, CS_VREDRAW, HWND_TOPMOST, LWA_ALPHA, MSG, PM_REMOVE,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_SHOW, SW_SHOWNOACTIVATE,
    WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_PAINT, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_VISIBLE,
};
use windows_core::PCWSTR;

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// RGB triple for deterministic test window rendering.
#[derive(Debug, Clone, Copy)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    fn to_colorref(self) -> COLORREF {
        COLORREF((self.r as u32) | ((self.g as u32) << 8) | ((self.b as u32) << 16))
    }
}

#[derive(Debug, Clone, Copy)]
pub enum TestWindowPattern {
    /// Solid fill (ideal for deterministic overlay/border pixel checks).
    Solid(Rgb),
    /// Animated vivid cyan/blue background with a moving bright-green vertical bar (never black).
    AnimatedBar,
}

struct WindowPaintData {
    pattern: TestWindowPattern,
    tick: AtomicU32,
}

unsafe extern "system" fn test_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rc);

            let ptr = windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
            ) as *const WindowPaintData;

            if !ptr.is_null() {
                let data = &*ptr;
                match data.pattern {
                    TestWindowPattern::Solid(rgb) => {
                        let brush = CreateSolidBrush(rgb.to_colorref());
                        FillRect(hdc, &rc, brush);
                        let _ = DeleteObject(brush.into());
                    }
                    TestWindowPattern::AnimatedBar => {
                        let bg_brush = CreateSolidBrush(Rgb { r: 20, g: 130, b: 220 }.to_colorref());
                        FillRect(hdc, &rc, bg_brush);
                        let _ = DeleteObject(bg_brush.into());

                        let w = (rc.right - rc.left).max(1);
                        let h = (rc.bottom - rc.top).max(1);
                        let step = data.tick.load(Ordering::Relaxed) as i32;
                        let bar_w = (w / 6).max(32);
                        let x = (step * 12) % (w - bar_w).max(1);
                        let bar_rc = RECT {
                            left: x,
                            top: h / 8,
                            right: (x + bar_w).min(w),
                            bottom: h - (h / 8),
                        };
                        let bar_brush = CreateSolidBrush(Rgb { r: 40, g: 240, b: 90 }.to_colorref());
                        FillRect(hdc, &bar_rc, bar_brush);
                        let _ = DeleteObject(bar_brush.into());

                        // Secondary vivid orange indicator in the corner so every quadrant is clearly non-black.
                        let corner_rc = RECT {
                            left: 24,
                            top: 24,
                            right: 160,
                            bottom: 96,
                        };
                        let corner_brush =
                            CreateSolidBrush(Rgb { r: 255, g: 150, b: 30 }.to_colorref());
                        FillRect(hdc, &corner_rc, corner_brush);
                        let _ = DeleteObject(corner_brush.into());
                    }
                }
            } else {
                let brush = CreateSolidBrush(Rgb { r: 30, g: 140, b: 230 }.to_colorref());
                FillRect(hdc, &rc, brush);
                let _ = DeleteObject(brush.into());
            }

            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Manages a live Win32 window on a dedicated message-loop thread and destroys it on Drop.
pub struct TestWindowHandle {
    hwnd_raw: isize,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl TestWindowHandle {
    pub fn hwnd_raw(&self) -> isize {
        self.hwnd_raw
    }

    pub fn spawn_main(
        title: &str,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        pattern: TestWindowPattern,
    ) -> Result<Self> {
        Self::spawn_internal(
            title,
            x,
            y,
            width,
            height,
            pattern,
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            WS_EX_TOPMOST,
            None,
            false,
            false,
            None,
        )
    }

    /// Spawns an unobstructed main test window together with a same-thread owned secondary popup window
    /// (the exact hierarchy targeted by Windows 11 24H2 `GraphicsCaptureSession.IncludeSecondaryWindows`).
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_main_with_owned_popup(
        title: &str,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        base_color: Rgb,
        popup_offset_x: i32,
        popup_offset_y: i32,
        popup_w: i32,
        popup_h: i32,
        popup_color: Rgb,
    ) -> Result<Self> {
        Self::spawn_internal(
            title,
            x,
            y,
            width,
            height,
            TestWindowPattern::Solid(base_color),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            WS_EX_TOPMOST,
            None,
            false,
            false,
            Some((popup_offset_x, popup_offset_y, popup_w, popup_h, popup_color)),
        )
    }

    /// Spawns an unowned top-most layered click-through overlay (matching Discord / Game Bar window style).
    pub fn spawn_unowned_topmost_overlay(
        title: &str,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        color: Rgb,
    ) -> Result<Self> {
        Self::spawn_internal(
            title,
            x,
            y,
            width,
            height,
            TestWindowPattern::Solid(color),
            WS_POPUP | WS_VISIBLE,
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
            None,
            true,
            false,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_internal(
        title: &str,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        pattern: TestWindowPattern,
        style: windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE,
        ex_style: windows::Win32::UI::WindowsAndMessaging::WINDOW_EX_STYLE,
        owner_hwnd_raw: Option<isize>,
        layered_opaque: bool,
        activate: bool,
        same_thread_owned_popup: Option<(i32, i32, i32, i32, Rgb)>,
    ) -> Result<Self> {
        let title_owned = title.to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let ready_hwnd = Arc::new(AtomicIsize::new(0));
        let ready_clone = Arc::clone(&ready_hwnd);
        let failed = Arc::new(AtomicBool::new(false));
        let failed_clone = Arc::clone(&failed);

        let join = thread::spawn(move || unsafe {
            let Ok(hinstance) = GetModuleHandleW(None) else {
                failed_clone.store(true, Ordering::Release);
                return;
            };
            let class_name = to_wide_null("RecorderPhase1TestWindowClass");
            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(test_wnd_proc),
                hInstance: hinstance.into(),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let title_w = to_wide_null(&title_owned);
            let owner = owner_hwnd_raw.map(|h| HWND(h as *mut _));

            let Ok(hwnd) = CreateWindowExW(
                ex_style,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title_w.as_ptr()),
                style,
                x,
                y,
                width,
                height,
                owner,
                None,
                Some(hinstance.into()),
                None,
            ) else {
                failed_clone.store(true, Ordering::Release);
                return;
            };

            let paint_data = Box::new(WindowPaintData {
                pattern,
                tick: AtomicU32::new(0),
            });
            let paint_ptr = Box::into_raw(paint_data);
            windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
                paint_ptr as isize,
            );

            if layered_opaque {
                let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
            }

            if (ex_style.0 & WS_EX_TOPMOST.0) != 0 {
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
            let _ = ShowWindow(hwnd, if activate { SW_SHOW } else { SW_SHOWNOACTIVATE });
            let _ = InvalidateRect(Some(hwnd), None, true);

            let mut popup_hwnd: Option<HWND> = None;
            let mut popup_paint_ptr: *mut WindowPaintData = std::ptr::null_mut();
            if let Some((px, py, pw, ph, pcolor)) = same_thread_owned_popup {
                let ptitle = to_wide_null("Recorder Owned Secondary Popup");
                if let Ok(phwnd) = CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
                    PCWSTR(class_name.as_ptr()),
                    PCWSTR(ptitle.as_ptr()),
                    WS_POPUP | WS_VISIBLE,
                    x + px,
                    y + py,
                    pw,
                    ph,
                    Some(hwnd),
                    None,
                    Some(hinstance.into()),
                    None,
                ) {
                    let pdata = Box::new(WindowPaintData {
                        pattern: TestWindowPattern::Solid(pcolor),
                        tick: AtomicU32::new(0),
                    });
                    popup_paint_ptr = Box::into_raw(pdata);
                    windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
                        phwnd,
                        windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
                        popup_paint_ptr as isize,
                    );
                    let _ = SetWindowPos(
                        phwnd,
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                    let _ = ShowWindow(phwnd, SW_SHOWNOACTIVATE);
                    let _ = InvalidateRect(Some(phwnd), None, true);
                    popup_hwnd = Some(phwnd);
                }
            }

            ready_clone.store(hwnd.0 as isize, Ordering::Release);

            let mut msg = MSG::default();
            let mut last_anim = Instant::now();
            while !stop_clone.load(Ordering::Acquire) {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == windows::Win32::UI::WindowsAndMessaging::WM_QUIT {
                        stop_clone.store(true, Ordering::Release);
                        break;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                if matches!(pattern, TestWindowPattern::AnimatedBar)
                    && last_anim.elapsed() >= Duration::from_millis(16)
                {
                    (*paint_ptr).tick.fetch_add(1, Ordering::Relaxed);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    last_anim = Instant::now();
                }

                thread::sleep(Duration::from_millis(8));
            }

            if let Some(phwnd) = popup_hwnd {
                let _ = DestroyWindow(phwnd);
                if !popup_paint_ptr.is_null() {
                    drop(Box::from_raw(popup_paint_ptr));
                }
            }
            let _ = DestroyWindow(hwnd);
            windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
                0,
            );
            drop(Box::from_raw(paint_ptr));
        });

        let wait_start = Instant::now();
        loop {
            let h = ready_hwnd.load(Ordering::Acquire);
            if h != 0 {
                // Give DWM a brief moment to compose the freshly shown window.
                thread::sleep(Duration::from_millis(180));
                return Ok(Self {
                    hwnd_raw: h,
                    stop,
                    join: Some(join),
                });
            }
            if failed.load(Ordering::Acquire) || wait_start.elapsed() > Duration::from_secs(3) {
                stop.store(true, Ordering::Release);
                let _ = join.join();
                return Err(anyhow!("Failed to create test window '{}'", title));
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for TestWindowHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

/// Captures a desktop region via GDI `BitBlt(SRCCOPY | CAPTUREBLT)` to inspect DWM-composed pixels
/// (e.g., checking for the Windows yellow capture border around a window) and optionally writes a 24-bit BMP.
pub struct CapturedRegion {
    pub width: u32,
    pub height: u32,
    /// Top-down BGRA bytes (`width * height * 4`).
    pub bgra: Vec<u8>,
}

impl CapturedRegion {
    pub fn capture_screen_rect(x: i32, y: i32, width: i32, height: i32) -> Result<Self> {
        if width <= 0 || height <= 0 {
            return Err(anyhow!("Invalid capture region {}x{}", width, height));
        }
        unsafe {
            let screen_dc = GetDC(None);
            if screen_dc.is_invalid() {
                return Err(anyhow!("GetDC(NULL) failed"));
            }
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            let bmp = CreateCompatibleBitmap(screen_dc, width, height);
            let old = SelectObject(mem_dc, bmp.into());
            let blt_ok = BitBlt(
                mem_dc,
                0,
                0,
                width,
                height,
                Some(screen_dc),
                x,
                y,
                SRCCOPY | CAPTUREBLT,
            );

            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            };
            let mut bgra = vec![0u8; (width as usize) * (height as usize) * 4];
            let lines = GetDIBits(
                mem_dc,
                bmp,
                0,
                height as u32,
                Some(bgra.as_mut_ptr() as *mut _),
                &mut bmi,
                DIB_RGB_COLORS,
            );

            SelectObject(mem_dc, old);
            let _ = DeleteObject(bmp.into());
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);

            blt_ok.context("BitBlt screen capture failed")?;
            anyhow::ensure!(lines > 0, "GetDIBits returned 0 scanlines");

            Ok(Self {
                width: width as u32,
                height: height as u32,
                bgra,
            })
        }
    }

    /// Counts pixels along a ring (`ring_thickness` px inside/outside the target window edge)
    /// that match the Windows WGC yellow capture border hue (high R, high G, low B).
    pub fn count_yellow_border_pixels(&self, pad: u32, ring_thickness: u32) -> (u64, u64) {
        let mut yellow_hits = 0u64;
        let mut total_checked = 0u64;
        let w = self.width;
        let h = self.height;
        let min_x = pad.saturating_sub(ring_thickness);
        let max_x = (w.saturating_sub(pad)).saturating_add(ring_thickness).min(w);
        let min_y = pad.saturating_sub(ring_thickness);
        let max_y = (h.saturating_sub(pad)).saturating_add(ring_thickness).min(h);

        let inner_l = pad.saturating_add(ring_thickness);
        let inner_r = w.saturating_sub(pad.saturating_add(ring_thickness));
        let inner_t = pad.saturating_add(ring_thickness);
        let inner_b = h.saturating_sub(pad.saturating_add(ring_thickness));

        for y in min_y..max_y {
            for x in min_x..max_x {
                // Skip interior of the window; only inspect the border band around the window frame.
                if x >= inner_l && x < inner_r && y >= inner_t && y < inner_b {
                    continue;
                }
                let idx = ((y * w + x) * 4) as usize;
                let b = self.bgra[idx];
                let g = self.bgra[idx + 1];
                let r = self.bgra[idx + 2];
                total_checked += 1;
                // Windows WGC capture border is bright yellow (~RGB(255, 224, 0) / RGB(240, 200, 20)).
                if r >= 200 && g >= 170 && b <= 90 {
                    yellow_hits += 1;
                }
            }
        }
        (yellow_hits, total_checked)
    }

    pub fn save_bmp(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let row_bytes = (self.width as usize) * 3;
        let row_stride = (row_bytes + 3) & !3;
        let img_size = row_stride * (self.height as usize);
        let file_size = 54 + img_size;

        let mut buf = Vec::with_capacity(file_size);
        buf.extend_from_slice(b"BM");
        buf.extend_from_slice(&(file_size as u32).to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&54u32.to_le_bytes());

        // BITMAPINFOHEADER
        buf.extend_from_slice(&40u32.to_le_bytes());
        buf.extend_from_slice(&(self.width as i32).to_le_bytes());
        buf.extend_from_slice(&(-(self.height as i32)).to_le_bytes()); // top-down
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&24u16.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&(img_size as u32).to_le_bytes());
        buf.extend_from_slice(&2835i32.to_le_bytes());
        buf.extend_from_slice(&2835i32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());

        let pad_bytes = row_stride - row_bytes;
        for y in 0..self.height as usize {
            for x in 0..self.width as usize {
                let idx = (y * (self.width as usize) + x) * 4;
                buf.push(self.bgra[idx]);     // B
                buf.push(self.bgra[idx + 1]); // G
                buf.push(self.bgra[idx + 2]); // R
            }
            for _ in 0..pad_bytes {
                buf.push(0);
            }
        }
        std::fs::write(path, buf).with_context(|| format!("Failed to write {}", path.display()))
    }
}
