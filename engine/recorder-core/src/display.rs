use anyhow::{Context, Result};
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows_core::BOOL;
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW, MonitorFromWindow, DEVMODEW,
    ENUM_CURRENT_SETTINGS, HDC, HMONITOR, MONITORINFOEXW, MONITOR_DEFAULTTOPRIMARY,
    MONITOR_DEFAULTTONEAREST,
};
use windows_core::PCWSTR;
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetWindowLongW, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, GWL_EXSTYLE,
    WS_EX_TOOLWINDOW,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(self) -> i32 {
        (self.right - self.left).max(0)
    }

    pub fn height(self) -> i32 {
        (self.bottom - self.top).max(0)
    }

    pub fn is_empty(self) -> bool {
        self.width() <= 0 || self.height() <= 0
    }

    pub fn intersect(self, other: Rect) -> Rect {
        Rect {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        }
    }
}

impl From<RECT> for Rect {
    fn from(r: RECT) -> Self {
        Self {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MonitorInfo {
    pub handle_raw: isize,
    pub device_name: String,
    pub is_primary: bool,
    pub bounds: Rect,
    pub refresh_hz: u32,
}

fn query_monitor_refresh_hz(device_name_wide: &[u16]) -> u32 {
    let mut dm = DEVMODEW::default();
    dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
    let ok = unsafe {
        EnumDisplaySettingsW(
            PCWSTR(device_name_wide.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut dm,
        )
        .as_bool()
    };
    if ok && dm.dmDisplayFrequency >= 15 && dm.dmDisplayFrequency <= 1000 {
        dm.dmDisplayFrequency
    } else {
        60
    }
}

impl MonitorInfo {
    pub fn hmonitor(&self) -> HMONITOR {
        HMONITOR(self.handle_raw as *mut _)
    }

    pub fn width(&self) -> u32 {
        self.bounds.width() as u32
    }

    pub fn height(&self) -> u32 {
        self.bounds.height() as u32
    }
}

#[derive(Debug, Clone)]
pub struct WindowInfo {
    pub hwnd_raw: isize,
    pub title: String,
    pub pid: u32,
    pub exe_name: String,
    pub bounds: Rect,
    pub is_minimized: bool,
}

impl WindowInfo {
    pub fn hwnd(&self) -> HWND {
        HWND(self.hwnd_raw as *mut _)
    }
}

pub fn enumerate_monitors() -> Result<Vec<MonitorInfo>> {
    unsafe extern "system" fn callback(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let list = &mut *(data.0 as *mut Vec<MonitorInfo>);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmonitor, &mut info.monitorInfo as *mut _).as_bool() {
            let nul_pos = info
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.szDevice.len());
            let device_name = OsString::from_wide(&info.szDevice[..nul_pos])
                .to_string_lossy()
                .into_owned();
            let is_primary = (info.monitorInfo.dwFlags & 1) != 0; // MONITORINFOF_PRIMARY
            let refresh_hz = query_monitor_refresh_hz(&info.szDevice);
            list.push(MonitorInfo {
                handle_raw: hmonitor.0 as isize,
                device_name,
                is_primary,
                bounds: info.monitorInfo.rcMonitor.into(),
                refresh_hz,
            });
        }
        BOOL(1)
    }

    let mut monitors: Vec<MonitorInfo> = Vec::new();
    unsafe {
        let ok = EnumDisplayMonitors(
            None,
            None,
            Some(callback),
            LPARAM(&mut monitors as *mut _ as isize),
        );
        anyhow::ensure!(ok.as_bool(), "EnumDisplayMonitors failed");
    }
    Ok(monitors)
}

pub fn virtual_desktop_bounds(monitors: &[MonitorInfo]) -> Rect {
    if monitors.is_empty() {
        return Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
    }
    let left = monitors.iter().map(|m| m.bounds.left).min().unwrap();
    let top = monitors.iter().map(|m| m.bounds.top).min().unwrap();
    let right = monitors.iter().map(|m| m.bounds.right).max().unwrap();
    let bottom = monitors.iter().map(|m| m.bounds.bottom).max().unwrap();
    Rect {
        left,
        top,
        right,
        bottom,
    }
}

pub fn monitor_info_from_handle(hmonitor: HMONITOR) -> Result<MonitorInfo> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    unsafe {
        anyhow::ensure!(
            GetMonitorInfoW(hmonitor, &mut info.monitorInfo as *mut _).as_bool(),
            "GetMonitorInfoW failed"
        );
    }
    let nul_pos = info
        .szDevice
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(info.szDevice.len());
    let device_name = OsString::from_wide(&info.szDevice[..nul_pos])
        .to_string_lossy()
        .into_owned();
    let is_primary = (info.monitorInfo.dwFlags & 1) != 0;
    let refresh_hz = query_monitor_refresh_hz(&info.szDevice);
    Ok(MonitorInfo {
        handle_raw: hmonitor.0 as isize,
        device_name,
        is_primary,
        bounds: info.monitorInfo.rcMonitor.into(),
        refresh_hz,
    })
}

pub fn get_foreground_window_monitor() -> Result<MonitorInfo> {
    let hmon = unsafe {
        let fg = GetForegroundWindow();
        if !fg.0.is_null() {
            MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST)
        } else {
            MonitorFromWindow(HWND(std::ptr::null_mut()), MONITOR_DEFAULTTOPRIMARY)
        }
    };
    monitor_info_from_handle(hmon)
}

pub fn find_monitor_for_window(hwnd: HWND) -> Result<MonitorInfo> {
    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    monitor_info_from_handle(hmon)
}

pub fn get_window_extended_bounds(hwnd: HWND) -> Result<Rect> {
    let mut rect = RECT::default();
    let dwm_res = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
    };
    if dwm_res.is_ok() {
        return Ok(rect.into());
    }
    unsafe {
        GetWindowRect(hwnd, &mut rect).context("GetWindowRect failed")?;
    }
    Ok(rect.into())
}

pub fn is_window_minimized(hwnd: HWND) -> bool {
    unsafe { IsIconic(hwnd).as_bool() }
}

pub fn is_window_valid(hwnd: HWND) -> bool {
    !hwnd.0.is_null() && unsafe { IsWindow(Some(hwnd)).as_bool() }
}

pub fn query_process_exe_path(pid: u32) -> Option<std::path::PathBuf> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            windows_core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = windows::Win32::Foundation::CloseHandle(handle);
        if !ok || len == 0 {
            return None;
        }
        Some(std::path::PathBuf::from(OsString::from_wide(
            &buf[..len as usize],
        )))
    }
}

pub fn query_process_exe_name(pid: u32) -> String {
    let Some(path) = query_process_exe_path(pid) else {
        return String::new();
    };
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

pub fn get_window_info(hwnd: HWND) -> Option<WindowInfo> {
    if hwnd.0.is_null() || !is_window_valid(hwnd) {
        return None;
    }
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
            return None;
        }
        let mut cloaked: u32 = 0;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return None;
        }
        let title_len = GetWindowTextLengthW(hwnd);
        let title = if title_len > 0 {
            let mut buf = vec![0u16; (title_len + 1) as usize];
            let copied = GetWindowTextW(hwnd, &mut buf);
            if copied > 0 {
                OsString::from_wide(&buf[..copied as usize])
                    .to_string_lossy()
                    .into_owned()
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let bounds = get_window_extended_bounds(hwnd).unwrap_or(Rect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        });
        let exe_name = query_process_exe_name(pid);
        let is_minimized = IsIconic(hwnd).as_bool();
        Some(WindowInfo {
            hwnd_raw: hwnd.0 as isize,
            title,
            pid,
            exe_name,
            bounds,
            is_minimized,
        })
    }
}

pub fn get_foreground_window_info() -> Option<WindowInfo> {
    let fg = unsafe { GetForegroundWindow() };
    get_window_info(fg)
}

pub fn enumerate_windows() -> Result<Vec<WindowInfo>> {
    unsafe extern "system" fn callback(hwnd: HWND, data: LPARAM) -> BOOL {
        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
            return BOOL(1);
        }
        let mut cloaked: u32 = 0;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return BOOL(1);
        }
        let title_len = GetWindowTextLengthW(hwnd);
        if title_len <= 0 {
            return BOOL(1);
        }
        let mut buf = vec![0u16; (title_len + 1) as usize];
        let copied = GetWindowTextW(hwnd, &mut buf);
        if copied <= 0 {
            return BOOL(1);
        }
        let title = OsString::from_wide(&buf[..copied as usize])
            .to_string_lossy()
            .into_owned();
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let bounds = get_window_extended_bounds(hwnd).unwrap_or(Rect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        });
        let exe_name = query_process_exe_name(pid);
        let is_minimized = IsIconic(hwnd).as_bool();
        let list = &mut *(data.0 as *mut Vec<WindowInfo>);
        list.push(WindowInfo {
            hwnd_raw: hwnd.0 as isize,
            title,
            pid,
            exe_name,
            bounds,
            is_minimized,
        });
        BOOL(1)
    }

    let mut windows_list: Vec<WindowInfo> = Vec::new();
    unsafe {
        let _ = EnumWindows(
            Some(callback),
            LPARAM(&mut windows_list as *mut _ as isize),
        );
    }
    Ok(windows_list)
}

pub fn find_window_by_title_substring(needle: &str) -> Result<Option<WindowInfo>> {
    let lower = needle.to_lowercase();
    let list = enumerate_windows()?;
    Ok(list
        .into_iter()
        .find(|w| w.title.to_lowercase().contains(&lower)))
}
