mod test_harness;

use anyhow::{anyhow, Result};
use recorder_audio::{
    active_audio_session_pids, classify_audio_pids, enumerate_capture_devices,
    enumerate_render_devices, snapshot_process_tree, AudioTrackId, AUDIO_SAMPLE_RATE,
};
use recorder_capture::{
    ensure_winrt_initialized, set_synthetic_key_mask_for_test, CapturePipeline, CaptureSourceSpec, GpuContext,
    PipelineSummary, WgcCaptureOptions, WgcCaptureSession,
};
use recorder_core::display::virtual_desktop_bounds;
use recorder_core::{
    default_config_path, default_recordings_dir, enumerate_monitors, enumerate_windows,
    find_window_by_title_substring, format_session_filename, get_window_extended_bounds,
    AudioConfig, CaptureMethod, EncoderBackend, EncoderPreset, KeyboardOverlayConfig,
    OverlayIncludeStrategy, RateControl,
    RecorderConfig, VideoCodec, VideoQualityConfig,
};
use recorder_ffmpeg::FfmpegHwDevice;
use std::path::{Path, PathBuf};
use std::time::Duration;
use test_harness::{CapturedRegion, Rgb, TestWindowHandle, TestWindowPattern};
use tracing_subscriber::EnvFilter;
use windows::Win32::Foundation::HWND;

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

fn print_usage() {
    println!(
        "recorder-cli\n\
         \n\
         Subcommands:\n\
           probe                        Inspect GPU, monitors, portable paths, and hardware encoders\n\
           list-monitors                List connected monitors and virtual desktop bounds\n\
           list-windows                 List visible top-level windows\n\
           list-audio                   List audio capture/render devices and active audio sessions\n\
           record [options]             Record desktop, all-monitors, or a window to MKV\n\
             --source desktop|all-monitors|window   (default: desktop)\n\
             --monitor <device-name>    Specific monitor for desktop capture (default: primary)\n\
             --window <substring>       Window title substring (for --source window)\n\
             --duration <secs>          Recording length in seconds (default: 5)\n\
             --output <path.mkv>        Output MKV path\n\
             --width <px> --height <px> Output size (default: 1920x1080)\n\
             --fps <n>                  Capture FPS (default: 60)\n\
             --codec h264|hevc|av1      Requested codec (default: hevc; >4096 enforces hevc)\n\
             --bitrate <mbps>           Target VBR bitrate in Mbps (overrides CQ-VBR)\n\
             --cqp <0..51>              Constant QP value (overrides VBR)\n\
             --cq <0..51> --peak <mbps> CQ-VBR quality and peak bitrate (default: 19 / 50)\n\
             --preset fast|balanced|quality  Encoder preset (default: quality)\n\
             --capture auto|wgc|dxgi    Capture backend (default: auto)\n\
             --audio on|off             Multi-track WASAPI AAC audio (default: on)\n\
             --mic-dsp on|off           Enable mic noise gate (-50 dB) + noise suppression (default: off)\n\
             --overlays exclude|secondary|cropped|auto (default: exclude)\n\
             --key-churn                Burn in the overlay while its keys change every 40 ms\n\
             --border on|off            Windows yellow capture border (default: off)\n\
           verify-border [--output-dir <dir>]\n\
           verify-overlays [--output-dir <dir>]\n\
           verify-switch [--output-dir <dir>] [--segment-secs <n>]\n\
           verify-all-monitors [--output-dir <dir>] [--duration <secs>]\n\
           verify-audio [--output-dir <dir>] [--duration <secs>]\n\
           verify-auto [--output-dir <dir>]\n\
           verify-clips [--output-dir <dir>]\n\
           verify-export --input <path> --output <path.mp4> --start <sec> --end <sec>\n\
           verify-keyboard [--output-dir <dir>] [--stills-only]"
    );
}

fn find_arg(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].clone())
}

fn parse_codec(s: &str) -> Result<VideoCodec> {
    match s.to_ascii_lowercase().as_str() {
        "h264" | "avc" => Ok(VideoCodec::H264),
        "hevc" | "h265" => Ok(VideoCodec::Hevc),
        "av1" => Ok(VideoCodec::Av1),
        other => Err(anyhow!("Unsupported codec '{}'", other)),
    }
}

fn print_summary(summary: &PipelineSummary) {
    println!("\n=== PIPELINE SUMMARY ===");
    println!("GPU Adapter:       {}", summary.adapter_name);
    println!("Hardware Encoder:  {}", summary.encoder_name);
    println!(
        "Output Format:     {}x{} @ {} FPS",
        summary.width, summary.height, summary.fps
    );
    println!("Elapsed:           {:.2} s", summary.metrics.elapsed_secs);
    println!(
        "Frames Encoded:    {} (repeated static: {}, dropped slots: {})",
        summary.metrics.encoded_frames,
        summary.metrics.repeated_frames,
        summary.metrics.dropped_frames
    );
    println!(
        "Frame Work Time:   avg={:.3} ms  p99={:.3} ms  max={:.3} ms  (budget={:.2} ms)",
        summary.metrics.avg_frame_work_ms,
        summary.metrics.p99_frame_work_ms,
        summary.metrics.max_frame_work_ms,
        1000.0 / summary.fps as f64
    );
    println!(
        "Encode Stage:      avg={:.3} ms  max={:.3} ms",
        summary.metrics.avg_stages.encode_ms, summary.metrics.max_stages.encode_ms
    );
    println!(
        "Process Overhead:  CPU={:.2}%  PeakWS={:.1} MB  PeakPrivate={:.1} MB",
        summary.metrics.avg_process_cpu_percent,
        summary.metrics.peak_working_set_mb,
        summary.metrics.peak_private_commit_mb
    );
    if let Some(b) = &summary.metrics.gpu_before {
        println!(
            "GPU Before:        util={:.0}%  nvenc={:.0}%  vram={:.0} MiB",
            b.gpu_util_percent, b.encoder_util_percent, b.vram_used_mb
        );
    }
    if let Some(d) = &summary.metrics.gpu_during {
        println!(
            "GPU During:        util={:.0}%  nvenc={:.0}%  vram={:.0} MiB",
            d.gpu_util_percent, d.encoder_util_percent, d.vram_used_mb
        );
    }
    println!("Segments ({}):", summary.segments.len());
    for (idx, seg) in summary.segments.iter().enumerate() {
        println!(
            "  [{}] {} | source='{}' | v_pkts={} | a_pkts={} ({} tracks) | bytes={} | start_pts={} | starts_on_keyframe={}",
            idx + 1,
            seg.path.display(),
            seg.source_label,
            seg.packets_written,
            seg.audio_packets_written,
            seg.audio_track_count,
            seg.bytes_written,
            seg.start_pts,
            seg.first_packet_is_keyframe
        );
    }
}

fn cmd_probe() -> Result<()> {
    ensure_winrt_initialized();
    let gpu = GpuContext::new()?;
    let hw = FfmpegHwDevice::from_d3d11_device(&gpu.device)?;
    let monitors = enumerate_monitors()?;
    let vbounds = virtual_desktop_bounds(&monitors);
    let cfg = RecorderConfig::load_default().unwrap_or_default();

    println!("=== HARDWARE & PORTABLE PATHS ===");
    println!(
        "GPU Adapter:        {} ({} MiB dedicated VRAM)",
        gpu.adapter_name, gpu.dedicated_vram_mb
    );
    println!("Default Config:     {}", default_config_path().display());
    println!(
        "Portable Save Dir:  {}",
        default_recordings_dir().display()
    );
    println!(
        "Resolved Save Dir:  {}",
        cfg.storage.resolved_output_dir().display()
    );
    println!(
        "Virtual Desktop:    {}x{} (origin {},{})",
        vbounds.width(),
        vbounds.height(),
        vbounds.left,
        vbounds.top
    );
    println!("\n=== MONITORS ({}) ===", monitors.len());
    for m in &monitors {
        println!(
            "  {}  primary={}  {}x{} at ({},{})",
            m.device_name,
            m.is_primary,
            m.width(),
            m.height(),
            m.bounds.left,
            m.bounds.top
        );
    }

    println!("\n=== HARDWARE ENCODER CAPABILITIES ===");
    for cap in hw.probe_encoders() {
        println!(
            "  {:<12} ({:<24} / {:<11}) available={:<5} zero_copy_d3d11={:<5} {}",
            cap.ffmpeg_name,
            cap.backend.display_name(),
            cap.codec.display_name(),
            cap.available,
            cap.zero_copy_d3d11,
            cap.detail
        );
    }
    Ok(())
}

fn cmd_list_monitors() -> Result<()> {
    let monitors = enumerate_monitors()?;
    let vbounds = virtual_desktop_bounds(&monitors);
    for m in &monitors {
        println!(
            "{} | primary={} | {}x{} | rect=({},{})..({},{})",
            m.device_name,
            m.is_primary,
            m.width(),
            m.height(),
            m.bounds.left,
            m.bounds.top,
            m.bounds.right,
            m.bounds.bottom
        );
    }
    println!(
        "Virtual desktop: {}x{} ({},{})..({},{})",
        vbounds.width(),
        vbounds.height(),
        vbounds.left,
        vbounds.top,
        vbounds.right,
        vbounds.bottom
    );
    Ok(())
}

fn cmd_list_windows() -> Result<()> {
    let list = enumerate_windows()?;
    for w in list {
        println!(
            "HWND=0x{:X} | pid={:<6} | exe={:<28} | {}x{} | min={} | {}",
            w.hwnd_raw,
            w.pid,
            w.exe_name,
            w.bounds.width(),
            w.bounds.height(),
            w.is_minimized,
            w.title
        );
    }
    Ok(())
}

fn cmd_record(args: &[String]) -> Result<()> {
    ensure_winrt_initialized();
    let source_arg = find_arg(args, "--source").unwrap_or_else(|| "desktop".to_string());
    let duration_secs: f64 = find_arg(args, "--duration")
        .as_deref()
        .unwrap_or("5")
        .parse()?;
    let fps: u32 = find_arg(args, "--fps").as_deref().unwrap_or("60").parse()?;
    let codec = match find_arg(args, "--codec") {
        Some(c) => parse_codec(&c)?,
        None => VideoCodec::Hevc,
    };
    let rate_control = if let Some(mbps_s) = find_arg(args, "--bitrate") {
        let mbps: u32 = mbps_s.parse()?;
        let kbps = mbps.clamp(1, 200) * 1000;
        RateControl::Vbr {
            target_kbps: kbps,
            max_kbps: kbps + (kbps / 2),
        }
    } else if let Some(cqp_s) = find_arg(args, "--cqp") {
        let qp: u32 = cqp_s.parse()?;
        RateControl::Cqp { qp }
    } else if let Some(cq_s) = find_arg(args, "--cq") {
        let peak: u32 = find_arg(args, "--peak").as_deref().unwrap_or("50").parse()?;
        RateControl::CqVbr {
            cq: cq_s.parse()?,
            max_bitrate_kbps: Some(peak.clamp(1, 200) * 1000),
        }
    } else {
        RateControl::default()
    };
    let preset = match find_arg(args, "--preset").as_deref() {
        Some("fast") => EncoderPreset::Fast,
        Some("balanced") => EncoderPreset::Balanced,
        None | Some("quality") => EncoderPreset::Quality,
        Some(other) => return Err(anyhow!("Unsupported --preset '{}'", other)),
    };
    let capture_method = match find_arg(args, "--capture").as_deref().unwrap_or("auto") {
        "wgc" => CaptureMethod::Wgc,
        "dxgi" => CaptureMethod::DxgiDesktopDuplication,
        _ => CaptureMethod::Auto,
    };
    let hide_border = match find_arg(args, "--border").as_deref() {
        Some("on") | Some("true") => false,
        _ => true,
    };
    let audio_enabled = match find_arg(args, "--audio").as_deref() {
        Some("off") | Some("false") => false,
        _ => true,
    };
    let mic_dsp_enabled = matches!(
        find_arg(args, "--mic-dsp").as_deref(),
        Some("on") | Some("true")
    );

    let monitors = enumerate_monitors()?;
    let vbounds = virtual_desktop_bounds(&monitors);

    let (spec, default_w, default_h) = match source_arg.as_str() {
        "desktop" => {
            let mon = if let Some(dev_name) = find_arg(args, "--monitor") {
                monitors
                    .iter()
                    .find(|m| m.device_name.eq_ignore_ascii_case(&dev_name))
                    .cloned()
                    .ok_or_else(|| anyhow!("Monitor '{}' not found", dev_name))?
            } else {
                monitors
                    .iter()
                    .find(|m| m.is_primary)
                    .or_else(|| monitors.first())
                    .cloned()
                    .ok_or_else(|| anyhow!("No monitors detected"))?
            };
            (
                CaptureSourceSpec::Monitor {
                    monitor: mon,
                    label: "Desktop".to_string(),
                },
                1920u32,
                1080u32,
            )
        }
        "all-monitors" => {
            let w = (vbounds.width().max(2) as u32) & !1;
            let h = (vbounds.height().max(2) as u32) & !1;
            (
                CaptureSourceSpec::AllMonitors {
                    monitors,
                    label: "AllMonitors".to_string(),
                },
                w,
                h,
            )
        }
        "window" => {
            let needle = find_arg(args, "--window")
                .ok_or_else(|| anyhow!("--window <title-substring> is required for --source window"))?;
            let win = find_window_by_title_substring(&needle)?
                .ok_or_else(|| anyhow!("No visible window matching '{}'", needle))?;
            let (include_overlays, strategy) =
                match find_arg(args, "--overlays").as_deref().unwrap_or("exclude") {
                    "exclude" => (false, OverlayIncludeStrategy::Auto),
                    "secondary" => (true, OverlayIncludeStrategy::SecondaryWindowsOnly),
                    "cropped" => (true, OverlayIncludeStrategy::CroppedMonitorFallback),
                    "auto" => (true, OverlayIncludeStrategy::Auto),
                    other => return Err(anyhow!("Invalid --overlays value '{}'", other)),
                };
            (
                CaptureSourceSpec::Window {
                    hwnd_raw: win.hwnd_raw,
                    label: win.title.clone(),
                    include_overlays,
                    strategy,
                },
                1920u32,
                1080u32,
            )
        }
        other => return Err(anyhow!("Unsupported --source '{}'", other)),
    };

    let width: u32 = find_arg(args, "--width")
        .as_deref()
        .map(str::parse)
        .transpose()?
        .unwrap_or(default_w);
    let height: u32 = find_arg(args, "--height")
        .as_deref()
        .map(str::parse)
        .transpose()?
        .unwrap_or(default_h);

    let video_cfg = VideoQualityConfig {
        width,
        height,
        fps,
        codec,
        encoder_backend: EncoderBackend::Auto,
        rate_control,
        preset,
        capture_method,
        ..Default::default()
    };

    let resolved = video_cfg.effective_codec();
    if let Some(reason) = &resolved.override_reason {
        println!("[INFO] {}", reason);
    }

    let output_path = match find_arg(args, "--output") {
        Some(p) => PathBuf::from(p),
        None => default_recordings_dir().join(format_session_filename(spec.label(), None)),
    };

    println!(
        "Starting capture of '{}' -> {} ({}x{} @ {} FPS, {}, {:?}, {:?})",
        spec.label(),
        output_path.display(),
        video_cfg.width,
        video_cfg.height,
        video_cfg.fps,
        resolved.codec,
        video_cfg.rate_control,
        video_cfg.capture_method
    );

    let mut audio_cfg = AudioConfig::default();
    audio_cfg.enabled = audio_enabled;
    if mic_dsp_enabled {
        audio_cfg.mic_noise_gate_enabled = true;
        audio_cfg.mic_noise_gate_threshold_db = -50.0;
        audio_cfg.mic_noise_suppression_enabled = true;
    }

    let mut pipeline = CapturePipeline::start_with_audio(
        video_cfg,
        audio_cfg,
        &spec,
        Some(&output_path),
        hide_border,
        Duration::from_secs(3),
    )?;
    if let Some(diag) = pipeline.active_diagnostics() {
        println!("WGC Diagnostics: {:?}", diag);
    }
    let key_churn = args.iter().any(|a| a == "--key-churn");
    if key_churn {
        pipeline.set_keyboard_overlay_config(KeyboardOverlayConfig {
            burn_into_recording: true,
            disable_in_desktop_mode: false,
            ..Default::default()
        });
        std::thread::spawn(|| {
            for step in 0u64.. {
                let mask = step.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 45;
                set_synthetic_key_mask_for_test(mask);
                std::thread::sleep(Duration::from_millis(40));
            }
        });
    }
    pipeline.record_for(Duration::from_secs_f64(duration_secs))?;
    let summary = pipeline.finish()?;
    print_summary(&summary);
    Ok(())
}

fn cmd_verify_border(args: &[String]) -> Result<()> {
    ensure_winrt_initialized();
    let out_dir = PathBuf::from(
        find_arg(args, "--output-dir").unwrap_or_else(|| "test-output/border".to_string()),
    );
    std::fs::create_dir_all(&out_dir)?;

    let gpu = GpuContext::new()?;
    let test_win = TestWindowHandle::spawn_main(
        "Recorder Border Test Window",
        420,
        220,
        960,
        540,
        TestWindowPattern::Solid(Rgb { r: 25, g: 110, b: 220 }),
    )?;
    let hwnd = HWND(test_win.hwnd_raw() as *mut _);
    let bounds = get_window_extended_bounds(hwnd)?;
    let pad = 20i32;
    let cap_x = (bounds.left - pad).max(0);
    let cap_y = (bounds.top - pad).max(0);
    let cap_w = bounds.width() + pad * 2;
    let cap_h = bounds.height() + pad * 2;

    println!("=== BORDER VERIFICATION (UNPACKAGED DESKTOP .EXE) ===");
    println!(
        "Test window bounds: ({},{})..({},{}) [{}x{}]",
        bounds.left,
        bounds.top,
        bounds.right,
        bounds.bottom,
        bounds.width(),
        bounds.height()
    );

    let baseline_img = CapturedRegion::capture_screen_rect(cap_x, cap_y, cap_w, cap_h)?;
    let (base_y, base_tot) = baseline_img.count_yellow_border_pixels(pad as u32, 6);
    baseline_img.save_bmp(&out_dir.join("00_baseline_no_capture.bmp"))?;
    println!(
        "[Baseline (no WGC)]             yellow_border_px={}/{}",
        base_y, base_tot
    );

    {
        let sess_on = WgcCaptureSession::for_window(
            &gpu,
            hwnd,
            WgcCaptureOptions {
                capture_cursor: false,
                hide_capture_border: false,
                include_secondary_windows: false,
                ..Default::default()
            },
        )?;
        let start = std::time::Instant::now();
        while !sess_on.has_frame() && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(15));
        }
        std::thread::sleep(Duration::from_millis(350));
        let img = CapturedRegion::capture_screen_rect(cap_x, cap_y, cap_w, cap_h)?;
        let (y_on, tot_on) = img.count_yellow_border_pixels(pad as u32, 6);
        img.save_bmp(&out_dir.join("01_border_required_true.bmp"))?;
        let d = sess_on.diagnostics();
        println!(
            "[IsBorderRequired=true]         set_ok={} readback={:?} err={:?} frames={} yellow_border_px={}/{}",
            d.is_border_required_set_ok,
            d.is_border_required_readback,
            d.is_border_required_error,
            sess_on.frame_count(),
            y_on,
            tot_on
        );
    }

    std::thread::sleep(Duration::from_millis(250));

    {
        let sess_off = WgcCaptureSession::for_window(
            &gpu,
            hwnd,
            WgcCaptureOptions {
                capture_cursor: false,
                hide_capture_border: true,
                include_secondary_windows: false,
                ..Default::default()
            },
        )?;
        let start = std::time::Instant::now();
        while !sess_off.has_frame() && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(15));
        }
        std::thread::sleep(Duration::from_millis(350));
        let img = CapturedRegion::capture_screen_rect(cap_x, cap_y, cap_w, cap_h)?;
        let (y_off, tot_off) = img.count_yellow_border_pixels(pad as u32, 6);
        img.save_bmp(&out_dir.join("02_border_required_false.bmp"))?;
        let d = sess_off.diagnostics();
        println!(
            "[IsBorderRequired=false]        set_ok={} readback={:?} err={:?} frames={} yellow_border_px={}/{}",
            d.is_border_required_set_ok,
            d.is_border_required_readback,
            d.is_border_required_error,
            sess_off.frame_count(),
            y_off,
            tot_off
        );
    }

    println!("Saved border inspection BMPs to {}", out_dir.display());
    Ok(())
}

fn cmd_verify_overlays(args: &[String]) -> Result<()> {
    ensure_winrt_initialized();
    let out_dir = PathBuf::from(
        find_arg(args, "--output-dir").unwrap_or_else(|| "test-output/overlays".to_string()),
    );
    std::fs::create_dir_all(&out_dir)?;

    let base = TestWindowHandle::spawn_main_with_owned_popup(
        "Recorder Overlay Base Window",
        360,
        200,
        960,
        540,
        Rgb { r: 0, g: 210, b: 230 },
        87,
        140,
        280,
        240,
        Rgb { r: 255, g: 0, b: 255 },
    )?;
    let base_bounds = get_window_extended_bounds(HWND(base.hwnd_raw() as *mut _))?;

    let _unowned_overlay = TestWindowHandle::spawn_unowned_topmost_overlay(
        "Recorder Unowned Topmost Overlay",
        base_bounds.left + 560,
        base_bounds.top + 140,
        280,
        240,
        Rgb { r: 255, g: 220, b: 0 },
    )?;

    println!("=== OVERLAY INCLUDE / EXCLUDE VERIFICATION ===");
    println!(
        "Base window (CYAN 0,210,230): ({},{})..({},{})",
        base_bounds.left, base_bounds.top, base_bounds.right, base_bounds.bottom
    );
    println!("Overlay 1 (MAGENTA 255,0,255): owned popup tool window (left quadrant)");
    println!("Overlay 2 (YELLOW 255,220,0):  unowned topmost layered window (right quadrant)");

    let modes = [
        (
            "01_overlay_exclude.mkv",
            false,
            OverlayIncludeStrategy::Auto,
            "Exclude (window capture, IncludeSecondaryWindows=false)",
        ),
        (
            "02_overlay_secondary_windows.mkv",
            true,
            OverlayIncludeStrategy::SecondaryWindowsOnly,
            "Include via Win11 24H2 IncludeSecondaryWindows=true",
        ),
        (
            "03_overlay_cropped_monitor.mkv",
            true,
            OverlayIncludeStrategy::CroppedMonitorFallback,
            "Include via Cropped-Monitor Fallback",
        ),
    ];

    for (filename, include_overlays, strategy, desc) in modes {
        let out_path = out_dir.join(filename);
        let spec = CaptureSourceSpec::Window {
            hwnd_raw: base.hwnd_raw(),
            label: "OverlayTest".to_string(),
            include_overlays,
            strategy,
        };
        let video_cfg = VideoQualityConfig::default();
        let mut pipeline =
            CapturePipeline::start(video_cfg, &spec, &out_path, true, Duration::from_secs(3))?;
        let diag = pipeline.active_diagnostics();
        pipeline.record_for(Duration::from_secs(2))?;
        let summary = pipeline.finish()?;
        println!(
            "\n[{}] -> {}",
            desc,
            out_path.display()
        );
        if let Some(d) = diag {
            println!(
                "  WGC: include_secondary_windows(req={}, set_ok={}, readback={:?}, err={:?}), is_border_required(set_ok={}, readback={:?})",
                d.include_secondary_windows_requested,
                d.include_secondary_windows_set_ok,
                d.include_secondary_windows_readback,
                d.include_secondary_windows_error,
                d.is_border_required_set_ok,
                d.is_border_required_readback
            );
        }
        if let Some(seg) = summary.segments.first() {
            println!(
                "  Encoded: {} packets, {} bytes, starts_on_keyframe={}",
                seg.packets_written, seg.bytes_written, seg.first_packet_is_keyframe
            );
        }
    }

    Ok(())
}

fn cmd_verify_switch(args: &[String]) -> Result<()> {
    ensure_winrt_initialized();
    let out_dir = PathBuf::from(
        find_arg(args, "--output-dir").unwrap_or_else(|| "test-output/switch".to_string()),
    );
    let seg_secs: u64 = find_arg(args, "--segment-secs")
        .as_deref()
        .unwrap_or("4")
        .parse()?;
    std::fs::create_dir_all(&out_dir)?;

    let monitors = enumerate_monitors()?;
    let primary = monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first())
        .cloned()
        .ok_or_else(|| anyhow!("No monitor detected"))?;

    let anim_win = TestWindowHandle::spawn_main(
        "Recorder Animated Switch Window",
        400,
        140,
        1024,
        768,
        TestWindowPattern::AnimatedBar,
    )?;

    let desktop_spec = CaptureSourceSpec::Monitor {
        monitor: primary,
        label: "Desktop".to_string(),
    };
    let window_spec = CaptureSourceSpec::Window {
        hwnd_raw: anim_win.hwnd_raw(),
        label: "AnimatedTestWindow".to_string(),
        include_overlays: false,
        strategy: OverlayIncludeStrategy::Auto,
    };

    let seg1 = out_dir.join("switch_01_desktop.mkv");
    let seg2 = out_dir.join("switch_02_window.mkv");
    let seg3 = out_dir.join("switch_03_desktop.mkv");

    println!("=== SEAMLESS SOURCE SWITCH VERIFICATION ===");
    println!(
        "Segment duration: {} s each | Output: 1920x1080 @ 60 FPS H.264 CQP 23",
        seg_secs
    );

    let video_cfg = VideoQualityConfig::default();
    let mut pipeline = CapturePipeline::start(
        video_cfg,
        &desktop_spec,
        &seg1,
        true,
        Duration::from_secs(3),
    )?;
    pipeline.record_for(Duration::from_secs(seg_secs))?;

    let sw1 = pipeline.switch_source(&window_spec, &seg2, Duration::from_secs(3))?;
    println!(
        "Switch 1 (Desktop -> Window): wait_first_frame={:.2} ms | split_trigger_pts={} -> {:?}",
        sw1.wait_for_first_frame_ms, sw1.split_trigger_pts, sw1.new_file_path
    );
    pipeline.record_for(Duration::from_secs(seg_secs))?;

    let sw2 = pipeline.switch_source(&desktop_spec, &seg3, Duration::from_secs(3))?;
    println!(
        "Switch 2 (Window -> Desktop): wait_first_frame={:.2} ms | split_trigger_pts={} -> {:?}",
        sw2.wait_for_first_frame_ms, sw2.split_trigger_pts, sw2.new_file_path
    );
    pipeline.record_for(Duration::from_secs(seg_secs))?;

    let summary = pipeline.finish()?;
    print_summary(&summary);
    Ok(())
}

fn cmd_verify_all_monitors(args: &[String]) -> Result<()> {
    ensure_winrt_initialized();
    let out_dir = PathBuf::from(
        find_arg(args, "--output-dir").unwrap_or_else(|| "test-output/all-monitors".to_string()),
    );
    let dur_secs: u64 = find_arg(args, "--duration")
        .as_deref()
        .unwrap_or("3")
        .parse()?;
    std::fs::create_dir_all(&out_dir)?;

    let monitors = enumerate_monitors()?;
    let vbounds = virtual_desktop_bounds(&monitors);
    let width = (vbounds.width().max(2) as u32) & !1;
    let height = (vbounds.height().max(2) as u32) & !1;

    let video_cfg = VideoQualityConfig {
        width,
        height,
        fps: 60,
        codec: VideoCodec::H264,
        ..Default::default()
    };
    let resolved = video_cfg.effective_codec();
    println!("=== ALL-MONITORS (>4096 PX HEVC ENFORCEMENT) TEST ===");
    println!(
        "Virtual Desktop: {}x{} | Requested: {} | Effective: {} ({:?})",
        width, height, video_cfg.codec, resolved.codec, resolved.override_reason
    );

    let spec = CaptureSourceSpec::AllMonitors {
        monitors,
        label: "AllMonitors".to_string(),
    };
    let out_path = out_dir.join("all_monitors_hevc.mkv");
    let mut pipeline =
        CapturePipeline::start(video_cfg, &spec, &out_path, true, Duration::from_secs(3))?;
    pipeline.record_for(Duration::from_secs(dur_secs))?;
    let summary = pipeline.finish()?;
    print_summary(&summary);
    Ok(())
}

fn main() -> Result<()> {
    init_tracing();
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        print_usage();
        return Ok(());
    }
    let sub = args[1].as_str();
    let rest = &args[2..];

    match sub {
        "probe" => cmd_probe(),
        "list-monitors" => cmd_list_monitors(),
        "list-windows" => cmd_list_windows(),
        "list-audio" => cmd_list_audio(),
        "record" => cmd_record(rest),
        "verify-border" => cmd_verify_border(rest),
        "verify-overlays" => cmd_verify_overlays(rest),
        "verify-switch" => cmd_verify_switch(rest),
        "verify-all-monitors" => cmd_verify_all_monitors(rest),
        "verify-audio" => cmd_verify_audio(rest),
        "verify-auto" => cmd_verify_auto(rest),
        "verify-clips" => cmd_verify_clips(rest),
        "verify-export" => cmd_verify_export(rest),
        "verify-keyboard" => cmd_verify_keyboard(rest),
        "--help" | "-h" | "help" => {
            print_usage();
            Ok(())
        }
        other => Err(anyhow!("Unknown subcommand '{}'. Run with --help.", other)),
    }
}

fn cmd_list_audio() -> Result<()> {
    println!("=== MICROPHONE / CAPTURE DEVICES ===");
    for d in enumerate_capture_devices()? {
        println!(
            "  {} [default={}] id={}",
            d.name, d.is_default, d.id
        );
    }
    println!("\n=== RENDER / OUTPUT DEVICES ===");
    for d in enumerate_render_devices()? {
        println!(
            "  {} [default={}] id={}",
            d.name, d.is_default, d.id
        );
    }
    let active = active_audio_session_pids();
    let tree = snapshot_process_tree();
    let cfg = AudioConfig::default();
    let assign = classify_audio_pids(
        &active,
        &tree,
        None,
        &cfg.voice_app_executables,
        cfg.exclude_sonar_playback,
        std::process::id(),
    );
    println!("\n=== ACTIVE AUDIO SESSIONS ({}) ===", active.len());
    for pid in &active {
        let exe = tree
            .get(pid)
            .map(|n| n.exe_name_lower.as_str())
            .unwrap_or("<unknown>");
        println!("  pid={:<6} exe={}", pid, exe);
    }
    println!(
        "\nClassification: game={:?} voice={:?} desktop={:?}",
        assign.game_pid, assign.voice_pids, assign.desktop_pids
    );
    Ok(())
}

fn synth_sine_stereo(freq_hz: f32, amp: f32, num_frames: usize, phase_offset_frames: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity(num_frames * 2);
    for i in 0..num_frames {
        let t = (phase_offset_frames + i) as f32 / AUDIO_SAMPLE_RATE as f32;
        let v = (2.0 * std::f32::consts::PI * freq_hz * t).sin() * amp;
        out.push(v);
        out.push(v);
    }
    out
}

fn cmd_verify_audio(args: &[String]) -> Result<()> {
    ensure_winrt_initialized();
    let out_dir = PathBuf::from(
        find_arg(args, "--output-dir").unwrap_or_else(|| "test-output/audio".to_string()),
    );
    let dur_secs: u64 = find_arg(args, "--duration")
        .as_deref()
        .unwrap_or("4")
        .parse()?;
    std::fs::create_dir_all(&out_dir)?;

    let monitors = enumerate_monitors()?;
    let primary = monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first())
        .cloned()
        .ok_or_else(|| anyhow!("No monitor detected"))?;

    let desktop_spec = CaptureSourceSpec::Monitor {
        monitor: primary,
        label: "Desktop".to_string(),
    };
    let out_path = out_dir.join("verify_5track_audio.mkv");

    let mut det_audio_cfg = AudioConfig::default();
    det_audio_cfg.enabled = true;
    det_audio_cfg.record_mic = false;
    det_audio_cfg.record_game = false;
    det_audio_cfg.record_voice = false;
    det_audio_cfg.record_desktop = false;

    println!("=== PHASE 2 MULTI-TRACK AUDIO VERIFICATION ===");
    println!("Pass 1: Deterministic 5-track separation, silence-gap fill, and QPC sync -> {}", out_path.display());

    let mut pipeline = CapturePipeline::start_with_audio(
        VideoQualityConfig::default(),
        det_audio_cfg,
        &desktop_spec,
        Some(&out_path),
        true,
        Duration::from_secs(3),
    )?;

    let total_samples = (dur_secs as usize) * (AUDIO_SAMPLE_RATE as usize);
    let mic_buf = pipeline.audio_test_track_buffer(AudioTrackId::Mic).unwrap();
    let game_buf = pipeline.audio_test_track_buffer(AudioTrackId::Game).unwrap();
    let voice_buf = pipeline.audio_test_track_buffer(AudioTrackId::Voice).unwrap();
    let desk_buf = pipeline.audio_test_track_buffer(AudioTrackId::Desktop).unwrap();

    mic_buf.push_at_exact_sample(0, &synth_sine_stereo(330.0, 0.25, total_samples, 0));
    let sr = AUDIO_SAMPLE_RATE as usize;
    game_buf.push_at_exact_sample(0, &synth_sine_stereo(523.0, 0.25, sr, 0));
    if total_samples > 2 * sr {
        game_buf.push_at_exact_sample(
            (2 * sr) as i64,
            &synth_sine_stereo(523.0, 0.25, total_samples - 2 * sr, 2 * sr),
        );
    }
    voice_buf.push_at_exact_sample(0, &synth_sine_stereo(784.0, 0.25, total_samples, 0));
    desk_buf.push_at_exact_sample(0, &synth_sine_stereo(1046.0, 0.25, total_samples, 0));

    pipeline.record_for(Duration::from_secs(dur_secs))?;
    let summary = pipeline.finish()?;
    print_summary(&summary);

    let live_seg1 = out_dir.join("live_wasapi_01_desktop.mkv");
    let live_seg2 = out_dir.join("live_wasapi_02_window.mkv");
    let anim_win = TestWindowHandle::spawn_main(
        "Recorder Audio Live Switch Window",
        400,
        140,
        960,
        540,
        TestWindowPattern::AnimatedBar,
    )?;
    let window_spec = CaptureSourceSpec::Window {
        hwnd_raw: anim_win.hwnd_raw(),
        label: "LiveAudioWindow".to_string(),
        include_overlays: false,
        strategy: OverlayIncludeStrategy::Auto,
    };

    println!("\nPass 2: Live WASAPI 5-track Mic + Process Loopback + mid-recording MKV split");
    let live_audio_cfg = AudioConfig::default();
    let mut live_pipe = CapturePipeline::start_with_audio(
        VideoQualityConfig::default(),
        live_audio_cfg,
        &desktop_spec,
        Some(&live_seg1),
        true,
        Duration::from_secs(3),
    )?;
    live_pipe.record_for(Duration::from_secs(2))?;
    let sw = live_pipe.switch_source(&window_spec, &live_seg2, Duration::from_secs(3))?;
    println!(
        "Live audio switch wait={:.2} ms split_pts={}",
        sw.wait_for_first_frame_ms, sw.split_trigger_pts
    );
    live_pipe.record_for(Duration::from_secs(2))?;
    let live_summary = live_pipe.finish()?;
    print_summary(&live_summary);
    Ok(())
}

fn cmd_verify_auto(args: &[String]) -> Result<()> {
    use recorder_engine::{AutoRecorder, GameMatcher, RecorderDb};

    ensure_winrt_initialized();
    let out_dir = PathBuf::from(
        find_arg(args, "--output-dir").unwrap_or_else(|| "test-output/auto".to_string()),
    );
    let _ = std::fs::remove_dir_all(&out_dir);
    std::fs::create_dir_all(&out_dir)?;

    let mut cfg = RecorderConfig::default();
    cfg.recording.desktop_fallback_enabled = true;
    cfg.storage.output_dir = Some(out_dir.clone());
    cfg.detection
        .always_record
        .push("Recorder Simulated Game Window".to_string());

    let matcher = GameMatcher::new(cfg.detection.clone());
    println!("=== PHASE 3 AUTOMATIC RECORDING & PLAYTIME VERIFICATION ===");
    println!(
        "Discovered Steam common dirs: {:?}",
        matcher.libraries().steam_common_dirs
    );
    println!("Discovered Riot dirs:         {:?}", matcher.libraries().riot_dirs);
    println!(
        "Discovered Epic manifests:    {}",
        matcher.libraries().epic_manifests.len()
    );

    let db_path = out_dir.join("verify_auto.db");
    let db = RecorderDb::open(&db_path)?;
    let mut auto = AutoRecorder::new(cfg, db);

    let t0 = std::time::Instant::now();
    while t0.elapsed() < Duration::from_secs(2) {
        auto.tick(None)?;
    }
    let st_desk = auto.status_snapshot(0.0, 0.0);
    println!(
        "After Desktop phase: state={} source={:?}",
        st_desk.state, st_desk.active_source_label
    );

    {
        let _game_win = TestWindowHandle::spawn_main(
            "Recorder Simulated Game Window",
            380,
            160,
            1024,
            768,
            TestWindowPattern::AnimatedBar,
        )?;
        let t1 = std::time::Instant::now();
        while t1.elapsed() < Duration::from_secs(3) {
            auto.tick(None)?;
        }
        let st_game = auto.status_snapshot(0.0, 0.0);
        println!(
            "During Game phase:   state={} game={:?} source={:?}",
            st_game.state, st_game.active_game_name, st_game.active_source_label
        );
    }

    let t2 = std::time::Instant::now();
    while t2.elapsed() < Duration::from_secs(2) {
        auto.tick(None)?;
    }
    let st_back = auto.status_snapshot(0.0, 0.0);
    println!(
        "After Game closed:   state={} source={:?}",
        st_back.state, st_back.active_source_label
    );

    auto.stop_all_recording()?;

    let recs = auto.db().list_recordings(None)?;
    let stats = auto.db().list_game_playtime()?;
    println!("\nRecorded Sessions in SQLite ({}):", recs.len());
    for r in &recs {
        println!(
            "  id={} kind={:?} game='{}' dur={:.2}s tracks={} size={} path={}",
            r.id, r.kind, r.game_name, r.duration_secs, r.audio_tracks, r.file_size_bytes, r.file_path
        );
    }
    println!("\nPlaytime Stats in SQLite ({}):", stats.len());
    for s in &stats {
        println!(
            "  game='{}' total={}s focused={}s sessions={}",
            s.name, s.total_seconds, s.focused_seconds, s.session_count
        );
    }

    anyhow::ensure!(
        recs.len() >= 3,
        "Expected >= 3 split MKV segments (Desktop -> Game -> Desktop), got {}",
        recs.len()
    );
    anyhow::ensure!(
        !stats.is_empty() && stats[0].total_seconds >= 2,
        "Expected playtime >= 2s tracked in SQLite, got {:?}",
        stats
    );
    println!("PHASE 3 LIVE AUTO-RECORDING + PLAYTIME VERIFICATION PASSED!");
    Ok(())
}

fn cmd_verify_clips(args: &[String]) -> Result<()> {
    use recorder_engine::{
        prepare_clip_write, write_clip_snapshot, GlobalHotkeyManager, SharedReplayBuffer,
    };

    ensure_winrt_initialized();
    let out_dir = PathBuf::from(
        find_arg(args, "--output-dir").unwrap_or_else(|| "test-output/clips".to_string()),
    );
    let _ = std::fs::remove_dir_all(&out_dir);
    std::fs::create_dir_all(&out_dir)?;

    println!("=== PHASE 4 REPLAY BUFFER & HOTKEY CLIPS VERIFICATION ===");

    let cfg = RecorderConfig::default();
    let hk_mgr = GlobalHotkeyManager::start(cfg.hotkeys.bindings.clone());
    std::thread::sleep(Duration::from_millis(120));
    let hk_statuses = hk_mgr.registration_statuses();
    println!("Global Hotkey Presets ({}):", hk_statuses.len());
    for s in &hk_statuses {
        println!(
            "  {:>3}s | {:<10} | registered={}",
            s.duration_secs, s.display, s.registered
        );
    }

    let monitors = enumerate_monitors()?;
    let primary = monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first())
        .cloned()
        .ok_or_else(|| anyhow!("No monitor detected"))?;

    let anim_win = TestWindowHandle::spawn_main(
        "Recorder Replay Buffer Test Game",
        400,
        140,
        960,
        540,
        TestWindowPattern::AnimatedBar,
    )?;

    let desktop_spec = CaptureSourceSpec::Monitor {
        monitor: primary,
        label: "Desktop".to_string(),
    };
    let window_spec = CaptureSourceSpec::Window {
        hwnd_raw: anim_win.hwnd_raw(),
        label: "TestGame".to_string(),
        include_overlays: false,
        strategy: OverlayIncludeStrategy::Auto,
    };

    let seg1 = out_dir.join("session_01_desktop.mkv");
    let seg2 = out_dir.join("session_02_game.mkv");
    let clip_path = out_dir.join("TestGame_clip_5s.mp4");

    let replay = SharedReplayBuffer::new(60, 300, 768 * 1024 * 1024);
    let mut pipeline = CapturePipeline::start_with_audio(
        VideoQualityConfig::default(),
        AudioConfig::default(),
        &desktop_spec,
        Some(&seg1),
        true,
        Duration::from_secs(3),
    )?;
    pipeline.set_packet_observer(Some(replay.make_observer()));

    pipeline.record_for(Duration::from_secs(3))?;
    let sw = pipeline.switch_source(&window_spec, &seg2, Duration::from_secs(3))?;
    println!(
        "Switched Desktop -> Game inside replay buffer: wait={:.2} ms split_pts={}",
        sw.wait_for_first_frame_ms, sw.split_trigger_pts
    );
    pipeline.record_for(Duration::from_secs(3))?;

    let rb_stats = replay.stats();
    println!(
        "Replay Buffer before clip save: {:.2}s buffered | {:.2} MB / {:.0} MB cap | v_pkts={} | a_pkts={} | keyframes={}",
        rb_stats.buffered_secs,
        rb_stats.used_bytes as f64 / (1024.0 * 1024.0),
        rb_stats.max_bytes as f64 / (1024.0 * 1024.0),
        rb_stats.video_packets,
        rb_stats.audio_packets,
        rb_stats.keyframe_count
    );

    let (muxer, snap, snap_ms) = prepare_clip_write(&pipeline, &replay, 5, &clip_path)?;
    let bg_writer = std::thread::spawn(move || write_clip_snapshot(muxer, snap, snap_ms));

    pipeline.record_for(Duration::from_secs(1))?;
    let clip_info = bg_writer
        .join()
        .map_err(|_| anyhow!("Clip writer thread panicked"))??;

    let summary = pipeline.finish()?;
    println!("\nSaved Clip MP4:");
    println!(
        "  path={} | source='{}' | dur={:.2}s | v_pkts={} | a_pkts={} ({} tracks) | size={} B | snapshot={:.2} ms | bg_write={:.2} ms",
        clip_info.path.display(),
        clip_info.source_label,
        clip_info.duration_secs,
        clip_info.video_packets,
        clip_info.audio_packets,
        clip_info.audio_tracks,
        clip_info.file_size_bytes,
        clip_info.snapshot_ms,
        clip_info.write_ms
    );
    print_summary(&summary);

    anyhow::ensure!(clip_info.audio_tracks >= 3, "Clip must have multi-track audio");
    anyhow::ensure!(
        clip_info.duration_secs >= 4.5,
        "Clip duration too short: {:.2}s",
        clip_info.duration_secs
    );
    anyhow::ensure!(
        clip_info.snapshot_ms < 25.0,
        "Clip snapshot took too long on capture thread: {:.2} ms",
        clip_info.snapshot_ms
    );
    println!("PHASE 4 REPLAY BUFFER & CLIP VERIFICATION PASSED!");
    Ok(())
}

fn cmd_verify_export(args: &[String]) -> Result<()> {
    let input = PathBuf::from(
        find_arg(args, "--input")
            .unwrap_or_else(|| "test-output/audio/verify_5track_audio.mkv".to_string()),
    );
    let output = PathBuf::from(
        find_arg(args, "--output")
            .unwrap_or_else(|| "test-output/export/trimmed_mix.mp4".to_string()),
    );
    let start: f64 = find_arg(args, "--start")
        .as_deref()
        .unwrap_or("0.50")
        .parse()?;
    let end: f64 = find_arg(args, "--end")
        .as_deref()
        .unwrap_or("2.75")
        .parse()?;

    let gains = [0.0f32, 0.0, 1.0, 0.5, 0.0];
    let t0 = std::time::Instant::now();
    let mut last_pct = -1i32;
    recorder_ffmpeg::export_trimmed_mp4(&input, &output, start, end, &gains, |pct| {
        let p = pct as i32;
        if p >= last_pct + 25 || p == 100 {
            last_pct = p;
            println!("  Export progress: {}%", p);
        }
    })?;
    let elapsed = t0.elapsed().as_secs_f64();
    let info = recorder_ffmpeg::probe_media_file(&output)?;
    println!(
        "Exported {} in {:.2}s | {}x{} @ {:.1}fps {} | dur={:.3}s | audio_tracks={}",
        output.display(),
        elapsed,
        info.width,
        info.height,
        info.fps,
        info.video_codec,
        info.duration_secs,
        info.audio_tracks
    );
    Ok(())
}

fn write_overlay_stills(out_dir: &Path) -> Result<()> {
    use recorder_capture::{
        OverlayFrameKey, OverlayRenderer, KEY_BIT_LMB, KEY_BIT_M4, KEY_BIT_M5, KEY_BIT_MMB,
        KEY_BIT_RMB, KEY_BIT_SCROLL_DOWN, KEY_BIT_SCROLL_UP, KEY_BIT_SHIFT, KEY_BIT_SPACE,
        KEY_BIT_W,
    };
    use recorder_core::KeyboardOverlayStyle;

    let mut renderer = OverlayRenderer::new()?;
    for (style, style_name) in [
        (KeyboardOverlayStyle::ObsidianCrimson, "obsidian"),
        (KeyboardOverlayStyle::MinimalGlass, "glass"),
        (KeyboardOverlayStyle::CompactKeys, "compact"),
    ] {
        for (state, mask) in [
            ("idle", 0),
            (
                "attack",
                KEY_BIT_W | KEY_BIT_SHIFT | KEY_BIT_LMB | KEY_BIT_M4 | KEY_BIT_SCROLL_UP,
            ),
            (
                "aim",
                KEY_BIT_SPACE | KEY_BIT_RMB | KEY_BIT_M5 | KEY_BIT_MMB | KEY_BIT_SCROLL_DOWN,
            ),
        ] {
            let cfg = KeyboardOverlayConfig {
                style,
                ..Default::default()
            };
            let t0 = std::time::Instant::now();
            renderer.render(OverlayFrameKey::new(&cfg, mask))?;
            println!(
                "  {}_{}: redraw {:.2} ms",
                style_name,
                state,
                t0.elapsed().as_secs_f64() * 1000.0
            );
            let (w, h, px) = renderer.image().ok_or_else(|| anyhow!("No overlay image"))?;

            // Dark-to-bright backdrop shows legibility over any scene.
            let mut bmp = Vec::with_capacity(54 + px.len());
            bmp.extend_from_slice(b"BM");
            bmp.extend_from_slice(&(54 + px.len() as u32).to_le_bytes());
            bmp.extend_from_slice(&[0; 4]);
            bmp.extend_from_slice(&54u32.to_le_bytes());
            bmp.extend_from_slice(&40u32.to_le_bytes());
            bmp.extend_from_slice(&(w as i32).to_le_bytes());
            bmp.extend_from_slice(&(-(h as i32)).to_le_bytes());
            bmp.extend_from_slice(&1u16.to_le_bytes());
            bmp.extend_from_slice(&32u16.to_le_bytes());
            bmp.extend_from_slice(&[0; 24]);
            for (i, p) in px.chunks_exact(4).enumerate() {
                let t = (i as u32 % w) as f32 / w as f32;
                let keep = 1.0 - p[3] as f32 / 255.0;
                for (c, base) in [60.0f32, 48.0, 36.0].into_iter().enumerate() {
                    let back = base + t * 150.0;
                    bmp.push((p[c] as f32 + back * keep).round().min(255.0) as u8);
                }
                bmp.push(255);
            }
            std::fs::write(out_dir.join(format!("{}_{}.bmp", style_name, state)), bmp)?;
        }
    }
    println!("Saved overlay stills to {}", out_dir.display());
    Ok(())
}

fn cmd_verify_keyboard(args: &[String]) -> Result<()> {
    use recorder_capture::{
        OnScreenKeyboardWindow, KEY_BIT_D, KEY_BIT_LMB, KEY_BIT_W,
    };
    use recorder_core::KeyboardOverlayStyle;

    ensure_winrt_initialized();
    let out_dir = PathBuf::from(
        find_arg(args, "--output-dir").unwrap_or_else(|| "test-output/keyboard".to_string()),
    );
    std::fs::create_dir_all(&out_dir)?;
    write_overlay_stills(&out_dir)?;
    if args.iter().any(|a| a == "--stills-only") {
        return Ok(());
    }

    println!("=== KEYBOARD OVERLAY VERIFICATION ===");

    let mut kb_cfg = KeyboardOverlayConfig {
        show_on_screen: true,
        burn_into_recording: true,
        disable_in_desktop_mode: true,
        style: KeyboardOverlayStyle::ObsidianCrimson,
        position_x_pct: 0.03,
        position_y_pct: 0.78,
        scale: 1.0,
        opacity: 0.95,
    };
    let hud = OnScreenKeyboardWindow::start(kb_cfg.clone());
    let aff = hud.display_affinity_readback();
    println!("OnScreenKeyboardWindow display affinity readback: 0x{:X} (expected 0x11 = WDA_EXCLUDEFROMCAPTURE)", aff);
    anyhow::ensure!(aff == 0x11, "Expected WDA_EXCLUDEFROMCAPTURE (0x11), got 0x{:X}", aff);

    let test_win = TestWindowHandle::spawn_main(
        "Recorder Keyboard Overlay Test Game",
        100,
        100,
        1280,
        720,
        TestWindowPattern::Solid(Rgb { r: 0, g: 190, b: 220 }),
    )?;
    let win_spec = CaptureSourceSpec::Window {
        hwnd_raw: test_win.hwnd_raw(),
        label: "KeyboardTestGame".to_string(),
        include_overlays: false,
        strategy: OverlayIncludeStrategy::Auto,
    };

    set_synthetic_key_mask_for_test(KEY_BIT_W | KEY_BIT_D | KEY_BIT_LMB);
    let monitors = enumerate_monitors()?;
    let primary = monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first())
        .cloned()
        .ok_or_else(|| anyhow!("No monitor detected"))?;
    hud.update(&kb_cfg, true, primary.bounds);

    let out_burn = out_dir.join("01_game_burnin_obsidian.mkv");
    let mut pipe = CapturePipeline::start(
        VideoQualityConfig::default(),
        &win_spec,
        &out_burn,
        true,
        Duration::from_secs(3),
    )?;
    pipe.set_keyboard_overlay_config(kb_cfg.clone());
    pipe.set_active_source_is_game(true);
    pipe.record_for(Duration::from_secs(1))?;
    let _ = pipe.finish()?;

    let desk_spec = CaptureSourceSpec::Monitor {
        monitor: primary.clone(),
        label: "Desktop".to_string(),
    };
    let out_desk = out_dir.join("02_desktop_privacy_suppressed.mkv");
    hud.update(&kb_cfg, false, primary.bounds);
    let mut pipe2 = CapturePipeline::start(
        VideoQualityConfig::default(),
        &desk_spec,
        &out_desk,
        true,
        Duration::from_secs(3),
    )?;
    pipe2.set_keyboard_overlay_config(kb_cfg.clone());
    pipe2.set_active_source_is_game(false);
    pipe2.record_for(Duration::from_secs(1))?;
    let _ = pipe2.finish()?;

    for (style, name) in [
        (KeyboardOverlayStyle::MinimalGlass, "03_minimal_glass.mkv"),
        (KeyboardOverlayStyle::CompactKeys, "04_compact_keys.mkv"),
    ] {
        kb_cfg.style = style;
        let out_p = out_dir.join(name);
        let mut p = CapturePipeline::start(
            VideoQualityConfig::default(),
            &win_spec,
            &out_p,
            true,
            Duration::from_secs(3),
        )?;
        p.set_keyboard_overlay_config(kb_cfg.clone());
        p.set_active_source_is_game(true);
        p.record_for(Duration::from_secs(1))?;
        let _ = p.finish()?;
    }

    set_synthetic_key_mask_for_test(0);
    println!("Saved keyboard overlay verification MKVs to {}", out_dir.display());
    Ok(())
}
