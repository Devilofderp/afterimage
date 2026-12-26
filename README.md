# Personal Game Recorder

A lightweight, anti-cheat-safe automatic game and desktop recorder for Windows 11.

## Architecture

- **Engine (Rust, `engine/`):** Background capture, GPU scaling, hardware video encoding, and MKV/MP4 muxing using public Windows Graphics Capture (WGC), D3D11, and FFmpeg LGPL shared libraries. No DLL injection, no game memory access, and no custom drivers.
- **Desktop App (C# WPF, planned in Phase 5):** Library, settings, playtime summary, and clip viewer/trimmer communicating with the engine over a local pipe.

## Building

1. Install Rust (MSVC toolchain) and Windows 10/11 SDK (10.0.26100.0 or later).
2. Download an FFmpeg LGPL shared build (`include/`, `lib/`, `bin/*.dll`) and set `FFMPEG_DIR` (or place the path in a local, untracked `ffmpeg.local.path` file at the repo root).
3. Run:

```powershell
cargo build --release
```

Required FFmpeg LGPL DLLs are copied next to the built executables automatically.
