use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, eRender, IAudioSessionControl2, IAudioSessionManager2,
    IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_core::Interface;

/// Launchers & OS shells that must NEVER be targeted as the Game process or captured with
/// child-process trees on the Desktop track (capturing Steam/Riot clients with children would
/// pull game audio onto Track 5).
pub const LAUNCHER_EXECUTABLES: &[&str] = &[
    "steam.exe",
    "steamwebhelper.exe",
    "gameoverlayui.exe",
    "riotclientservices.exe",
    "riotclientux.exe",
    "riotclientuxrender.exe",
    "leagueclient.exe",
    "leagueclientux.exe",
    "leagueclientuxrender.exe",
    "epicgameslauncher.exe",
    "epicwebhelper.exe",
    "battlenet.exe",
    "eadesktop.exe",
    "upc.exe",
    "galaxyclient.exe",
    "explorer.exe",
];

/// SteelSeries Sonar process excluded from Track 5 so its processed mic loopback never echoes.
pub const SONAR_EXECUTABLES: &[&str] = &["steelseriessonar.exe"];

/// Recorder's own executables excluded from Track 5 to avoid feedback loops.
pub const SELF_EXECUTABLES: &[&str] = &[
    "afterimage-engine.exe",
    "recorder-cli.exe",
    "afterimage.exe",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub is_capture: bool,
}

#[derive(Debug, Clone)]
pub struct ProcessNode {
    pub pid: u32,
    pub parent_pid: u32,
    pub exe_name_lower: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackPidAssignment {
    pub game_pid: Option<u32>,
    pub voice_pids: Vec<u32>,
    pub desktop_pids: Vec<u32>,
}

pub struct ComInitGuard {
    should_uninit: bool,
}

impl ComInitGuard {
    pub fn init_mta() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        // S_OK (0) or S_FALSE (1) mean we must pair with CoUninitialize; RPC_E_CHANGED_MODE means already initialized as STA.
        Self {
            should_uninit: hr.is_ok(),
        }
    }
}

impl Drop for ComInitGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

fn device_id_string(dev: &IMMDevice) -> Result<String> {
    unsafe {
        let pwstr = dev.GetId().context("IMMDevice::GetId failed")?;
        let s = pwstr.to_string().unwrap_or_default();
        windows::Win32::System::Com::CoTaskMemFree(Some(pwstr.0 as *const _));
        Ok(s)
    }
}

fn device_friendly_name(dev: &IMMDevice) -> String {
    unsafe {
        let Ok(store) = dev.OpenPropertyStore(STGM_READ) else {
            return "Unknown Audio Device".to_string();
        };
        let Ok(prop) = store.GetValue(&PKEY_Device_FriendlyName) else {
            return "Unknown Audio Device".to_string();
        };
        let s = prop.to_string();
        if s.is_empty() {
            "Unknown Audio Device".to_string()
        } else {
            s
        }
    }
}

pub fn enumerate_audio_devices(is_capture: bool) -> Result<Vec<AudioDeviceInfo>> {
    let _com = ComInitGuard::init_mta();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .context("CoCreateInstance(MMDeviceEnumerator) failed")?;
        let data_flow = if is_capture { eCapture } else { eRender };

        let default_id = enumerator
            .GetDefaultAudioEndpoint(data_flow, eConsole)
            .or_else(|_| enumerator.GetDefaultAudioEndpoint(data_flow, eCommunications))
            .ok()
            .and_then(|d| device_id_string(&d).ok());

        let collection = enumerator
            .EnumAudioEndpoints(data_flow, DEVICE_STATE_ACTIVE)
            .context("EnumAudioEndpoints failed")?;
        let count = collection.GetCount().unwrap_or(0);
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count {
            if let Ok(dev) = collection.Item(i) {
                if let Ok(id) = device_id_string(&dev) {
                    let name = device_friendly_name(&dev);
                    let is_default = default_id.as_deref() == Some(id.as_str());
                    out.push(AudioDeviceInfo {
                        id,
                        name,
                        is_default,
                        is_capture,
                    });
                }
            }
        }
        // Put default device first for clean UX.
        out.sort_by(|a, b| b.is_default.cmp(&a.is_default).then_with(|| a.name.cmp(&b.name)));
        Ok(out)
    }
}

pub fn enumerate_capture_devices() -> Result<Vec<AudioDeviceInfo>> {
    enumerate_audio_devices(true)
}

pub fn enumerate_render_devices() -> Result<Vec<AudioDeviceInfo>> {
    enumerate_audio_devices(false)
}

pub fn default_capture_device_id() -> Option<String> {
    let _com = ComInitGuard::init_mta();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let dev = enumerator
            .GetDefaultAudioEndpoint(eCapture, eCommunications)
            .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eConsole))
            .ok()?;
        device_id_string(&dev).ok()
    }
}

pub fn default_render_device_id() -> Option<String> {
    let _com = ComInitGuard::init_mta();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let dev = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .or_else(|_| enumerator.GetDefaultAudioEndpoint(eRender, eCommunications))
            .ok()?;
        device_id_string(&dev).ok()
    }
}

/// Discovers every process ID that currently has an open audio session on any active render endpoint
/// (covers speakers, headsets, and virtual endpoints such as Sonar Gaming/Chat/Media).
pub fn active_audio_session_pids() -> Vec<u32> {
    let _com = ComInitGuard::init_mta();
    let mut pids = HashSet::new();
    unsafe {
        let Ok(enumerator) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return Vec::new();
        };
        let Ok(collection) = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else {
            return Vec::new();
        };
        let count = collection.GetCount().unwrap_or(0);
        for i in 0..count {
            let Ok(dev) = collection.Item(i) else {
                continue;
            };
            let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                continue;
            };
            let Ok(sess_enum) = mgr.GetSessionEnumerator() else {
                continue;
            };
            let scount = sess_enum.GetCount().unwrap_or(0);
            for s in 0..scount {
                let Ok(ctrl) = sess_enum.GetSession(s) else {
                    continue;
                };
                let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
                    continue;
                };
                // Skip system sounds pseudo-session (PID 0).
                if let Ok(pid) = ctrl2.GetProcessId() {
                    if pid != 0 {
                        pids.insert(pid);
                    }
                }
            }
        }
    }
    let mut out: Vec<u32> = pids.into_iter().collect();
    out.sort_unstable();
    out
}

pub fn snapshot_process_tree() -> HashMap<u32, ProcessNode> {
    let mut map = HashMap::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return map;
        };
        let mut entry = PROCESSENTRY32W::default();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let nul = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..nul]).to_ascii_lowercase();
                map.insert(
                    entry.th32ProcessID,
                    ProcessNode {
                        pid: entry.th32ProcessID,
                        parent_pid: entry.th32ParentProcessID,
                        exe_name_lower: name,
                    },
                );
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    map
}

pub fn is_launcher_exe(exe_lower: &str) -> bool {
    LAUNCHER_EXECUTABLES.iter().any(|&l| l == exe_lower)
}

pub fn is_sonar_exe(exe_lower: &str) -> bool {
    SONAR_EXECUTABLES.iter().any(|&s| s == exe_lower)
}

pub fn is_self_exe(exe_lower: &str) -> bool {
    SELF_EXECUTABLES.iter().any(|&s| s == exe_lower)
}

fn collect_ancestors(pid: u32, tree: &HashMap<u32, ProcessNode>) -> Vec<u32> {
    let mut out = Vec::new();
    let mut cur = pid;
    let mut visited = HashSet::new();
    visited.insert(cur);
    for _ in 0..32 {
        let Some(node) = tree.get(&cur) else {
            break;
        };
        let parent = node.parent_pid;
        if parent == 0 || !visited.insert(parent) || !tree.contains_key(&parent) {
            break;
        }
        out.push(parent);
        cur = parent;
    }
    out
}

fn is_descendant_of(pid: u32, possible_ancestor: u32, tree: &HashMap<u32, ProcessNode>) -> bool {
    if pid == possible_ancestor {
        return true;
    }
    collect_ancestors(pid, tree).contains(&possible_ancestor)
}

/// Removes any PID whose ancestor is already present in `candidates`, since Windows
/// `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE` automatically captures child processes.
fn deduplicate_process_trees(
    candidates: &HashSet<u32>,
    tree: &HashMap<u32, ProcessNode>,
) -> Vec<u32> {
    let mut out: Vec<u32> = candidates
        .iter()
        .copied()
        .filter(|&pid| {
            !collect_ancestors(pid, tree)
                .into_iter()
                .any(|anc| candidates.contains(&anc))
        })
        .collect();
    out.sort_unstable();
    out
}

/// Assigns active audio-producing processes into strictly separated Track 3 (Game),
/// Track 4 (Voice), and Track 5 (Desktop/Music) buckets with zero overlap and zero launcher/Sonar leakage.
pub fn classify_audio_pids(
    active_session_pids: &[u32],
    tree: &HashMap<u32, ProcessNode>,
    requested_game_pid: Option<u32>,
    voice_exes: &[String],
    exclude_sonar_playback: bool,
    current_pid: u32,
) -> TrackPidAssignment {
    let voice_set: HashSet<String> = voice_exes
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    // Never allow a launcher process to be assigned as Track 3 Game.
    let game_pid = requested_game_pid.filter(|&pid| {
        if pid == 0 || pid == current_pid {
            return false;
        }
        tree.get(&pid)
            .map(|n| !is_launcher_exe(&n.exe_name_lower) && !is_self_exe(&n.exe_name_lower))
            .unwrap_or(true)
    });

    // Ancestors of the active game (e.g., Steam, Riot Client, League Client) MUST be excluded
    // from Track 5 because INCLUDE_TARGET_PROCESS_TREE on a launcher would capture the game too!
    let game_ancestors: HashSet<u32> = game_pid
        .map(|gp| collect_ancestors(gp, tree).into_iter().collect())
        .unwrap_or_default();

    let mut voice_candidates = HashSet::new();
    let mut desktop_candidates = HashSet::new();

    for &pid in active_session_pids {
        if pid == 0 || pid == current_pid {
            continue;
        }
        let Some(node) = tree.get(&pid) else {
            continue;
        };
        let exe = node.exe_name_lower.as_str();

        if is_self_exe(exe) {
            continue;
        }
        if exclude_sonar_playback && is_sonar_exe(exe) {
            continue;
        }
        if let Some(gp) = game_pid {
            if is_descendant_of(pid, gp, tree) || game_ancestors.contains(&pid) {
                continue;
            }
        }

        // Check if this process or a non-launcher ancestor is a configured Voice app (e.g. Discord.exe).
        let is_voice = voice_set.contains(exe)
            || collect_ancestors(pid, tree).into_iter().any(|anc| {
                tree.get(&anc).is_some_and(|an| {
                    !is_launcher_exe(&an.exe_name_lower) && voice_set.contains(&an.exe_name_lower)
                })
            });

        if is_voice {
            voice_candidates.insert(pid);
            continue;
        }

        // Never capture launchers/explorer on Track 5 (they spawn games and unrelated apps).
        if is_launcher_exe(exe) {
            continue;
        }

        desktop_candidates.insert(pid);
    }

    // Remove from desktop any PID that is a descendant of a voice candidate (so Voice never leaks into Desktop).
    let voice_roots = deduplicate_process_trees(&voice_candidates, tree);
    desktop_candidates.retain(|&pid| {
        !voice_roots
            .iter()
            .any(|&vp| is_descendant_of(pid, vp, tree))
    });
    let desktop_roots = deduplicate_process_trees(&desktop_candidates, tree);

    TrackPidAssignment {
        game_pid,
        voice_pids: voice_roots,
        desktop_pids: desktop_roots,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SplitAppPidAssignment {
    pub game_pid: Option<u32>,
    /// One deduplicated process-tree root PID list per configured app source index.
    pub app_pids: Vec<Vec<u32>>,
    /// Any remaining non-launcher, non-self, non-Sonar audio processes.
    pub desktop_pids: Vec<u32>,
}

/// Assigns active audio-producing processes into strictly separated Game, per-application
/// source buckets (e.g., Discord.exe, Spotify.exe), and remaining Desktop audio with zero overlap.
pub fn classify_split_app_pids(
    active_session_pids: &[u32],
    tree: &HashMap<u32, ProcessNode>,
    requested_game_pid: Option<u32>,
    app_executables: &[String],
    exclude_sonar_playback: bool,
    current_pid: u32,
) -> SplitAppPidAssignment {
    let app_exes_lower: Vec<String> = app_executables
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();

    let game_pid = requested_game_pid.filter(|&pid| {
        if pid == 0 || pid == current_pid {
            return false;
        }
        tree.get(&pid)
            .map(|n| !is_launcher_exe(&n.exe_name_lower) && !is_self_exe(&n.exe_name_lower))
            .unwrap_or(true)
    });

    let game_ancestors: HashSet<u32> = game_pid
        .map(|gp| collect_ancestors(gp, tree).into_iter().collect())
        .unwrap_or_default();

    let mut app_candidates: Vec<HashSet<u32>> = vec![HashSet::new(); app_exes_lower.len()];
    let mut desktop_candidates = HashSet::new();

    for &pid in active_session_pids {
        if pid == 0 || pid == current_pid {
            continue;
        }
        let Some(node) = tree.get(&pid) else {
            continue;
        };
        let exe = node.exe_name_lower.as_str();

        if is_self_exe(exe) {
            continue;
        }
        if exclude_sonar_playback && is_sonar_exe(exe) {
            continue;
        }
        if let Some(gp) = game_pid {
            if is_descendant_of(pid, gp, tree) || game_ancestors.contains(&pid) {
                continue;
            }
        }

        let ancestors = collect_ancestors(pid, tree);
        let mut matched_app_idx: Option<usize> = None;
        for (idx, target_exe) in app_exes_lower.iter().enumerate() {
            if target_exe.is_empty() {
                continue;
            }
            let direct = exe == target_exe;
            let via_ancestor = ancestors.iter().any(|anc| {
                tree.get(anc).is_some_and(|an| {
                    !is_launcher_exe(&an.exe_name_lower) && an.exe_name_lower == *target_exe
                })
            });
            if direct || via_ancestor {
                matched_app_idx = Some(idx);
                break;
            }
        }

        if let Some(idx) = matched_app_idx {
            app_candidates[idx].insert(pid);
            continue;
        }

        if is_launcher_exe(exe) {
            continue;
        }

        desktop_candidates.insert(pid);
    }

    let mut app_pids = Vec::with_capacity(app_candidates.len());
    let mut all_app_roots = Vec::new();
    for cands in &app_candidates {
        let roots = deduplicate_process_trees(cands, tree);
        all_app_roots.extend(roots.iter().copied());
        app_pids.push(roots);
    }

    desktop_candidates.retain(|&pid| {
        !all_app_roots
            .iter()
            .any(|&ap| is_descendant_of(pid, ap, tree))
    });
    let desktop_roots = deduplicate_process_trees(&desktop_candidates, tree);

    SplitAppPidAssignment {
        game_pid,
        app_pids,
        desktop_pids: desktop_roots,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(pid: u32, parent_pid: u32, exe: &str) -> (u32, ProcessNode) {
        (
            pid,
            ProcessNode {
                pid,
                parent_pid,
                exe_name_lower: exe.to_ascii_lowercase(),
            },
        )
    }

    #[test]
    fn separates_game_voice_desktop_and_blocks_launchers_and_sonar() {
        let tree: HashMap<u32, ProcessNode> = [
            node(100, 4, "explorer.exe"),
            node(200, 100, "steam.exe"),
            node(201, 200, "steamwebhelper.exe"),
            node(300, 200, "MyGame.exe"),
            node(301, 300, "MyGameAudioWorker.exe"),
            node(400, 100, "Discord.exe"),
            node(401, 400, "Discord.exe"),
            node(500, 100, "Spotify.exe"),
            node(501, 500, "Spotify.exe"),
            node(600, 100, "SteelSeriesSonar.exe"),
            node(700, 100, "LeagueClientUx.exe"),
            node(999, 100, "afterimage-engine.exe"),
        ]
        .into_iter()
        .collect();

        let active = vec![100, 200, 201, 300, 301, 400, 401, 500, 501, 600, 700, 999];
        let res = classify_audio_pids(
            &active,
            &tree,
            Some(300),
            &["Discord.exe".to_string()],
            true,
            999,
        );

        assert_eq!(res.game_pid, Some(300));
        // Only root Discord (400), not duplicate child (401).
        assert_eq!(res.voice_pids, vec![400]);
        // Only root Spotify (500); Steam, Explorer, Sonar, LeagueClientUx, Game, Discord, and Self all excluded!
        assert_eq!(res.desktop_pids, vec![500]);
    }

    #[test]
    fn refuses_launcher_as_game_pid() {
        let tree: HashMap<u32, ProcessNode> = [
            node(200, 100, "steam.exe"),
            node(250, 100, "RiotClientServices.exe"),
            node(260, 250, "LeagueClientUx.exe"),
        ]
        .into_iter()
        .collect();

        let r1 = classify_audio_pids(&[], &tree, Some(200), &[], true, 999);
        assert_eq!(r1.game_pid, None);
        let r2 = classify_audio_pids(&[], &tree, Some(250), &[], true, 999);
        assert_eq!(r2.game_pid, None);
        let r3 = classify_audio_pids(&[], &tree, Some(260), &[], true, 999);
        assert_eq!(r3.game_pid, None);
    }

    #[test]
    fn split_app_pids_separates_game_discord_spotify_and_desktop() {
        let tree: HashMap<u32, ProcessNode> = [
            node(100, 4, "explorer.exe"),
            node(200, 100, "steam.exe"),
            node(300, 200, "Game.exe"),
            node(301, 300, "GameAudio.exe"),
            node(400, 100, "Discord.exe"),
            node(401, 400, "Discord.exe"),
            node(500, 100, "Spotify.exe"),
            node(501, 500, "Spotify.exe"),
            node(600, 100, "chrome.exe"),
            node(700, 100, "SteelSeriesSonar.exe"),
            node(999, 100, "afterimage-engine.exe"),
        ]
        .into_iter()
        .collect();

        let active = vec![100, 200, 300, 301, 400, 401, 500, 501, 600, 700, 999];
        let apps = vec!["Discord.exe".to_string(), "Spotify.exe".to_string()];
        let res = classify_split_app_pids(&active, &tree, Some(300), &apps, true, 999);

        assert_eq!(res.game_pid, Some(300));
        assert_eq!(res.app_pids.len(), 2);
        assert_eq!(res.app_pids[0], vec![400]);
        assert_eq!(res.app_pids[1], vec![500]);
        assert_eq!(res.desktop_pids, vec![600]);
    }
}
