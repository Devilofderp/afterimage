using System.Globalization;
using System.Runtime.InteropServices;
using System.Windows.Interop;
using GameRecorder.App.Interop;
using GameRecorder.App.Services;

namespace GameRecorder.App.Controls;

public sealed class MpvVideoHost : HwndHost
{
    private const int WsChild = 0x40000000;
    private const int WsVisible = 0x10000000;
    private const int WsClipChildren = 0x02000000;
    private const int SsNotify = 0x00000100;
    private const int WmLButtonDown = 0x0201;
    private const int WmLButtonUp = 0x0202;
    private const int WmKeyDown = 0x0100;
    private const int VkEscape = 0x1B;
    private const int WmPaint = 0x000F;
    private const int EmptyViewerColorRef = 0x0E0A09;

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

    [DllImport("user32.dll")]
    private static extern bool IsChild(IntPtr hWndParent, IntPtr hWnd);

    [StructLayout(LayoutKind.Sequential)]
    private struct PaintStruct
    {
        public IntPtr Hdc;
        public int Erase;
        public int Left, Top, Right, Bottom;
        public int Restore;
        public int IncUpdate;
        public long Reserved0, Reserved1, Reserved2, Reserved3;
    }

    [DllImport("user32.dll")]
    private static extern IntPtr BeginPaint(IntPtr hwnd, out PaintStruct ps);

    [DllImport("user32.dll")]
    private static extern bool EndPaint(IntPtr hwnd, in PaintStruct ps);

    [DllImport("user32.dll")]
    private static extern int FillRect(IntPtr hdc, in NativeRect rect, IntPtr brush);

    [StructLayout(LayoutKind.Sequential)]
    private readonly record struct NativeRect(int Left, int Top, int Right, int Bottom);

    [DllImport("gdi32.dll")]
    private static extern IntPtr CreateSolidBrush(int colorRef);

    private static readonly IntPtr EmptyViewerBrush = CreateSolidBrush(EmptyViewerColorRef);

    private IntPtr _childHwnd;
    private IntPtr _mpv;
    private string? _pendingFile;
    private bool _isReady;
    private bool _filterHooked;
    private bool _mouseDownInVideo;
    private int _mouseDownX;
    private int _mouseDownY;
    private double _masterVolumePercent = 100.0;
    private bool _masterMuted;
    private double _singleTrackGain = 1.0;
    private bool _allTracksMuted;

    public event Action? VideoClicked;
    public event Action? EscapePressed;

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
            WsChild | WsVisible | WsClipChildren | SsNotify,
            0,
            0,
            Math.Max(1, (int)ActualWidth),
            Math.Max(1, (int)ActualHeight),
            hwndParent.Handle,
            IntPtr.Zero,
            IntPtr.Zero,
            IntPtr.Zero);

        InitMpvOnHwnd();
        if (!_filterHooked)
        {
            ComponentDispatcher.ThreadFilterMessage += OnThreadFilterMessage;
            _filterHooked = true;
        }
        return new HandleRef(this, _childHwnd);
    }

    protected override IntPtr WndProc(IntPtr hwnd, int msg, IntPtr wParam, IntPtr lParam, ref bool handled)
    {
        // A static control paints itself near-white until mpv opens its video window.
        if (msg == WmPaint)
        {
            var hdc = BeginPaint(hwnd, out var ps);
            FillRect(hdc, new NativeRect(ps.Left, ps.Top, ps.Right, ps.Bottom), EmptyViewerBrush);
            EndPaint(hwnd, ps);
            handled = true;
            return IntPtr.Zero;
        }
        return base.WndProc(hwnd, msg, wParam, lParam, ref handled);
    }

    private bool IsVideoHwnd(IntPtr hwnd) =>
        _childHwnd != IntPtr.Zero && hwnd != IntPtr.Zero && (hwnd == _childHwnd || IsChild(_childHwnd, hwnd));

    private static (int X, int Y) UnpackMouseCoords(IntPtr lParam)
    {
        long raw = lParam.ToInt64();
        int x = unchecked((short)(raw & 0xFFFF));
        int y = unchecked((short)((raw >> 16) & 0xFFFF));
        return (x, y);
    }

    private void OnThreadFilterMessage(ref MSG msg, ref bool handled)
    {
        if (handled || _childHwnd == IntPtr.Zero) return;

        switch (msg.message)
        {
            case WmLButtonDown:
                if (IsVideoHwnd(msg.hwnd))
                {
                    var (x, y) = UnpackMouseCoords(msg.lParam);
                    _mouseDownInVideo = true;
                    _mouseDownX = x;
                    _mouseDownY = y;
                }
                else
                {
                    _mouseDownInVideo = false;
                }
                break;

            case WmLButtonUp:
                if (_mouseDownInVideo)
                {
                    _mouseDownInVideo = false;
                    if (IsVideoHwnd(msg.hwnd))
                    {
                        var (x, y) = UnpackMouseCoords(msg.lParam);
                        if (ViewerTrimMath.IsClickWithinThreshold(_mouseDownX, _mouseDownY, x, y, maxMovementPx: 6))
                        {
                            VideoClicked?.Invoke();
                        }
                    }
                }
                break;

            case WmKeyDown:
                if ((int)msg.wParam == VkEscape && IsVideoHwnd(msg.hwnd))
                {
                    EscapePressed?.Invoke();
                }
                break;
        }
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
        MpvNative.SetOptionString(_mpv, "input-vo-keyboard", "no");
        MpvNative.SetOptionString(_mpv, "input-default-bindings", "no");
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

    public void ApplyTrackMix(IReadOnlyList<float> gains, bool track0IsFullMix = false)
    {
        if (!IsReady || gains.Count == 0) return;

        // Play Track 1 (Full Mix) directly when all isolated stems are at unity to avoid lavfi-complex overhead.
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

        // Master volume/mute stays on libmpv's output stage after [ao].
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
        if (_filterHooked)
        {
            ComponentDispatcher.ThreadFilterMessage -= OnThreadFilterMessage;
            _filterHooked = false;
        }
        _mouseDownInVideo = false;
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
