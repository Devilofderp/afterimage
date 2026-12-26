use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn find_ffmpeg_dir() -> PathBuf {
    println!("cargo:rerun-if-env-changed=FFMPEG_DIR");
    if let Ok(dir) = env::var("FFMPEG_DIR") {
        let p = PathBuf::from(dir.trim());
        if p.join("include").is_dir() && p.join("lib").is_dir() {
            return p;
        }
    }

    // Check untracked workspace-local path file (keeps machine-specific paths out of version control).
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    if let Some(workspace_root) = manifest_dir.parent().and_then(Path::parent) {
        let local_path_file = workspace_root.join("ffmpeg.local.path");
        println!("cargo:rerun-if-changed={}", local_path_file.display());
        if let Ok(content) = fs::read_to_string(&local_path_file) {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                let p = PathBuf::from(trimmed);
                if p.join("include").is_dir() && p.join("lib").is_dir() {
                    return p;
                }
            }
        }
    }

    // Check entries on PATH for an ffmpeg shared installation (bin -> parent with include/ and lib/).
    if let Ok(path_var) = env::var("PATH") {
        for entry in env::split_paths(&path_var) {
            if let Some(parent) = entry.parent() {
                if parent.join("include").join("libavcodec").is_dir()
                    && parent.join("lib").join("avcodec.lib").is_file()
                {
                    return parent.to_path_buf();
                }
            }
        }
    }

    panic!(
        "FFmpeg shared libraries not found. Set the FFMPEG_DIR environment variable (or create a local untracked ffmpeg.local.path at the workspace root) pointing to a directory containing include/, lib/, and bin/*.dll."
    );
}

fn find_profile_dir(out_path: &Path) -> Option<PathBuf> {
    let mut cur = Some(out_path);
    while let Some(p) = cur {
        if p.file_name().and_then(|n| n.to_str()) == Some("build") {
            return p.parent().map(Path::to_path_buf);
        }
        cur = p.parent();
    }
    None
}

fn copy_required_dlls(ffmpeg_bin: &Path) {
    let Ok(out_dir) = env::var("OUT_DIR") else {
        return;
    };
    let out_path = PathBuf::from(out_dir);
    let Some(profile_dir) = find_profile_dir(&out_path) else {
        return;
    };

    let targets = [profile_dir.to_path_buf(), profile_dir.join("deps")];
    let Ok(entries) = fs::read_dir(ffmpeg_bin) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if !lower.ends_with(".dll") {
            continue;
        }
        // Copy core LGPL FFmpeg runtime DLLs needed by our binaries.
        let wanted = lower.starts_with("avcodec-")
            || lower.starts_with("avformat-")
            || lower.starts_with("avutil-")
            || lower.starts_with("swresample-")
            || lower.starts_with("swscale-");
        if !wanted {
            continue;
        }
        for dst_dir in &targets {
            if !dst_dir.exists() {
                let _ = fs::create_dir_all(dst_dir);
            }
            let dst = dst_dir.join(name);
            let should_copy = match (fs::metadata(&path), fs::metadata(&dst)) {
                (Ok(src_m), Ok(dst_m)) => src_m.len() != dst_m.len(),
                (Ok(_), Err(_)) => true,
                _ => false,
            };
            if should_copy {
                let _ = fs::copy(&path, &dst);
            }
        }
    }
}

fn main() {
    let ffmpeg_dir = find_ffmpeg_dir();
    let include_dir = ffmpeg_dir.join("include");
    let lib_dir = ffmpeg_dir.join("lib");
    let bin_dir = ffmpeg_dir.join("bin");

    println!("cargo:rerun-if-changed=csrc/ffmpeg_bridge.h");
    println!("cargo:rerun-if-changed=csrc/ffmpeg_bridge.c");
    println!("cargo:rerun-if-changed=csrc/ffmpeg_media.c");
    println!("cargo:rerun-if-changed=csrc/ffmpeg_editor.c");

    cc::Build::new()
        .file("csrc/ffmpeg_bridge.c")
        .file("csrc/ffmpeg_media.c")
        .file("csrc/ffmpeg_editor.c")
        .include("csrc")
        .include(&include_dir)
        .define("COBJMACROS", None)
        .define("WIN32_LEAN_AND_MEAN", None)
        .warnings(true)
        .compile("recorder_ffmpeg_bridge");

    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=dylib=avcodec");
    println!("cargo:rustc-link-lib=dylib=avformat");
    println!("cargo:rustc-link-lib=dylib=avutil");
    println!("cargo:rustc-link-lib=dylib=swresample");
    println!("cargo:rustc-link-lib=dylib=swscale");
    println!("cargo:rustc-link-lib=dylib=d3d11");

    copy_required_dlls(&bin_dir);
}
