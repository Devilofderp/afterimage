# Afterimage

A lightweight, anti-cheat-safe automatic game and desktop recorder for Windows 11 with 5-track WASAPI audio, in-memory replay buffer clips, playtime tracking, built-in `libmpv` viewer/trimmer, and a keyboard & mouse overlay.

## Highlights

- **Zero-Copy GPU Capture:** Windows Graphics Capture (WGC) -> D3D11 VideoProcessor scaling -> NVENC/AMF/QSV/MF hardware encoding directly on the GPU. No DLL injection, no game hooks, no game memory reads, and no custom drivers.
- **5-Track Multi-Track Audio:** Track 1 Full Mix (default for Discord/players), Track 2 Microphone, Track 3 Game (WASAPI process loopback targeting the game executable, never launchers), Track 4 Voice (Discord + configurable apps), Track 5 Desktop/Music (excluding `SteelSeriesSonar.exe` playback to prevent mic echo).
- **Automatic Game Detection & Playtime:** Event-driven `SetWinEventHook` detection across Steam, Riot, Epic, and custom folders with Always/Never-Record lists, optional desktop fallback (Primary / Active / Specific / All Monitors), alt-tab stay-on-game, local SQLite playtime (total + focused), and automatic oldest-session storage cleanup (with clips exempt by default).
- **Hotkey Clips:** Continuous in-memory GOP replay buffer up to 5 minutes under a hard RAM cap that persists across game <-> desktop switches, with global `RegisterHotKey` bindings for 15s, 30s, 1m, 2m, and 5m MP4 clips.
- **Built-In Viewer & Lightweight Editor:** Embedded `libmpv` playback with live per-track mute & volume mixing, exact frame-accurate trim handles, and Discord-ready H.264/AAC MP4 export (original file is never modified).
- **Keyboard & Mouse Overlay:** Floating Direct2D keycaps and a mouse with live buttons and scroll wheel, read passively from Windows key state (never logs or saves keys), independent "Show on screen" (`WDA_EXCLUDEFROMCAPTURE` so it never doubles) and "Burn into recording" GPU pipeline toggles, hidden during desktop mode by default, with 3 visual presets (Obsidian Crimson, Minimal Glass, Compact Keys).

## Architecture

- **`afterimage-engine.exe` (Rust, `engine/`):** Persistent background tray engine handling capture, encoding, multi-track audio, replay buffer, SQLite DB, keyboard & mouse overlay, power/display/drive recovery, and a local Windows Named Pipe (`\\.\pipe\AfterimageEngine_v1`).
- **`Afterimage.exe` (C# WPF on .NET 10, `app/GameRecorder.App/`):** Desktop UI for Library, Viewer & Editor, Playtime, and Settings. Automatically starts `afterimage-engine.exe` if needed; closing the window leaves background recording active in the tray.

## Building & Packaging

1. Install Rust (MSVC toolchain), Windows 10/11 SDK (10.0.26100.0+), and the .NET 10 SDK.
2. Download an FFmpeg LGPL shared build (`include/`, `lib/`, `bin/*.dll`) and set `FFMPEG_DIR` (or create an untracked `ffmpeg.local.path` at the repo root).
3. Download a `libmpv` x64 shared build (`libmpv-2.dll`) and set `LIBMPV_DIR` (or create an untracked `libmpv.local.path` at the repo root).
4. Build a self-contained portable release folder in `dist/`:

```powershell
.\scripts\package-dist.ps1
```

5. Double-click `dist\Afterimage.exe` to run locally, or zip the entire `dist\` folder to share. Configuration is stored portably in `%LOCALAPPDATA%\Afterimage\config.toml` (or alongside the executable if a local `config.toml` is placed in the folder), and recordings default to `%USERPROFILE%\Videos\Afterimage`.
