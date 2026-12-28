using System.Globalization;
using System.Runtime.InteropServices;
using System.Windows.Interop;
using GameRecorder.App.Interop;

namespace GameRecorder.App.Controls;

/// <summary>
/// Embedded native Win32 child window hosting libmpv hardware-accelerated video playback
/// with real-time multi-track audio mixing via lavfi-complex.
/// </summary>
public sealed class MpvVideoHost : HwndHost
{
    private const int WsChild = 0x40000000;
    private const int WsVisible = 0x10000000;
    private const int WsClipChildren = 0x02000000;

    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern IntPtr CreateWindowExW(
        int dwExStyle,
        string lpClassName,
        string lpWindowName,
        int dwStyle,
        int x,
        int y,
        int nWidth,
        int nHeight,
        IntPtr hWndParent,
        IntPtr hMenu,
        IntPtr hInstance,
        IntPtr lpParam);

    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool DestroyWindow(IntPtr hwnd);

    private IntPtr _childHwnd;
    private IntPtr _mpv;
    private string? _pendingFile;
    private bool _isReady;
    private double _masterVolumePercent = 100.0;
    private bool _masterMuted;
    private double _singleTrackGain = 1.0;
    private bool _allTracksMuted;

    public string? InitError { get; private set; }
    public bool IsReady => _isReady && _mpv != IntPtr.Zero;
    public double MasterVolumePercent => _masterVolumePercent;
    public bool IsMasterMuted => _masterMuted;

    public static double ComputeEffectiveMpvVolume(double masterVolumePercent, double trackGain)
    {
        double master = double.IsFinite(masterVolumePercent) ? Math.Clamp(masterVolumePercent, 0.0, 100.0) : 100.0;
        double gain = double.IsFinite(trackGain) ? Math.Clamp(trackGain, 0.0, 2.0) : 1.0;
        return Math.Clamp(master * gain, 0.0, 200.0);
    }

    public static bool ComputeEffectiveMpvMute(bool masterMuted, bool allTracksMuted) =>
        masterMuted || allTracksMuted;

    protected override HandleRef BuildWindowCore(HandleRef hwndParent)
    {
        _childHwnd = CreateWindowExW(
            0,
            "static",
            "",
            WsChild | WsVisible | WsClipChildren,
            0,
            0,
            Math.Max(1, (int)ActualWidth),
            Math.Max(1, (int)ActualHeight),
            hwndParent.Handle,
            IntPtr.Zero,
            IntPtr.Zero,
            IntPtr.Zero);

        InitMpvOnHwnd();
        return new HandleRef(this, _childHwnd);
    }

    private void InitMpvOnHwnd()
    {
        if (!MpvNative.EnsureLoaded(out var err))
        {
            InitError = err;
            return;
        }

        _mpv = MpvNative.Create();
        if (_mpv == IntPtr.Zero)
        {
            InitError = "mpv_create() returned null.";
            return;
        }

        MpvNative.SetPropertyInt64(_mpv, "wid", _childHwnd.ToInt64());
        MpvNative.SetOptionString(_mpv, "vo", "gpu");
        MpvNative.SetOptionString(_mpv, "gpu-api", "d3d11");
        MpvNative.SetOptionString(_mpv, "hwdec", "auto-safe");
        MpvNative.SetOptionString(_mpv, "scale", "spline36");
        MpvNative.SetOptionString(_mpv, "dscale", "mitchell");
        MpvNative.SetOptionString(_mpv, "cscale", "spline36");
        MpvNative.SetOptionString(_mpv, "correct-downscaling", "yes");
        MpvNative.SetOptionString(_mpv, "dither-depth", "auto");
        MpvNative.SetOptionString(_mpv, "video-sync", "audio");
        MpvNative.SetOptionString(_mpv, "keep-open", "yes");
        MpvNative.SetOptionString(_mpv, "hr-seek", "yes");
        MpvNative.SetOptionString(_mpv, "osc", "no");
        MpvNative.SetOptionString(_mpv, "osd-level", "0");
        MpvNative.SetOptionString(_mpv, "background-color", "#090A0E");
        MpvNative.SetOptionString(
            _mpv,
            "volume",
            ComputeEffectiveMpvVolume(_masterVolumePercent, _singleTrackGain).ToString("F2", CultureInfo.InvariantCulture));
        MpvNative.SetOptionString(
            _mpv,
            "mute",
            ComputeEffectiveMpvMute(_masterMuted, _allTracksMuted) ? "yes" : "no");

        int rc = MpvNative.Initialize(_mpv);
        if (rc < 0)
        {
            InitError = $"mpv_initialize() failed (code {rc}).";
            MpvNative.TerminateDestroy(_mpv);
            _mpv = IntPtr.Zero;
            return;
        }

        _isReady = true;
        ApplyMasterAudioState();
        if (!string.IsNullOrEmpty(_pendingFile))
        {
            LoadFile(_pendingFile);
            _pendingFile = null;
        }
    }

    public void SetMasterVolume(double volumePercent)
    {
        _masterVolumePercent = double.IsFinite(volumePercent)
            ? Math.Clamp(volumePercent, 0.0, 100.0)
            : 100.0;
        ApplyMasterAudioState();
    }

    public void SetMasterMuted(bool muted)
    {
        _masterMuted = muted;
        ApplyMasterAudioState();
    }

    public double CurrentMpvVolume =>
        IsReady && MpvNative.TryGetDouble(_mpv, "volume", out var v)
            ? v
            : ComputeEffectiveMpvVolume(_masterVolumePercent, _singleTrackGain);

    public bool CurrentMpvMuted =>
        IsReady && MpvNative.TryGetFlag(_mpv, "mute", out var m)
            ? m
            : ComputeEffectiveMpvMute(_masterMuted, _allTracksMuted);

    private void ApplyMasterAudioState()
    {
        if (!IsReady) return;
        MpvNative.SetPropertyDouble(_mpv, "volume", ComputeEffectiveMpvVolume(_masterVolumePercent, _singleTrackGain));
        MpvNative.SetPropertyFlag(_mpv, "mute", ComputeEffectiveMpvMute(_masterMuted, _allTracksMuted));
    }

    public void LoadFile(string filePath)
    {
        if (!IsReady)
        {
            _pendingFile = filePath;
            return;
        }
        _singleTrackGain = 1.0;
        _allTracksMuted = false;
        MpvNative.SetPropertyString(_mpv, "lavfi-complex", "");
        ApplyMasterAudioState();
        MpvNative.Command(_mpv, "loadfile", filePath, "replace");
        MpvNative.SetPropertyFlag(_mpv, "pause", false);
    }

    public void Stop()
    {
        if (!IsReady) return;
        MpvNative.SetPropertyFlag(_mpv, "pause", true);
        MpvNative.Command(_mpv, "stop");
    }

    public void SetPaused(bool paused)
    {
        if (!IsReady) return;
        MpvNative.SetPropertyFlag(_mpv, "pause", paused);
    }

    public bool IsPaused => IsReady && MpvNative.TryGetFlag(_mpv, "pause", out var p) && p;

    public double TimePos => IsReady && MpvNative.TryGetDouble(_mpv, "time-pos", out var t) ? t : 0.0;

    public double Duration => IsReady && MpvNative.TryGetDouble(_mpv, "duration", out var d) ? d : 0.0;

    public void SeekExact(double seconds)
    {
        if (!IsReady) return;
        MpvNative.Command(
            _mpv,
            "seek",
            Math.Max(0, seconds).ToString("F4", CultureInfo.InvariantCulture),
            "absolute",
            "exact");
    }

    public void FrameStepForward()
    {
        if (!IsReady) return;
        MpvNative.Command(_mpv, "frame-step");
    }

    public void FrameStepBackward()
    {
        if (!IsReady) return;
        MpvNative.Command(_mpv, "frame-back-step");
    }

    /// <summary>
    /// Applies live per-track mute and volume gains in libmpv so preview playback matches the exported MP4 mix.
    /// When `track0IsFullMix` is true and every isolated stem is at default 100% unity gain, plays Track 1 (Full Mix)
    /// directly with zero lavfi-complex filtergraph overhead.
    /// </summary>
    public void ApplyTrackMix(IReadOnlyList<float> gains, bool track0IsFullMix = false)
    {
        if (!IsReady || gains.Count == 0) return;

        if (track0IsFullMix && gains.Count >= 2)
        {
            bool allStemsUnity = true;
            for (int i = 1; i < gains.Count; i++)
            {
                if (Math.Abs(gains[i] - 1.0f) > 0.015f)
                {
                    allStemsUnity = false;
                    break;
                }
            }
            if (allStemsUnity)
            {
                _singleTrackGain = 1.0;
                _allTracksMuted = false;
                MpvNative.SetPropertyString(_mpv, "lavfi-complex", "");
                MpvNative.SetPropertyInt64(_mpv, "aid", 1);
                ApplyMasterAudioState();
                return;
            }
        }

        var active = new List<(int Aid, float Gain)>();
        for (int i = 0; i < gains.Count; i++)
        {
            if (gains[i] > 0.001f)
                active.Add((i + 1, gains[i]));
        }

        if (active.Count == 0)
        {
            _singleTrackGain = 1.0;
            _allTracksMuted = true;
            MpvNative.SetPropertyString(_mpv, "lavfi-complex", "");
            ApplyMasterAudioState();
            return;
        }

        _allTracksMuted = false;
        if (active.Count == 1)
        {
            _singleTrackGain = active[0].Gain;
            MpvNative.SetPropertyString(_mpv, "lavfi-complex", "");
            MpvNative.SetPropertyInt64(_mpv, "aid", active[0].Aid);
            ApplyMasterAudioState();
            return;
        }

        // Build live multi-track lavfi-complex filtergraph mixing all enabled tracks at their chosen volumes.
        // Master volume and mute remain applied smoothly at the libmpv output stage after [ao].
        _singleTrackGain = 1.0;
        var parts = new List<string>();
        var mixInputs = new List<string>();
        for (int k = 0; k < active.Count; k++)
        {
            var (aid, g) = active[k];
            string label = $"a{k}";
            parts.Add($"[aid{aid}]volume={g.ToString("F3", CultureInfo.InvariantCulture)}[{label}]");
            mixInputs.Add($"[{label}]");
        }
        parts.Add($"{string.Join("", mixInputs)}amix=inputs={active.Count}:duration=longest:dropout_transition=0:normalize=0[ao]");
        MpvNative.SetPropertyString(_mpv, "lavfi-complex", string.Join(";", parts));
        ApplyMasterAudioState();
    }

    protected override void DestroyWindowCore(HandleRef hwnd)
    {
        if (_mpv != IntPtr.Zero)
        {
            MpvNative.TerminateDestroy(_mpv);
            _mpv = IntPtr.Zero;
            _isReady = false;
        }
        if (_childHwnd != IntPtr.Zero)
        {
            DestroyWindow(_childHwnd);
            _childHwnd = IntPtr.Zero;
        }
    }
}
