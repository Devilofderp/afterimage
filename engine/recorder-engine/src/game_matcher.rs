use recorder_core::{
    get_window_info, query_process_exe_path, DetectionConfig, WindowInfo,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use windows::Win32::Storage::FileSystem::GetLogicalDrives;
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE,
    KEY_READ, REG_SZ,
};
use windows_core::HSTRING;

/// Built-in non-game executables (launchers, desktop utilities, browsers, wallpaper apps).
const BUILTIN_EXCLUDED_EXES: &[&str] = &[
    // Wallpaper & desktop pets living inside Steam folders
    "wallpaper32.exe",
    "wallpaper64.exe",
    "webwallpaper32.exe",
    "ui32.exe",
    "bongocat.exe",
    "bongo cat.exe",
    "bongocat_v2.exe",
    // Steam / Valve launchers & overlays
    "steam.exe",
    "steamwebhelper.exe",
    "gameoverlayui.exe",
    "steamservice.exe",
    "steamerrorreporter.exe",
    // Riot / League launchers & anti-cheat tray
    "riotclientservices.exe",
    "riotclientux.exe",
    "riotclientuxrender.exe",
    "riotclientcrashhandler.exe",
    "leagueclient.exe",
    "leagueclientux.exe",
    "leagueclientuxrender.exe",
    "vgc.exe",
    "vgtray.exe",
    // Epic / Battle.net / EA / Ubisoft / GOG launchers
    "epicgameslauncher.exe",
    "epicwebhelper.exe",
    "battlenet.exe",
    "battle.net.exe",
    "eadesktop.exe",
    "eabackgroundservice.exe",
    "upc.exe",
    "ubisoftconnect.exe",
    "galaxyclient.exe",
    // Common desktop apps, browsers, recorders, shells
    "explorer.exe",
    "discord.exe",
    "medal.exe",
    "medalencoder.exe",
    "obs64.exe",
    "obs32.exe",
    "chrome.exe",
    "vivaldi.exe",
    "msedge.exe",
    "firefox.exe",
    "opera.exe",
    "brave.exe",
    "code.exe",
    "windowsterminal.exe",
    "powershell.exe",
    "pwsh.exe",
    "cmd.exe",
    "taskmgr.exe",
    "spotify.exe",
    "afterimage.exe",
    "afterimage-engine.exe",
    "recorder-cli.exe",
    "applicationframehost.exe",
    "searchhost.exe",
    "shellexperiencehost.exe",
    "startmenuexperiencehost.exe",
    "lockapp.exe",
];

/// Built-in non-game Steam/game folder names.
const BUILTIN_EXCLUDED_FOLDERS: &[&str] = &[
    "wallpaper_engine",
    "wallpaper engine",
    "bongo cat",
    "bongocat",
    "steamworks shared",
    "steamvr",
    "steam controller configs",
    "lossless scaling",
    "borderless gaming",
];

/// Runtime host executables that are ONLY considered games when executing from inside a known game folder
/// (e.g., tModLoader running `dotnet.exe` inside `steamapps\common\tModLoader\dotnet\dotnet.exe`).
const RUNTIME_HOST_EXES: &[&str] = &[
    "dotnet.exe",
    "java.exe",
    "javaw.exe",
    "python.exe",
    "pythonw.exe",
];

/// Well-known Riot / competitive game executables recognized directly by exe name.
const KNOWN_GAME_EXES: &[(&str, &str)] = &[
    ("league of legends.exe", "League of Legends"),
    ("valorant-win64-shipping.exe", "VALORANT"),
    ("valorant.exe", "VALORANT"),
    ("lor.exe", "Legends of Runeterra"),
    ("cs2.exe", "Counter-Strike 2"),
    ("r5apex.exe", "Apex Legends"),
    ("fortniteclient-win64-shipping.exe", "Fortnite"),
    ("overwatch.exe", "Overwatch"),
    ("minecraft.windows.exe", "Minecraft"),
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetectedGame {
    pub hwnd_raw: isize,
    pub pid: u32,
    pub game_name: String,
    pub exe_name: String,
    pub exe_path: PathBuf,
    pub folder_path: PathBuf,
    pub window_title: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct DiscoveredLibraries {
    pub steam_common_dirs: Vec<PathBuf>,
    pub riot_dirs: Vec<PathBuf>,
    pub epic_manifests: HashMap<PathBuf, String>,
}

pub struct GameMatcher {
    cfg: DetectionConfig,
    libs: DiscoveredLibraries,
}

impl GameMatcher {
    pub fn new(cfg: DetectionConfig) -> Self {
        let libs = discover_game_libraries(&cfg);
        Self { cfg, libs }
    }

    pub fn reload(&mut self, cfg: DetectionConfig) {
        self.libs = discover_game_libraries(&cfg);
        self.cfg = cfg;
    }

    pub fn libraries(&self) -> &DiscoveredLibraries {
        &self.libs
    }

    /// Evaluates whether a live Win32 window represents a recordable game.
    pub fn match_window(&self, win: &WindowInfo) -> Option<DetectedGame> {
        if win.is_minimized {
            return None;
        }
        // Reject tiny utility/splash windows.
        if win.bounds.width() < 320 || win.bounds.height() < 240 {
            return None;
        }
        let exe_path = query_process_exe_path(win.pid)?;
        self.classify_candidate(win.hwnd_raw, win.pid, &win.title, &exe_path)
    }

    /// Pure classification function separated from Win32 queries so every rule is unit-testable.
    pub fn classify_candidate(
        &self,
        hwnd_raw: isize,
        pid: u32,
        window_title: &str,
        exe_path: &Path,
    ) -> Option<DetectedGame> {
        let exe_name = exe_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let exe_lower = exe_name.to_ascii_lowercase();
        let exe_path_lower = normalize_path_lower(exe_path);
        let folder_path = exe_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();

        // 1. User Never-Record list overrides everything.
        if matches_user_list(&self.cfg.never_record, &exe_lower, &exe_path_lower, window_title) {
            return None;
        }

        // 2. User Always-Record list overrides built-in exclusions & folder checks.
        if matches_user_list(&self.cfg.always_record, &exe_lower, &exe_path_lower, window_title) {
            let game_name = self
                .derive_friendly_name(exe_path, &exe_name, window_title)
                .unwrap_or_else(|| clean_exe_stem(&exe_name));
            return Some(DetectedGame {
                hwnd_raw,
                pid,
                game_name,
                exe_name,
                exe_path: exe_path.to_path_buf(),
                folder_path,
                window_title: window_title.to_string(),
                reason: "Always-Record list".to_string(),
            });
        }

        // 3. Built-in non-game / launcher exclusions.
        if BUILTIN_EXCLUDED_EXES.iter().any(|&ex| ex == exe_lower) {
            return None;
        }

        // Check excluded game folder names (Wallpaper Engine, Bongo Cat, etc.).
        if path_contains_excluded_folder(&exe_path_lower) {
            return None;
        }

        // 4. Known direct game executables (e.g., League of Legends.exe, VALORANT-Win64-Shipping.exe).
        for &(known_exe, friendly) in KNOWN_GAME_EXES {
            if exe_lower == known_exe {
                return Some(DetectedGame {
                    hwnd_raw,
                    pid,
                    game_name: friendly.to_string(),
                    exe_name,
                    exe_path: exe_path.to_path_buf(),
                    folder_path,
                    window_title: window_title.to_string(),
                    reason: "Known game executable".to_string(),
                });
            }
        }

        // 5. Steam library folder match (also covers tModLoader running `dotnet.exe` inside steamapps\common\tModLoader!).
        if self.cfg.scan_steam_libraries {
            for common_dir in &self.libs.steam_common_dirs {
                if let Some(game_folder_name) = first_subfolder_under(exe_path, common_dir) {
                    if is_excluded_folder_name(&game_folder_name) {
                        return None;
                    }
                    let game_root = common_dir.join(&game_folder_name);
                    return Some(DetectedGame {
                        hwnd_raw,
                        pid,
                        game_name: game_folder_name,
                        exe_name,
                        exe_path: exe_path.to_path_buf(),
                        folder_path: game_root,
                        window_title: window_title.to_string(),
                        reason: "Steam library folder".to_string(),
                    });
                }
            }
        }

        // 6. Epic Games manifest match.
        if self.cfg.scan_epic_games {
            for (install_loc, display_name) in &self.libs.epic_manifests {
                if path_starts_with_ci(exe_path, install_loc) {
                    return Some(DetectedGame {
                        hwnd_raw,
                        pid,
                        game_name: display_name.clone(),
                        exe_name,
                        exe_path: exe_path.to_path_buf(),
                        folder_path: install_loc.clone(),
                        window_title: window_title.to_string(),
                        reason: "Epic Games manifest".to_string(),
                    });
                }
            }
        }

        // 7. Riot Games folder match.
        if self.cfg.scan_riot_games {
            for riot_dir in &self.libs.riot_dirs {
                if let Some(sub) = first_subfolder_under(exe_path, riot_dir) {
                    let sub_lower = sub.to_ascii_lowercase();
                    if sub_lower.contains("riot client") {
                        return None;
                    }
                    let game_root = riot_dir.join(&sub);
                    return Some(DetectedGame {
                        hwnd_raw,
                        pid,
                        game_name: sub,
                        exe_name,
                        exe_path: exe_path.to_path_buf(),
                        folder_path: game_root,
                        window_title: window_title.to_string(),
                        reason: "Riot Games folder".to_string(),
                    });
                }
            }
        }

        // 8. Custom user-configured game folders.
        for custom_dir in &self.cfg.custom_game_folders {
            if let Some(sub) = first_subfolder_under(exe_path, custom_dir) {
                if is_excluded_folder_name(&sub) {
                    return None;
                }
                let game_root = custom_dir.join(&sub);
                let name = if RUNTIME_HOST_EXES.iter().any(|&r| r == exe_lower) {
                    sub
                } else {
                    self.derive_friendly_name(exe_path, &exe_name, window_title)
                        .unwrap_or(sub)
                };
                return Some(DetectedGame {
                    hwnd_raw,
                    pid,
                    game_name: name,
                    exe_name,
                    exe_path: exe_path.to_path_buf(),
                    folder_path: game_root,
                    window_title: window_title.to_string(),
                    reason: "Custom game folder".to_string(),
                });
            }
        }

        // Reject standalone runtime hosts (dotnet.exe, javaw.exe, etc.) outside recognized game folders.
        if RUNTIME_HOST_EXES.iter().any(|&r| r == exe_lower) {
            return None;
        }

        None
    }

    fn derive_friendly_name(
        &self,
        exe_path: &Path,
        exe_name: &str,
        window_title: &str,
    ) -> Option<String> {
        let exe_lower = exe_name.to_ascii_lowercase();
        for &(known_exe, friendly) in KNOWN_GAME_EXES {
            if exe_lower == known_exe {
                return Some(friendly.to_string());
            }
        }
        for common_dir in &self.libs.steam_common_dirs {
            if let Some(folder) = first_subfolder_under(exe_path, common_dir) {
                return Some(folder);
            }
        }
        for (install_loc, display_name) in &self.libs.epic_manifests {
            if path_starts_with_ci(exe_path, install_loc) {
                return Some(display_name.clone());
            }
        }
        if RUNTIME_HOST_EXES.iter().any(|&r| r == exe_lower) {
            let trimmed = window_title.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.chars().take(48).collect());
            }
        }
        Some(clean_exe_stem(exe_name))
    }

    /// Scans all current visible windows and returns the first recognized game (preferring the foreground window).
    pub fn find_running_game(&self, foreground_hwnd: Option<isize>) -> Option<DetectedGame> {
        if let Some(fg) = foreground_hwnd {
            if let Some(info) = get_window_info(windows::Win32::Foundation::HWND(fg as *mut _)) {
                if let Some(g) = self.match_window(&info) {
                    return Some(g);
                }
            }
        }
        let wins = recorder_core::enumerate_windows().ok()?;
        for w in wins {
            if let Some(g) = self.match_window(&w) {
                return Some(g);
            }
        }
        None
    }
}

fn clean_exe_stem(exe_name: &str) -> String {
    let stem = Path::new(exe_name)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| exe_name.to_string());
    for suffix in ["-Win64-Shipping", "-Win32-Shipping", "_Win64", "_x64", "64"] {
        if let Some(stripped) = stem.strip_suffix(suffix) {
            if stripped.len() >= 3 {
                return stripped.replace('_', " ").trim().to_string();
            }
        }
    }
    stem.replace('_', " ").trim().to_string()
}

fn normalize_path_lower(p: &Path) -> String {
    p.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

fn path_starts_with_ci(path: &Path, prefix: &Path) -> bool {
    let p = normalize_path_lower(path);
    let pre = normalize_path_lower(prefix);
    if pre.is_empty() {
        return false;
    }
    p == pre || p.starts_with(&format!("{}\\", pre))
}

fn first_subfolder_under(exe_path: &Path, root: &Path) -> Option<String> {
    let p = normalize_path_lower(exe_path);
    let r = normalize_path_lower(root);
    if r.is_empty() {
        return None;
    }
    let prefix = format!("{}\\", r);
    if !p.starts_with(&prefix) {
        return None;
    }
    // Extract the original-case folder name from `exe_path`.
    let orig = exe_path.to_string_lossy().replace('/', "\\");
    let rest = &orig[prefix.len()..];
    let first = rest.split('\\').next()?.trim();
    if first.is_empty() || first.to_ascii_lowercase().ends_with(".exe") {
        // Exe placed directly in the custom folder root -> use cleaned stem.
        Some(clean_exe_stem(first))
    } else {
        Some(first.to_string())
    }
}

fn is_excluded_folder_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    BUILTIN_EXCLUDED_FOLDERS.iter().any(|&f| f == lower)
}

fn path_contains_excluded_folder(exe_path_lower: &str) -> bool {
    exe_path_lower
        .split('\\')
        .any(|seg| BUILTIN_EXCLUDED_FOLDERS.iter().any(|&f| f == seg))
}

fn matches_user_list(
    list: &[String],
    exe_lower: &str,
    exe_path_lower: &str,
    window_title: &str,
) -> bool {
    let title_lower = window_title.to_ascii_lowercase();
    for entry in list {
        let e = entry.trim().to_ascii_lowercase().replace('/', "\\");
        if e.is_empty() {
            continue;
        }
        if e == exe_lower || exe_path_lower == e || exe_path_lower.contains(&format!("\\{}\\", e)) {
            return true;
        }
        if e.ends_with(".exe") && exe_lower == e {
            return true;
        }
        if !e.contains('\\') && !e.ends_with(".exe") && title_lower.contains(&e) {
            return true;
        }
    }
    false
}

fn read_reg_sz(root: HKEY, subkey: &str, value_name: &str) -> Option<String> {
    unsafe {
        let mut hkey = HKEY::default();
        let sub = HSTRING::from(subkey);
        if RegOpenKeyExW(root, &sub, Some(0), KEY_READ, &mut hkey).is_err() {
            return None;
        }
        let val_name = HSTRING::from(value_name);
        let mut reg_type = REG_SZ;
        let mut buf_bytes = vec![0u8; 1024];
        let mut cb = buf_bytes.len() as u32;
        let res = RegQueryValueExW(
            hkey,
            &val_name,
            None,
            Some(&mut reg_type),
            Some(buf_bytes.as_mut_ptr()),
            Some(&mut cb),
        );
        let _ = RegCloseKey(hkey);
        if res.is_err() || cb < 2 {
            return None;
        }
        let u16_slice =
            std::slice::from_raw_parts(buf_bytes.as_ptr() as *const u16, (cb as usize) / 2);
        let nul = u16_slice
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(u16_slice.len());
        Some(String::from_utf16_lossy(&u16_slice[..nul]))
    }
}

/// Parses Steam's `libraryfolders.vdf` to extract all Steam library root paths portably.
pub fn parse_steam_library_folders_vdf(vdf_content: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for line in vdf_content.lines() {
        let trimmed = line.trim();
        // Match lines like: "path"  "H:\\SteamLibrary"
        let parts: Vec<&str> = trimmed.split('"').collect();
        if parts.len() >= 4 && parts[1].eq_ignore_ascii_case("path") {
            let unescaped = parts[3].replace("\\\\", "\\");
            if !unescaped.is_empty() {
                let p = PathBuf::from(unescaped);
                if !paths.contains(&p) {
                    paths.push(p);
                }
            }
        }
    }
    paths
}

fn discover_game_libraries(cfg: &DetectionConfig) -> DiscoveredLibraries {
    let mut steam_common_dirs: Vec<PathBuf> = Vec::new();
    let mut riot_dirs: Vec<PathBuf> = Vec::new();
    let mut epic_manifests: HashMap<PathBuf, String> = HashMap::new();

    if cfg.scan_steam_libraries {
        let steam_root = read_reg_sz(HKEY_CURRENT_USER, r"Software\Valve\Steam", "SteamPath")
            .or_else(|| {
                read_reg_sz(
                    HKEY_LOCAL_MACHINE,
                    r"SOFTWARE\WOW6432Node\Valve\Steam",
                    "InstallPath",
                )
            })
            .or_else(|| {
                read_reg_sz(
                    HKEY_LOCAL_MACHINE,
                    r"SOFTWARE\Valve\Steam",
                    "InstallPath",
                )
            });

        if let Some(root_str) = steam_root {
            let root = PathBuf::from(root_str.replace('/', "\\"));
            let main_common = root.join("steamapps").join("common");
            if main_common.is_dir() {
                steam_common_dirs.push(main_common);
            }
            let vdf_path = root.join("steamapps").join("libraryfolders.vdf");
            if let Ok(content) = fs::read_to_string(&vdf_path) {
                for lib_root in parse_steam_library_folders_vdf(&content) {
                    let common = lib_root.join("steamapps").join("common");
                    if common.is_dir()
                        && !steam_common_dirs
                            .iter()
                            .any(|e| normalize_path_lower(e) == normalize_path_lower(&common))
                    {
                        steam_common_dirs.push(common);
                    }
                }
            }
        }
    }

    if cfg.scan_riot_games {
        // Check RiotClientInstalls.json in %ProgramData%\Riot Games
        if let Ok(prog_data) = std::env::var("ProgramData") {
            let riot_json = PathBuf::from(&prog_data)
                .join("Riot Games")
                .join("RiotClientInstalls.json");
            if let Ok(text) = fs::read_to_string(&riot_json) {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                    if let Some(obj) = val.as_object() {
                        for v in obj.values() {
                            if let Some(s) = v.as_str() {
                                // e.g. "C:/Riot Games/Riot Client/RiotClientServices.exe" -> parent of Riot Client
                                let p = PathBuf::from(s.replace('/', "\\"));
                                if let Some(riot_root) = p.parent().and_then(Path::parent) {
                                    if riot_root.is_dir()
                                        && !riot_dirs.iter().any(|e| {
                                            normalize_path_lower(e)
                                                == normalize_path_lower(riot_root)
                                        })
                                    {
                                        riot_dirs.push(riot_root.to_path_buf());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        // Also scan `<Drive>:\Riot Games` on existing logical drives portably.
        let drive_mask = unsafe { GetLogicalDrives() };
        for i in 0..26u32 {
            if (drive_mask & (1 << i)) != 0 {
                let letter = (b'A' + i as u8) as char;
                let candidate = PathBuf::from(format!("{}:\\Riot Games", letter));
                if candidate.is_dir()
                    && !riot_dirs
                        .iter()
                        .any(|e| normalize_path_lower(e) == normalize_path_lower(&candidate))
                {
                    riot_dirs.push(candidate);
                }
            }
        }
    }

    if cfg.scan_epic_games {
        if let Ok(prog_data) = std::env::var("ProgramData") {
            let manifest_dir = PathBuf::from(prog_data)
                .join("Epic")
                .join("EpicGamesLauncher")
                .join("Data")
                .join("Manifests");
            if let Ok(entries) = fs::read_dir(&manifest_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) != Some("item") {
                        continue;
                    }
                    if let Ok(text) = fs::read_to_string(&path) {
                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                            if let (Some(loc), Some(name)) = (
                                val.get("InstallLocation").and_then(|v| v.as_str()),
                                val.get("DisplayName").and_then(|v| v.as_str()),
                            ) {
                                epic_manifests.insert(PathBuf::from(loc), name.to_string());
                            }
                        }
                    }
                }
            }
        }
    }

    DiscoveredLibraries {
        steam_common_dirs,
        riot_dirs,
        epic_manifests,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_matcher() -> GameMatcher {
        let mut cfg = DetectionConfig::default();
        cfg.custom_game_folders.push(PathBuf::from(r"D:\CustomGames"));
        cfg.always_record.push("MyIndieApp.exe".to_string());
        cfg.never_record.push("IgnoredGame.exe".to_string());
        let libs = DiscoveredLibraries {
            steam_common_dirs: vec![PathBuf::from(r"X:\SteamLibrary\steamapps\common")],
            riot_dirs: vec![PathBuf::from(r"X:\Riot Games")],
            epic_manifests: HashMap::from([(
                PathBuf::from(r"X:\EpicGames\RocketLeague"),
                "Rocket League".to_string(),
            )]),
        };
        GameMatcher { cfg, libs }
    }

    #[test]
    fn recognizes_steam_tmodloader_dotnet_and_excludes_wallpaper_and_bongocat() {
        let m = test_matcher();

        // tModLoader runs dotnet.exe inside its Steam folder -> recognized as "tModLoader"
        let tmod = m.classify_candidate(
            1,
            100,
            "tModLoader v2026",
            Path::new(r"X:\SteamLibrary\steamapps\common\tModLoader\dotnet\dotnet.exe"),
        );
        assert_eq!(tmod.as_ref().map(|g| g.game_name.as_str()), Some("tModLoader"));

        // Plain dotnet.exe outside a game folder -> NOT a game
        assert!(m
            .classify_candidate(2, 101, "MyTool", Path::new(r"C:\Program Files\dotnet\dotnet.exe"))
            .is_none());

        // Wallpaper Engine & Bongo Cat inside Steam folder -> EXCLUDED
        assert!(m
            .classify_candidate(
                3,
                102,
                "Wallpaper Engine",
                Path::new(r"X:\SteamLibrary\steamapps\common\wallpaper_engine\wallpaper64.exe")
            )
            .is_none());
        assert!(m
            .classify_candidate(
                4,
                103,
                "Bongo Cat",
                Path::new(r"X:\SteamLibrary\steamapps\common\Bongo Cat\BongoCat.exe")
            )
            .is_none());
    }

    #[test]
    fn recognizes_riot_game_and_excludes_launchers() {
        let m = test_matcher();
        // League match -> YES
        let lol = m.classify_candidate(
            10,
            200,
            "League of Legends (TM) Client",
            Path::new(r"X:\Riot Games\League of Legends\Game\League of Legends.exe"),
        );
        assert_eq!(
            lol.as_ref().map(|g| g.game_name.as_str()),
            Some("League of Legends")
        );

        // League client & Riot Client -> NO
        assert!(m
            .classify_candidate(
                11,
                201,
                "League of Legends",
                Path::new(r"X:\Riot Games\League of Legends\LeagueClientUx.exe")
            )
            .is_none());
        assert!(m
            .classify_candidate(
                12,
                202,
                "Riot Client",
                Path::new(r"X:\Riot Games\Riot Client\RiotClientServices.exe")
            )
            .is_none());
    }

    #[test]
    fn always_and_never_lists_take_precedence() {
        let m = test_matcher();
        let always = m.classify_candidate(
            20,
            300,
            "My Indie Tool",
            Path::new(r"D:\Apps\MyIndieApp.exe"),
        );
        assert!(always.is_some());

        // Even inside Steam folder, never_record blocks it.
        let never = m.classify_candidate(
            21,
            301,
            "Ignored Game",
            Path::new(r"X:\SteamLibrary\steamapps\common\IgnoredGame\IgnoredGame.exe"),
        );
        assert!(never.is_none());
    }

    #[test]
    fn parses_steam_vdf_library_folders() {
        let sample = r#"
        "libraryfolders"
        {
            "0"
            {
                "path"      "C:\\Program Files (x86)\\Steam"
            }
            "1"
            {
                "path"      "D:\\SteamLibrary"
            }
        }
        "#;
        let parsed = parse_steam_library_folders_vdf(sample);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[1], PathBuf::from(r"D:\SteamLibrary"));
    }
}
