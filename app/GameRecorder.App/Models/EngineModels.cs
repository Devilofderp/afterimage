using System.ComponentModel;
using System.IO;
using System.Text.Json.Serialization;

namespace GameRecorder.App.Models;

public sealed class AudioTrackLevelsDto
{
    [JsonPropertyName("peak")]
    public float[] Peak { get; set; } = new float[5];

    [JsonPropertyName("rms")]
    public float[] Rms { get; set; } = new float[5];
}

public sealed class StorageStatusDto
{
    [JsonPropertyName("output_dir")]
    public string OutputDir { get; set; } = "";

    [JsonPropertyName("drive_available")]
    public bool DriveAvailable { get; set; }

    [JsonPropertyName("drive_free_bytes")]
    public ulong DriveFreeBytes { get; set; }

    [JsonPropertyName("drive_total_bytes")]
    public ulong DriveTotalBytes { get; set; }

    [JsonPropertyName("sessions_bytes")]
    public ulong SessionsBytes { get; set; }

    [JsonPropertyName("clips_bytes")]
    public ulong ClipsBytes { get; set; }

    [JsonPropertyName("total_used_bytes")]
    public ulong TotalUsedBytes { get; set; }

    [JsonPropertyName("cap_counted_bytes")]
    public ulong CapCountedBytes { get; set; }

    [JsonPropertyName("include_clips_in_storage_limit")]
    public bool IncludeClipsInStorageLimit { get; set; }

    [JsonPropertyName("cap_bytes")]
    public ulong CapBytes { get; set; }

    [JsonPropertyName("session_count")]
    public int SessionCount { get; set; }

    [JsonPropertyName("clip_count")]
    public int ClipCount { get; set; }

    [JsonPropertyName("warning")]
    public string? Warning { get; set; }

    public ulong EffectiveCountedBytes => CapCountedBytes > 0 || !IncludeClipsInStorageLimit ? CapCountedBytes : TotalUsedBytes;
    public double UsedRatio => CapBytes > 0 ? Math.Clamp((double)EffectiveCountedBytes / CapBytes, 0.0, 1.0) : 0.0;
    public string UsedSummary => $"{FormatBytes(EffectiveCountedBytes)} / {FormatBytes(CapBytes)}";
    public string DriveFreeSummary => DriveAvailable ? $"{FormatBytes(DriveFreeBytes)} free" : "Drive offline";

    public static string FormatBytes(ulong bytes)
    {
        double gb = bytes / (1024.0 * 1024.0 * 1024.0);
        if (gb >= 1.0) return $"{gb:F1} GB";
        double mb = bytes / (1024.0 * 1024.0);
        if (mb >= 1.0) return $"{mb:F1} MB";
        return $"{bytes / 1024.0:F0} KB";
    }
}

public sealed class EngineStatusDto
{
    [JsonPropertyName("state")]
    public string State { get; set; } = "idle";

    [JsonPropertyName("is_recording")]
    public bool IsRecording { get; set; }

    [JsonPropertyName("active_source_label")]
    public string? ActiveSourceLabel { get; set; }

    [JsonPropertyName("active_game_name")]
    public string? ActiveGameName { get; set; }

    [JsonPropertyName("active_file_path")]
    public string? ActiveFilePath { get; set; }

    [JsonPropertyName("elapsed_secs")]
    public double ElapsedSecs { get; set; }

    [JsonPropertyName("encoder_name")]
    public string? EncoderName { get; set; }

    [JsonPropertyName("width")]
    public uint Width { get; set; } = 1920;

    [JsonPropertyName("height")]
    public uint Height { get; set; } = 1080;

    [JsonPropertyName("fps")]
    public uint Fps { get; set; } = 60;

    [JsonPropertyName("audio_tracks")]
    public uint AudioTracks { get; set; }

    [JsonPropertyName("audio_levels")]
    public AudioTrackLevelsDto AudioLevels { get; set; } = new();

    [JsonPropertyName("replay_buffer_secs")]
    public double ReplayBufferSecs { get; set; }

    [JsonPropertyName("replay_buffer_mb")]
    public double ReplayBufferMb { get; set; }

    [JsonPropertyName("replay_buffer_cap_mb")]
    public uint ReplayBufferCapMb { get; set; } = 768;

    [JsonPropertyName("desktop_fallback_enabled")]
    public bool DesktopFallbackEnabled { get; set; }

    [JsonPropertyName("include_third_party_overlays")]
    public bool IncludeThirdPartyOverlays { get; set; }

    [JsonPropertyName("keyboard_on_screen")]
    public bool KeyboardOnScreen { get; set; }

    [JsonPropertyName("keyboard_burn_in")]
    public bool KeyboardBurnIn { get; set; }

    [JsonPropertyName("keyboard_style")]
    public string KeyboardStyle { get; set; } = "obsidian_crimson";

    [JsonPropertyName("storage")]
    public StorageStatusDto Storage { get; set; } = new();

    [JsonPropertyName("last_warning")]
    public string? LastWarning { get; set; }

    [JsonPropertyName("last_notification")]
    public string? LastNotification { get; set; }
}

public sealed class RecordingEntryDto
{
    [JsonPropertyName("id")]
    public long Id { get; set; }

    [JsonPropertyName("file_path")]
    public string FilePath { get; set; } = "";

    [JsonPropertyName("kind")]
    public string Kind { get; set; } = "session";

    [JsonPropertyName("game_name")]
    public string GameName { get; set; } = "Desktop";

    [JsonPropertyName("started_at")]
    public string StartedAt { get; set; } = "";

    [JsonPropertyName("ended_at")]
    public string? EndedAt { get; set; }

    [JsonPropertyName("duration_secs")]
    public double DurationSecs { get; set; }

    [JsonPropertyName("file_size_bytes")]
    public long FileSizeBytes { get; set; }

    [JsonPropertyName("width")]
    public uint Width { get; set; }

    [JsonPropertyName("height")]
    public uint Height { get; set; }

    [JsonPropertyName("fps")]
    public uint Fps { get; set; }

    [JsonPropertyName("codec")]
    public string Codec { get; set; } = "";

    [JsonPropertyName("audio_tracks")]
    public uint AudioTracks { get; set; }

    [JsonPropertyName("thumbnail_path")]
    public string? ThumbnailPath { get; set; }

    [JsonPropertyName("pinned")]
    public bool Pinned { get; set; }

    public bool IsClip => string.Equals(Kind, "clip", StringComparison.OrdinalIgnoreCase);
    public string FileName => Path.GetFileName(FilePath);
    public string KindLabel => IsClip ? "CLIP" : "SESSION";
    public string FormattedDuration
    {
        get
        {
            var ts = TimeSpan.FromSeconds(Math.Max(0, DurationSecs));
            return ts.TotalHours >= 1 ? ts.ToString(@"hh\:mm\:ss") : ts.ToString(@"mm\:ss");
        }
    }
    public string FormattedSize => StorageStatusDto.FormatBytes((ulong)Math.Max(0, FileSizeBytes));
    public string ResolutionBadge => $"{Width}x{Height} {Fps}fps";
    public string TracksBadge => AudioTracks > 0 ? $"{AudioTracks} Tracks" : "Video Only";
    public string FormattedDate =>
        DateTimeOffset.TryParse(StartedAt, out var dt) ? dt.LocalDateTime.ToString("MMM dd, HH:mm") : StartedAt;
    public string? ValidThumbnailPath =>
        !string.IsNullOrWhiteSpace(ThumbnailPath) && File.Exists(ThumbnailPath) ? ThumbnailPath : null;
}

public sealed class GamePlaytimeStatDto
{
    [JsonPropertyName("id")]
    public long Id { get; set; }

    [JsonPropertyName("name")]
    public string Name { get; set; } = "";

    [JsonPropertyName("exe_name")]
    public string ExeName { get; set; } = "";

    [JsonPropertyName("exe_path")]
    public string ExePath { get; set; } = "";

    [JsonPropertyName("folder_path")]
    public string FolderPath { get; set; } = "";

    [JsonPropertyName("first_seen_at")]
    public string FirstSeenAt { get; set; } = "";

    [JsonPropertyName("last_played_at")]
    public string LastPlayedAt { get; set; } = "";

    [JsonPropertyName("total_seconds")]
    public long TotalSeconds { get; set; }

    [JsonPropertyName("focused_seconds")]
    public long FocusedSeconds { get; set; }

    [JsonPropertyName("session_count")]
    public long SessionCount { get; set; }

    public string FormattedTotal => FormatSeconds(TotalSeconds);
    public string FormattedFocused => FormatSeconds(FocusedSeconds);
    public double FocusedFraction => TotalSeconds > 0 ? Math.Clamp((double)FocusedSeconds / TotalSeconds, 0, 1) : 0;
    public string FocusedPercentText => $"{FocusedFraction * 100:F0}% focused";
    public string FormattedLastPlayed =>
        DateTimeOffset.TryParse(LastPlayedAt, out var dt) ? dt.LocalDateTime.ToString("MMM dd, yyyy HH:mm") : LastPlayedAt;

    public static string FormatSeconds(long secs)
    {
        var ts = TimeSpan.FromSeconds(Math.Max(0, secs));
        if (ts.TotalHours >= 1) return $"{(int)ts.TotalHours}h {ts.Minutes}m";
        if (ts.TotalMinutes >= 1) return $"{ts.Minutes}m {ts.Seconds}s";
        return $"{ts.Seconds}s";
    }
}

public sealed class PlaySessionRecordDto
{
    [JsonPropertyName("id")]
    public long Id { get; set; }

    [JsonPropertyName("game_id")]
    public long GameId { get; set; }

    [JsonPropertyName("game_name")]
    public string GameName { get; set; } = "";

    [JsonPropertyName("started_at")]
    public string StartedAt { get; set; } = "";

    [JsonPropertyName("ended_at")]
    public string? EndedAt { get; set; }

    [JsonPropertyName("total_seconds")]
    public long TotalSeconds { get; set; }

    [JsonPropertyName("focused_seconds")]
    public long FocusedSeconds { get; set; }

    public string FormattedStart =>
        DateTimeOffset.TryParse(StartedAt, out var dt) ? dt.LocalDateTime.ToString("MMM dd, HH:mm") : StartedAt;
    public string FormattedTotal => GamePlaytimeStatDto.FormatSeconds(TotalSeconds);
    public string FormattedFocused => GamePlaytimeStatDto.FormatSeconds(FocusedSeconds);
}

public sealed class PlaytimeStatsResponseDto
{
    [JsonPropertyName("games")]
    public List<GamePlaytimeStatDto> Games { get; set; } = new();

    [JsonPropertyName("recent_sessions")]
    public List<PlaySessionRecordDto> RecentSessions { get; set; } = new();
}

public sealed class EncoderCapabilityDto
{
    [JsonPropertyName("backend")]
    public string Backend { get; set; } = "";

    [JsonPropertyName("codec")]
    public string Codec { get; set; } = "";

    [JsonPropertyName("ffmpeg_name")]
    public string FfmpegName { get; set; } = "";

    [JsonPropertyName("available")]
    public bool Available { get; set; }

    [JsonPropertyName("zero_copy_d3d11")]
    public bool ZeroCopyD3d11 { get; set; }

    [JsonPropertyName("detail")]
    public string Detail { get; set; } = "";
}

public sealed class MonitorDto
{
    [JsonPropertyName("device_name")]
    public string DeviceName { get; set; } = "";

    [JsonPropertyName("is_primary")]
    public bool IsPrimary { get; set; }

    [JsonPropertyName("width")]
    public uint Width { get; set; }

    [JsonPropertyName("height")]
    public uint Height { get; set; }

    [JsonPropertyName("refresh_hz")]
    public uint RefreshHz { get; set; } = 60;

    public string DisplayLabel =>
        $"{DeviceName} ({Width}x{Height} @ {RefreshHz}Hz{(IsPrimary ? " — Primary" : "")})";
}

public sealed class GpuAdapterDto
{
    [JsonPropertyName("name")]
    public string Name { get; set; } = "";

    [JsonPropertyName("vendor_id")]
    public uint VendorId { get; set; }

    [JsonPropertyName("device_id")]
    public uint DeviceId { get; set; }

    [JsonPropertyName("dedicated_vram_mb")]
    public ulong DedicatedVramMb { get; set; }

    public string DisplayLabel =>
        DedicatedVramMb > 0 ? $"{Name} ({DedicatedVramMb:N0} MiB VRAM)" : Name;
}

public sealed class HardwareProbeDto
{
    [JsonPropertyName("adapter_name")]
    public string AdapterName { get; set; } = "";

    [JsonPropertyName("dedicated_vram_mb")]
    public ulong DedicatedVramMb { get; set; }

    [JsonPropertyName("adapters")]
    public List<GpuAdapterDto> Adapters { get; set; } = new();

    [JsonPropertyName("encoders")]
    public List<EncoderCapabilityDto> Encoders { get; set; } = new();

    [JsonPropertyName("monitors")]
    public List<MonitorDto> Monitors { get; set; } = new();
}

public sealed class AudioDeviceDto
{
    [JsonPropertyName("id")]
    public string Id { get; set; } = "";

    [JsonPropertyName("name")]
    public string Name { get; set; } = "";

    [JsonPropertyName("is_default")]
    public bool IsDefault { get; set; }

    [JsonPropertyName("is_capture")]
    public bool IsCapture { get; set; }

    public string DisplayLabel => IsDefault ? $"{Name} (System Default)" : Name;
}

public sealed class AudioDevicesResponseDto
{
    [JsonPropertyName("capture")]
    public List<AudioDeviceDto> Capture { get; set; } = new();

    [JsonPropertyName("render")]
    public List<AudioDeviceDto> Render { get; set; } = new();
}

public sealed class WindowEntryDto
{
    [JsonPropertyName("hwnd")]
    public long Hwnd { get; set; }

    [JsonPropertyName("pid")]
    public uint Pid { get; set; }

    [JsonPropertyName("title")]
    public string Title { get; set; } = "";

    [JsonPropertyName("exe_name")]
    public string ExeName { get; set; } = "";

    public string DisplayLabel => string.IsNullOrWhiteSpace(ExeName) ? Title : $"{ExeName} — {Title}";
}

public sealed class MediaFileInfoDto
{
    [JsonPropertyName("duration_secs")]
    public double DurationSecs { get; set; }

    [JsonPropertyName("fps")]
    public double Fps { get; set; }

    [JsonPropertyName("width")]
    public uint Width { get; set; }

    [JsonPropertyName("height")]
    public uint Height { get; set; }

    [JsonPropertyName("audio_tracks")]
    public uint AudioTracks { get; set; }

    [JsonPropertyName("video_codec")]
    public string VideoCodec { get; set; } = "";

    [JsonPropertyName("audio_titles")]
    public List<string> AudioTitles { get; set; } = new();
}

public sealed class ExportJobStatusDto
{
    [JsonPropertyName("job_id")]
    public ulong JobId { get; set; }

    [JsonPropertyName("active")]
    public bool Active { get; set; }

    [JsonPropertyName("percent")]
    public float Percent { get; set; }

    [JsonPropertyName("output_path")]
    public string? OutputPath { get; set; }

    [JsonPropertyName("error")]
    public string? Error { get; set; }
}

// ==================== FULL CONFIG DTO ====================

public sealed class DesktopTargetDto
{
    [JsonPropertyName("mode")]
    public string Mode { get; set; } = "primary";

    [JsonPropertyName("device_name")]
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
    public string? DeviceName { get; set; }
}

public sealed class RateControlDto
{
    [JsonPropertyName("mode")]
    public string Mode { get; set; } = "cqp";

    [JsonPropertyName("qp")]
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
    public uint? Qp { get; set; }

    [JsonPropertyName("cq")]
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
    public uint? Cq { get; set; }

    [JsonPropertyName("max_bitrate_kbps")]
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
    public uint? MaxBitrateKbps { get; set; }

    [JsonPropertyName("target_kbps")]
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
    public uint? TargetKbps { get; set; }

    [JsonPropertyName("max_kbps")]
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
    public uint? MaxKbps { get; set; }

    [JsonPropertyName("bitrate_kbps")]
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
    public uint? BitrateKbps { get; set; }
}

public sealed class RecordingConfigDto
{
    [JsonPropertyName("save_full_sessions")]
    public bool SaveFullSessions { get; set; } = true;

    [JsonPropertyName("enable_hotkey_clips")]
    public bool EnableHotkeyClips { get; set; } = true;

    [JsonPropertyName("split_file_on_source_switch")]
    public bool SplitFileOnSourceSwitch { get; set; } = true;

    [JsonPropertyName("desktop_fallback_enabled")]
    public bool DesktopFallbackEnabled { get; set; }

    [JsonPropertyName("alt_tab_behavior")]
    public string AltTabBehavior { get; set; } = "stay_until_closed_or_minimized";

    [JsonPropertyName("desktop_target")]
    public DesktopTargetDto DesktopTarget { get; set; } = new();

    [JsonPropertyName("clip_lengths_seconds")]
    public List<uint> ClipLengthsSeconds { get; set; } = new() { 15, 30, 60, 120, 300 };
}

public sealed class OverlayCaptureConfigDto
{
    [JsonPropertyName("include_third_party_overlays")]
    public bool IncludeThirdPartyOverlays { get; set; }

    [JsonPropertyName("include_strategy")]
    public string IncludeStrategy { get; set; } = "auto";

    [JsonPropertyName("hide_capture_border")]
    public bool HideCaptureBorder { get; set; } = true;
}

public sealed class VideoQualityConfigDto
{
    [JsonPropertyName("quality_preset")]
    public string QualityPreset { get; set; } = "high";

    [JsonPropertyName("native_resolution")]
    public bool NativeResolution { get; set; }

    [JsonPropertyName("width")]
    public uint Width { get; set; } = 1920;

    [JsonPropertyName("height")]
    public uint Height { get; set; } = 1080;

    [JsonPropertyName("fps")]
    public uint Fps { get; set; } = 60;

    [JsonPropertyName("codec")]
    public string Codec { get; set; } = "hevc";

    [JsonPropertyName("encoder_backend")]
    public string EncoderBackend { get; set; } = "auto";

    [JsonPropertyName("rate_control")]
    public RateControlDto RateControl { get; set; } = new() { Mode = "vbr", TargetKbps = 15000, MaxKbps = 22500 };

    [JsonPropertyName("preset")]
    public string Preset { get; set; } = "balanced";

    [JsonPropertyName("capture_method")]
    public string CaptureMethod { get; set; } = "auto";

    [JsonPropertyName("gpu_adapter")]
    public string? GpuAdapter { get; set; }

    [JsonPropertyName("preferred_monitor")]
    public string? PreferredMonitor { get; set; }

    [JsonPropertyName("capture_cursor")]
    public bool CaptureCursor { get; set; } = true;

    [JsonPropertyName("keyframe_interval_secs")]
    public uint KeyframeIntervalSecs { get; set; } = 2;
}

public sealed class StorageConfigDto
{
    [JsonPropertyName("output_dir")]
    public string? OutputDir { get; set; }

    [JsonPropertyName("max_storage_gb")]
    public ulong MaxStorageGb { get; set; } = 300;

    [JsonPropertyName("auto_delete_oldest_sessions")]
    public bool AutoDeleteOldestSessions { get; set; } = true;

    [JsonPropertyName("retention_days")]
    public uint? RetentionDays { get; set; }

    [JsonPropertyName("include_clips_in_storage_limit")]
    public bool IncludeClipsInStorageLimit { get; set; }
}

public sealed class AudioAppSourceDto : INotifyPropertyChanged
{
    private string _executable = "";
    private bool _enabled = true;
    private float _volume = 1.0f;

    [JsonPropertyName("executable")]
    public string Executable
    {
        get => _executable;
        set
        {
            if (_executable != value)
            {
                _executable = value;
                PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(Executable)));
            }
        }
    }

    [JsonPropertyName("enabled")]
    public bool Enabled
    {
        get => _enabled;
        set
        {
            if (_enabled != value)
            {
                _enabled = value;
                PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(Enabled)));
            }
        }
    }

    [JsonPropertyName("volume")]
    public float Volume
    {
        get => _volume;
        set
        {
            if (Math.Abs(_volume - value) > 0.001f)
            {
                _volume = value;
                PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(Volume)));
                PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(nameof(VolumePercentText)));
            }
        }
    }

    [JsonIgnore]
    public string VolumePercentText => $"{Volume * 100f:F0}%";

    public event PropertyChangedEventHandler? PropertyChanged;
}

public sealed class AudioConfigDto
{
    [JsonPropertyName("enabled")]
    public bool Enabled { get; set; } = true;

    [JsonPropertyName("capture_mode")]
    public string CaptureMode { get; set; } = "split_by_process";

    [JsonPropertyName("multiple_audio_tracks")]
    public bool MultipleAudioTracks { get; set; } = true;

    [JsonPropertyName("output_device_id")]
    public string? OutputDeviceId { get; set; }

    [JsonPropertyName("output_gain")]
    public float OutputGain { get; set; } = 1.0f;

    [JsonPropertyName("mic_device_id")]
    public string? MicDeviceId { get; set; }

    [JsonPropertyName("app_sources")]
    public List<AudioAppSourceDto> AppSources { get; set; } = new()
    {
        new() { Executable = "Discord.exe", Enabled = true, Volume = 1.0f },
        new() { Executable = "Spotify.exe", Enabled = true, Volume = 1.0f },
    };

    [JsonPropertyName("voice_app_executables")]
    public List<string> VoiceAppExecutables { get; set; } = new() { "Discord.exe" };

    [JsonPropertyName("exclude_sonar_playback")]
    public bool ExcludeSonarPlayback { get; set; } = true;

    [JsonPropertyName("sample_rate")]
    public uint SampleRate { get; set; } = 48000;

    [JsonPropertyName("bitrate_kbps")]
    public uint BitrateKbps { get; set; } = 192;

    [JsonPropertyName("record_mic")]
    public bool RecordMic { get; set; } = true;

    [JsonPropertyName("record_game")]
    public bool RecordGame { get; set; } = true;

    [JsonPropertyName("record_voice")]
    public bool RecordVoice { get; set; } = true;

    [JsonPropertyName("record_desktop")]
    public bool RecordDesktop { get; set; } = true;

    [JsonPropertyName("mic_gain")]
    public float MicGain { get; set; } = 1.0f;

    [JsonPropertyName("game_gain")]
    public float GameGain { get; set; } = 1.0f;

    [JsonPropertyName("voice_gain")]
    public float VoiceGain { get; set; } = 1.0f;

    [JsonPropertyName("desktop_gain")]
    public float DesktopGain { get; set; } = 1.0f;

    [JsonPropertyName("mic_noise_gate_enabled")]
    public bool MicNoiseGateEnabled { get; set; }

    [JsonPropertyName("mic_noise_gate_threshold_db")]
    public float MicNoiseGateThresholdDb { get; set; } = -50.0f;

    [JsonPropertyName("mic_noise_suppression_enabled")]
    public bool MicNoiseSuppressionEnabled { get; set; }

    [JsonPropertyName("sync_offset_ms")]
    public int SyncOffsetMs { get; set; }
}

public sealed class DetectionConfigDto
{
    [JsonPropertyName("scan_steam_libraries")]
    public bool ScanSteamLibraries { get; set; } = true;

    [JsonPropertyName("scan_riot_games")]
    public bool ScanRiotGames { get; set; } = true;

    [JsonPropertyName("scan_epic_games")]
    public bool ScanEpicGames { get; set; } = true;

    [JsonPropertyName("custom_game_folders")]
    public List<string> CustomGameFolders { get; set; } = new();

    [JsonPropertyName("always_record")]
    public List<string> AlwaysRecord { get; set; } = new();

    [JsonPropertyName("never_record")]
    public List<string> NeverRecord { get; set; } = new();
}

public sealed class ClipHotkeyBindingDto
{
    [JsonPropertyName("duration_secs")]
    public uint DurationSecs { get; set; }

    [JsonPropertyName("modifiers")]
    public uint Modifiers { get; set; }

    [JsonPropertyName("vk_code")]
    public uint VkCode { get; set; }

    [JsonPropertyName("display")]
    public string Display { get; set; } = "";

    [JsonPropertyName("enabled")]
    public bool Enabled { get; set; } = true;

    public string DurationLabel => DurationSecs >= 60 ? $"{DurationSecs / 60} min" : $"{DurationSecs} sec";
}

public sealed class HotkeysConfigDto
{
    [JsonPropertyName("bindings")]
    public List<ClipHotkeyBindingDto> Bindings { get; set; } = new();

    [JsonPropertyName("replay_buffer_max_mb")]
    public uint ReplayBufferMaxMb { get; set; } = 768;

    [JsonPropertyName("sound_confirmation")]
    public bool SoundConfirmation { get; set; } = true;

    [JsonPropertyName("toast_confirmation")]
    public bool ToastConfirmation { get; set; } = true;
}

public sealed class KeyboardOverlayConfigDto
{
    [JsonPropertyName("show_on_screen")]
    public bool ShowOnScreen { get; set; }

    [JsonPropertyName("burn_into_recording")]
    public bool BurnIntoRecording { get; set; }

    [JsonPropertyName("disable_in_desktop_mode")]
    public bool DisableInDesktopMode { get; set; } = true;

    [JsonPropertyName("style")]
    public string Style { get; set; } = "obsidian_crimson";

    [JsonPropertyName("position_x_pct")]
    public float PositionXPct { get; set; } = 0.03f;

    [JsonPropertyName("position_y_pct")]
    public float PositionYPct { get; set; } = 0.78f;

    [JsonPropertyName("scale")]
    public float Scale { get; set; } = 1.0f;

    [JsonPropertyName("opacity")]
    public float Opacity { get; set; } = 0.92f;
}

public sealed class GeneralConfigDto
{
    [JsonPropertyName("start_with_windows")]
    public bool StartWithWindows { get; set; }

    [JsonPropertyName("minimize_to_tray")]
    public bool MinimizeToTray { get; set; } = true;

    [JsonPropertyName("show_tray_notifications")]
    public bool ShowTrayNotifications { get; set; } = true;
}

public sealed class RecorderConfigDto
{
    [JsonPropertyName("recording")]
    public RecordingConfigDto Recording { get; set; } = new();

    [JsonPropertyName("overlays")]
    public OverlayCaptureConfigDto Overlays { get; set; } = new();

    [JsonPropertyName("video")]
    public VideoQualityConfigDto Video { get; set; } = new();

    [JsonPropertyName("storage")]
    public StorageConfigDto Storage { get; set; } = new();

    [JsonPropertyName("audio")]
    public AudioConfigDto Audio { get; set; } = new();

    [JsonPropertyName("detection")]
    public DetectionConfigDto Detection { get; set; } = new();

    [JsonPropertyName("hotkeys")]
    public HotkeysConfigDto Hotkeys { get; set; } = new();

    [JsonPropertyName("keyboard_overlay")]
    public KeyboardOverlayConfigDto KeyboardOverlay { get; set; } = new();

    [JsonPropertyName("general")]
    public GeneralConfigDto General { get; set; } = new();
}
