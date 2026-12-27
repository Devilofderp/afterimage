use anyhow::{Context, Result};
use std::path::Path;
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_SZ,
};
use windows_core::HSTRING;

const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "Afterimage";
const LEGACY_VALUE_NAME: &str = "GameRecorder";

/// Enables or disables starting the background recorder engine automatically at Windows sign-in.
/// Uses the standard user-level `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` key (no admin required).
pub fn set_start_with_windows(enabled: bool, engine_exe_path: &Path) -> Result<()> {
    unsafe {
        let mut hkey = HKEY::default();
        let sub = HSTRING::from(RUN_SUBKEY);
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            &sub,
            Some(0),
            KEY_SET_VALUE,
            &mut hkey,
        )
        .ok()
        .context("Failed to open HKCU Run registry key")?;

        // Clean up any legacy pre-rebrand Run entry if present.
        let legacy_name = HSTRING::from(LEGACY_VALUE_NAME);
        let _ = RegDeleteValueW(hkey, &legacy_name);

        let name = HSTRING::from(VALUE_NAME);
        let res = if enabled {
            let cmd = format!("\"{}\" --tray", engine_exe_path.display());
            let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes = std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
            RegSetValueExW(hkey, &name, Some(0), REG_SZ, Some(bytes))
                .ok()
                .context("RegSetValueExW failed for Afterimage autostart")
        } else {
            let del = RegDeleteValueW(hkey, &name);
            // ERROR_FILE_NOT_FOUND (2) is fine when already disabled.
            if del.is_ok() || del.0 == 2 {
                Ok(())
            } else {
                Err(anyhow::anyhow!(
                    "RegDeleteValueW failed with code {}",
                    del.0
                ))
            }
        };

        let _ = RegCloseKey(hkey);
        res
    }
}

pub fn is_start_with_windows_enabled() -> bool {
    unsafe {
        let mut hkey = HKEY::default();
        let sub = HSTRING::from(RUN_SUBKEY);
        if RegOpenKeyExW(HKEY_CURRENT_USER, &sub, Some(0), KEY_READ, &mut hkey).is_err() {
            return false;
        }
        let name = HSTRING::from(VALUE_NAME);
        let mut reg_type = REG_SZ;
        let mut cb = 0u32;
        let exists = RegQueryValueExW(hkey, &name, None, Some(&mut reg_type), None, Some(&mut cb))
            .is_ok()
            && cb > 2;
        let _ = RegCloseKey(hkey);
        exists
    }
}
