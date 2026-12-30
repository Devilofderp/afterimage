using System.Collections.ObjectModel;
using System.ComponentModel;
using System.IO;
using System.Windows;
using System.Windows.Automation;
using System.Windows.Controls;
using System.Windows.Input;
using System.Windows.Threading;
using GameRecorder.App.Models;
using GameRecorder.App.Services;
using Microsoft.Win32;

namespace GameRecorder.App.Views;

public partial class ViewerView : UserControl
{
    public sealed class TrackMixerVm : INotifyPropertyChanged
    {
        private bool _isMuted;
        private double _volume = 1.0;

        public int StreamIndex { get; init; }
        public string DisplayTitle { get; init; } = "";

        public bool IsMuted
        {
            get => _isMuted;
            set
            {
                if (_isMuted != value)
                {
                    _isMuted = value;
                    OnChanged(nameof(IsMuted));
                    OnChanged(nameof(IsNotMuted));
                    OnChanged(nameof(MuteLabel));
                }
            }
        }

        public bool IsNotMuted => !_isMuted;
        public string MuteLabel => _isMuted ? "MUTE" : "ON";

        public double Volume
        {
            get => _volume;
            set
            {
                if (Math.Abs(_volume - value) > 0.001)
                {
                    _volume = value;
                    OnChanged(nameof(Volume));
                    OnChanged(nameof(VolumePercentText));
                }
            }
        }

        public string VolumePercentText => $"{Volume * 100:F0}%";
        public float EffectiveGain => IsMuted ? 0f : (float)Volume;

        public event PropertyChangedEventHandler? PropertyChanged;
        private void OnChanged(string name) => PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(name));
    }

    private enum ActiveTrimDrag
    {
        None,
        InHandle,
        OutHandle,
    }

    private EngineClient? _client;
    private RecordingEntryDto? _currentEntry;
    private MediaFileInfoDto? _mediaInfo;
    private readonly ObservableCollection<TrackMixerVm> _trackControls = new();
    private readonly DispatcherTimer _playbackTimer;
    private readonly DispatcherTimer _volumeSaveTimer;
    private double _durationSecs;
    private double _fps = 60.0;
    private double _trimInSecs;
    private double _trimOutSecs;
    private bool _draggingScrubber;
    private ActiveTrimDrag _trimDrag = ActiveTrimDrag.None;
    private bool _suppressScrubSeek;
    private bool _suppressVolumeEvents;
    private bool _previewTrimRange;
    private bool _isExporting;
    private bool _isFullscreen;
    private int _totalAudioStreamCount;
    private bool _track0IsFullMix;
    private double _masterVolumePercent = 100.0;
    private double _lastNonZeroMasterVolume = 100.0;
    private bool _masterMuted;
    private bool _volumePrefsDirty;

    public event Action? ClipExported;
    public event Action<bool>? FullscreenToggleRequested;
    public event Action? EscapePressed;

    public bool IsFullscreen => _isFullscreen;

    public ViewerView()
    {
        InitializeComponent();
        TracksList.ItemsSource = _trackControls;

        MpvHost.VideoClicked += OnVideoSurfaceClicked;
        MpvHost.EscapePressed += () => EscapePressed?.Invoke();

        _playbackTimer = new DispatcherTimer { Interval = TimeSpan.FromMilliseconds(50) };
        _playbackTimer.Tick += PlaybackTimer_Tick;

        _volumeSaveTimer = new DispatcherTimer { Interval = TimeSpan.FromMilliseconds(250) };
        _volumeSaveTimer.Tick += (_, _) =>
        {
            _volumeSaveTimer.Stop();
            FlushPendingVolumePreferences();
        };

        LoadSavedPlayerVolume();
        UpdatePlayPauseVisual(isPaused: true);
        UpdateFullscreenVisual(isFullscreen: false);
        SizeChanged += (_, _) => UpdateTrimHighlightVisual();
        TrimHandlesCanvas.SizeChanged += (_, _) => UpdateTrimHighlightVisual();
    }

    private void LoadSavedPlayerVolume()
    {
        var prefs = PlayerPreferencesStore.Load();
        _masterVolumePercent = prefs.VolumePercent;
        _lastNonZeroMasterVolume = prefs.VolumePercent > 0.5 ? prefs.VolumePercent : 50.0;
        _masterMuted = prefs.Muted;

        MpvHost.SetMasterVolume(_masterVolumePercent);
        MpvHost.SetMasterMuted(_masterMuted);

        _suppressVolumeEvents = true;
        MasterVolumeSlider.Value = _masterVolumePercent;
        _suppressVolumeEvents = false;
        UpdateMasterVolumeVisuals();
    }

    private void UpdateMasterVolumeVisuals()
    {
        bool effectivelyMuted = _masterMuted || _masterVolumePercent <= 0.5;
        int rounded = (int)Math.Round(_masterVolumePercent);
        MasterVolumeText.Text = _masterMuted ? "MUTE" : $"{rounded}%";
        MasterVolumeSlider.Opacity = _masterMuted ? 0.45 : 1.0;

        VolumeWaveLow.Visibility = !effectivelyMuted && _masterVolumePercent > 0.5
            ? Visibility.Visible
            : Visibility.Collapsed;
        VolumeWaveHigh.Visibility = !effectivelyMuted && _masterVolumePercent >= 50.0
            ? Visibility.Visible
            : Visibility.Collapsed;
        VolumeMuteSlash.Visibility = effectivelyMuted ? Visibility.Visible : Visibility.Collapsed;

        var iconBrush = effectivelyMuted
            ? (System.Windows.Media.Brush)FindResource("CrimsonBrightBrush")
            : (System.Windows.Media.Brush)FindResource("TextSecondaryBrush");
        VolumeSpeakerPath.Fill = iconBrush;
        MasterMuteBtn.ToolTip = effectivelyMuted
            ? "Unmute player audio"
            : $"Mute player audio ({rounded}%)";
    }

    private void UpdatePlayPauseVisual(bool isPaused)
    {
        PlayIconPath.Visibility = isPaused ? Visibility.Visible : Visibility.Collapsed;
        PauseIconPath.Visibility = isPaused ? Visibility.Collapsed : Visibility.Visible;
        string label = isPaused ? "Play" : "Pause";
        PlayPauseBtn.ToolTip = label;
        AutomationProperties.SetName(PlayPauseBtn, label);
    }

    private void UpdateFullscreenVisual(bool isFullscreen)
    {
        FullscreenEnterIcon.Visibility = isFullscreen ? Visibility.Collapsed : Visibility.Visible;
        FullscreenExitIcon.Visibility = isFullscreen ? Visibility.Visible : Visibility.Collapsed;
        string label = isFullscreen ? "Exit Fullscreen" : "Fullscreen";
        FullscreenBtn.ToolTip = label;
        AutomationProperties.SetName(FullscreenBtn, label);
    }

    public void SetFullscreenMode(bool isFullscreen)
    {
        _isFullscreen = isFullscreen;
        ViewerTitleRow.Visibility = isFullscreen ? Visibility.Collapsed : Visibility.Visible;
        AudioMixerPanel.Visibility = isFullscreen ? Visibility.Collapsed : Visibility.Visible;
        MixerSpacerColumn.Width = new GridLength(isFullscreen ? 0 : 10);
        AudioMixerColumn.Width = new GridLength(isFullscreen ? 0 : 272);
        VideoSurfaceBorder.BorderThickness = new Thickness(isFullscreen ? 0 : 1);
        VideoSurfaceBorder.CornerRadius = new CornerRadius(isFullscreen ? 0 : 6);
        TransportBarBorder.Margin = new Thickness(isFullscreen ? 6 : 0, isFullscreen ? 4 : 8, isFullscreen ? 6 : 0, isFullscreen ? 4 : 0);
        UpdateFullscreenVisual(isFullscreen);
        Dispatcher.InvokeAsync(UpdateTrimHighlightVisual, DispatcherPriority.Loaded);
    }

    private void ScheduleVolumePreferencesSave()
    {
        _volumePrefsDirty = true;
        _volumeSaveTimer.Stop();
        _volumeSaveTimer.Start();
    }

    private void FlushPendingVolumePreferences()
    {
        _volumeSaveTimer.Stop();
        if (!_volumePrefsDirty) return;
        _volumePrefsDirty = false;
        PlayerPreferencesStore.Save(new PlayerPreferences
        {
            VolumePercent = _masterVolumePercent,
            Muted = _masterMuted,
        });
    }

    public void AttachClient(EngineClient client) => _client = client;

    private void SetExportButtonsEnabled(bool enabled)
    {
        CreateClipBtn.IsEnabled = enabled && !_isExporting;
        ExportMp4Btn.IsEnabled = enabled && !_isExporting;
    }

    public async Task LoadRecordingAsync(RecordingEntryDto entry)
    {
        _currentEntry = entry;
        _previewTrimRange = false;
        SetExportStatus("");
        ExportProgressBar.Visibility = Visibility.Collapsed;

        ViewerTitleText.Text = entry.FileName;
        ViewerMetaText.Text = $"{entry.GameName} • {entry.ResolutionBadge}";

        if (!File.Exists(entry.FilePath))
        {
            OverlayPromptText.Text = "File not found on disk.";
            ViewerEmptyOverlay.Visibility = Visibility.Visible;
            SetExportButtonsEnabled(false);
            UpdatePlayPauseVisual(isPaused: true);
            return;
        }

        try
        {
            _mediaInfo = _client != null ? await _client.ProbeMediaAsync(entry.FilePath) : null;
        }
        catch
        {
            _mediaInfo = null;
        }

        _durationSecs = Math.Max(0.1, _mediaInfo?.DurationSecs > 0 ? _mediaInfo.DurationSecs : entry.DurationSecs);
        _fps = _mediaInfo?.Fps is > 10 and <= 240 ? _mediaInfo.Fps : Math.Max(30, entry.Fps);
        _trimInSecs = 0.0;
        _trimOutSecs = _durationSecs;

        _suppressScrubSeek = true;
        ScrubSlider.Minimum = 0;
        ScrubSlider.Maximum = _durationSecs;
        ScrubSlider.Value = 0;
        _suppressScrubSeek = false;

        BuildTrackMixerControls();
        UpdateTrimLabels();
        _ = Dispatcher.InvokeAsync(UpdateTrimHighlightVisual, DispatcherPriority.Loaded);
        TimecodeText.Text = $"{ViewerTrimMath.FormatTimeCompact(0)} / {ViewerTrimMath.FormatTimeCompact(_durationSecs)}";

        if (!MpvHost.IsReady && !string.IsNullOrEmpty(MpvHost.InitError))
        {
            OverlayPromptText.Text = MpvHost.InitError;
            ViewerEmptyOverlay.Visibility = Visibility.Visible;
            UpdatePlayPauseVisual(isPaused: true);
        }
        else
        {
            ViewerEmptyOverlay.Visibility = Visibility.Collapsed;
            MpvHost.LoadFile(entry.FilePath);
            UpdatePlayPauseVisual(isPaused: false);
            // Allow mpv brief init before applying multi-track lavfi-complex mix.
            await Task.Delay(180);
            ApplyCurrentAudioMixToMpv();
            _playbackTimer.Start();
        }

        SetExportButtonsEnabled(true);
    }

    private void BuildTrackMixerControls()
    {
        _trackControls.Clear();
        int count = (int)(_mediaInfo?.AudioTracks ?? _currentEntry?.AudioTracks ?? 0);
        _totalAudioStreamCount = count;
        var titles = _mediaInfo?.AudioTitles ?? new List<string>();

        bool firstIsFullMix = count >= 2 && (
            (titles.Count > 0 && (titles[0].Equals("Full Mix", StringComparison.OrdinalIgnoreCase)
                               || titles[0].Equals("All Audio", StringComparison.OrdinalIgnoreCase)))
            || count >= 3);
        _track0IsFullMix = firstIsFullMix;

        if (firstIsFullMix)
        {
            // Track 0 is Full Mix and Tracks 1..N-1 are isolated stems (Mic, Game, Discord, Spotify, etc.).
            // Expose the isolated stems so toggling/adjusting each gives independent control without doubling Track 0.
            string[] fallbackNames = { "Full Mix", "Microphone", "Game", "Voice", "Desktop" };
            for (int i = 1; i < count; i++)
            {
                string title = i < titles.Count && !string.IsNullOrWhiteSpace(titles[i])
                    ? titles[i]
                    : (i < fallbackNames.Length ? fallbackNames[i] : $"Track {i + 1}");
                _trackControls.Add(new TrackMixerVm { StreamIndex = i, DisplayTitle = title, Volume = 1.0, IsMuted = false });
            }
        }
        else
        {
            for (int i = 0; i < count; i++)
            {
                string title = i < titles.Count && !string.IsNullOrWhiteSpace(titles[i]) ? titles[i] : $"Track {i + 1}";
                _trackControls.Add(new TrackMixerVm { StreamIndex = i, DisplayTitle = title, Volume = 1.0, IsMuted = false });
            }
        }
    }

    private float[] BuildFullStreamGainsArray()
    {
        if (_totalAudioStreamCount <= 0) return Array.Empty<float>();
        var gains = new float[_totalAudioStreamCount];
        foreach (var vm in _trackControls)
        {
            if (vm.StreamIndex >= 0 && vm.StreamIndex < gains.Length)
                gains[vm.StreamIndex] = vm.EffectiveGain;
        }
        return gains;
    }

    private void ApplyCurrentAudioMixToMpv()
    {
        if (!MpvHost.IsReady) return;
        MpvHost.ApplyTrackMix(BuildFullStreamGainsArray(), _track0IsFullMix);
    }

    public void StopPlayback()
    {
        FlushPendingVolumePreferences();
        _playbackTimer.Stop();
        MpvHost.Stop();
        UpdatePlayPauseVisual(isPaused: true);
    }

    private void PlaybackTimer_Tick(object? sender, EventArgs e)
    {
        if (!MpvHost.IsReady) return;
        double mpvDur = MpvHost.Duration;
        if (mpvDur > 0.1 && Math.Abs(mpvDur - _durationSecs) > 0.25)
        {
            bool outWasAtEnd = Math.Abs(_trimOutSecs - _durationSecs) < 0.2;
            _durationSecs = mpvDur;
            ScrubSlider.Maximum = _durationSecs;
            if (outWasAtEnd) _trimOutSecs = _durationSecs;
            UpdateTrimLabels();
        }

        double pos = Math.Clamp(MpvHost.TimePos, 0, _durationSecs);
        if (_previewTrimRange && pos >= _trimOutSecs - 0.015)
        {
            MpvHost.SetPaused(true);
            MpvHost.SeekExact(_trimOutSecs);
            _previewTrimRange = false;
        }

        if (!_draggingScrubber && _trimDrag == ActiveTrimDrag.None)
        {
            _suppressScrubSeek = true;
            ScrubSlider.Value = pos;
            _suppressScrubSeek = false;
        }

        TimecodeText.Text = $"{ViewerTrimMath.FormatTimeCompact(pos)} / {ViewerTrimMath.FormatTimeCompact(_durationSecs)}";
        UpdatePlayPauseVisual(MpvHost.IsPaused);
    }

    private void UpdateTrimLabels()
    {
        (_trimInSecs, _trimOutSecs) = ViewerTrimMath.ClampTrimIn(_trimInSecs, _trimOutSecs, _durationSecs);
        double clipDur = Math.Max(0.0, _trimOutSecs - _trimInSecs);

        bool isTrimmed = _trimInSecs > 0.02 || (_durationSecs - _trimOutSecs) > 0.02;
        TrimRangeText.Text = isTrimmed
            ? $"[{ViewerTrimMath.FormatTimeCompact(_trimInSecs)}–{ViewerTrimMath.FormatTimeCompact(_trimOutSecs)} • {ViewerTrimMath.FormatClipDurationLabel(clipDur)}]"
            : "";
        TrimRangeText.ToolTip = $"Selected clip length: {ViewerTrimMath.FormatClipDurationLabel(clipDur)}";

        ClipSelectionSummaryText.Text = _currentEntry != null
            ? ViewerTrimMath.FormatClipSelectionSummary(_trimInSecs, _trimOutSecs)
            : "No range selected";

        UpdateTrimHighlightVisual();
    }

    private void UpdateTrimHighlightVisual()
    {
        if (TrimHighlightCanvas == null || TrimHighlightBar == null || _durationSecs <= 0) return;
        double totalW = TrimHighlightCanvas.ActualWidth;
        if (totalW <= 1) return;

        double x1 = ViewerTrimMath.SecondsToPixel(_trimInSecs, totalW, _durationSecs);
        double x2 = Math.Max(x1, ViewerTrimMath.SecondsToPixel(_trimOutSecs, totalW, _durationSecs));
        Canvas.SetLeft(TrimHighlightBar, x1);
        TrimHighlightBar.Width = Math.Max(2, x2 - x1);

        double handlesW = TrimHandlesCanvas.ActualWidth > 1 ? TrimHandlesCanvas.ActualWidth : totalW;
        double hx1 = ViewerTrimMath.SecondsToPixel(_trimInSecs, handlesW, _durationSecs);
        double hx2 = ViewerTrimMath.SecondsToPixel(_trimOutSecs, handlesW, _durationSecs);
        double halfHandle = TrimInHandle.Width * 0.5;
        Canvas.SetLeft(TrimInHandle, Math.Clamp(hx1 - halfHandle, -halfHandle, handlesW - halfHandle));
        Canvas.SetLeft(TrimOutHandle, Math.Clamp(hx2 - halfHandle, -halfHandle, handlesW - halfHandle));
    }

    private void SetExportStatus(string message)
    {
        ExportStatusText.Text = message;
        ExportStatusText.Visibility = string.IsNullOrWhiteSpace(message) ? Visibility.Collapsed : Visibility.Visible;
    }

    private void OnVideoSurfaceClicked()
    {
        if (_currentEntry == null || ViewerEmptyOverlay.Visibility == Visibility.Visible || !MpvHost.IsReady)
            return;
        TogglePlayPause();
    }

    private void TogglePlayPause()
    {
        if (!MpvHost.IsReady) return;
        _previewTrimRange = false;
        bool nextPaused = !MpvHost.IsPaused;
        MpvHost.SetPaused(nextPaused);
        UpdatePlayPauseVisual(nextPaused);
    }

    private void ScrubSlider_DragStart(object sender, MouseButtonEventArgs e) => _draggingScrubber = true;

    private void ScrubSlider_DragEnd(object sender, MouseButtonEventArgs e)
    {
        _draggingScrubber = false;
        MpvHost.SeekExact(ScrubSlider.Value);
    }

    private void ScrubSlider_ValueChanged(object sender, RoutedPropertyChangedEventArgs<double> e)
    {
        if (_suppressScrubSeek || !IsLoaded || MpvHost == null || !MpvHost.IsReady) return;
        if (_draggingScrubber)
            MpvHost.SeekExact(e.NewValue);
    }

    private void TrimInHandle_MouseDown(object sender, MouseButtonEventArgs e)
    {
        if (_currentEntry == null || _durationSecs <= 0) return;
        _trimDrag = ActiveTrimDrag.InHandle;
        TrimInHandle.CaptureMouse();
        e.Handled = true;
    }

    private void TrimOutHandle_MouseDown(object sender, MouseButtonEventArgs e)
    {
        if (_currentEntry == null || _durationSecs <= 0) return;
        _trimDrag = ActiveTrimDrag.OutHandle;
        TrimOutHandle.CaptureMouse();
        e.Handled = true;
    }

    private void TrimHandle_MouseMove(object sender, MouseEventArgs e)
    {
        if (_trimDrag == ActiveTrimDrag.None || _durationSecs <= 0) return;
        double width = TrimHandlesCanvas.ActualWidth;
        if (width <= 1) return;

        double px = e.GetPosition(TrimHandlesCanvas).X;
        double secs = ViewerTrimMath.PixelToSeconds(px, width, _durationSecs);

        if (_trimDrag == ActiveTrimDrag.InHandle)
        {
            (_trimInSecs, _trimOutSecs) = ViewerTrimMath.ClampTrimIn(secs, _trimOutSecs, _durationSecs);
            if (MpvHost.IsReady) MpvHost.SeekExact(_trimInSecs);
        }
        else
        {
            (_trimInSecs, _trimOutSecs) = ViewerTrimMath.ClampTrimOut(secs, _trimInSecs, _durationSecs);
            if (MpvHost.IsReady) MpvHost.SeekExact(_trimOutSecs);
        }

        UpdateTrimLabels();
        e.Handled = true;
    }

    private void TrimHandle_MouseUp(object sender, MouseButtonEventArgs e)
    {
        if (_trimDrag == ActiveTrimDrag.None) return;
        if (_trimDrag == ActiveTrimDrag.InHandle)
            TrimInHandle.ReleaseMouseCapture();
        else
            TrimOutHandle.ReleaseMouseCapture();
        _trimDrag = ActiveTrimDrag.None;
        e.Handled = true;
    }

    private void PlayPause_Click(object sender, RoutedEventArgs e) => TogglePlayPause();

    private void StepBack_Click(object sender, RoutedEventArgs e) => MpvHost.FrameStepBackward();
    private void StepForward_Click(object sender, RoutedEventArgs e) => MpvHost.FrameStepForward();

    private void Fullscreen_Click(object sender, RoutedEventArgs e) =>
        FullscreenToggleRequested?.Invoke(!_isFullscreen);

    private void SetIn_Click(object sender, RoutedEventArgs e)
    {
        double pos = MpvHost.IsReady ? MpvHost.TimePos : ScrubSlider.Value;
        double targetOut = pos >= _trimOutSecs - ViewerTrimMath.MinTrimSpanSecs
            ? Math.Min(_durationSecs, pos + 0.5)
            : _trimOutSecs;
        (_trimInSecs, _trimOutSecs) = ViewerTrimMath.ClampTrimIn(pos, targetOut, _durationSecs);
        UpdateTrimLabels();
    }

    private void SetOut_Click(object sender, RoutedEventArgs e)
    {
        double pos = MpvHost.IsReady ? MpvHost.TimePos : ScrubSlider.Value;
        double targetIn = pos <= _trimInSecs + ViewerTrimMath.MinTrimSpanSecs
            ? Math.Max(0.0, pos - 0.5)
            : _trimInSecs;
        (_trimInSecs, _trimOutSecs) = ViewerTrimMath.ClampTrimOut(pos, targetIn, _durationSecs);
        UpdateTrimLabels();
    }

    private void ResetTrim_Click(object sender, RoutedEventArgs e)
    {
        _trimInSecs = 0;
        _trimOutSecs = _durationSecs;
        UpdateTrimLabels();
    }

    private void TrackControl_Changed(object sender, RoutedEventArgs e) => ApplyCurrentAudioMixToMpv();

    private void TrackSlider_ValueChanged(object sender, RoutedPropertyChangedEventArgs<double> e) => ApplyCurrentAudioMixToMpv();

    private void MasterVolumeSlider_ValueChanged(object sender, RoutedPropertyChangedEventArgs<double> e)
    {
        if (_suppressVolumeEvents || !IsLoaded) return;
        _masterVolumePercent = Math.Clamp(Math.Round(e.NewValue), 0.0, 100.0);
        if (_masterVolumePercent > 0.5)
        {
            _lastNonZeroMasterVolume = _masterVolumePercent;
            if (_masterMuted)
                _masterMuted = false;
        }
        MpvHost.SetMasterVolume(_masterVolumePercent);
        MpvHost.SetMasterMuted(_masterMuted);
        UpdateMasterVolumeVisuals();
        ScheduleVolumePreferencesSave();
    }

    private void MasterVolumeSlider_DragEnd(object sender, MouseButtonEventArgs e)
    {
        FlushPendingVolumePreferences();
    }

    private void MasterMute_Click(object sender, RoutedEventArgs e)
    {
        bool effectivelyMuted = _masterMuted || _masterVolumePercent <= 0.5;
        if (effectivelyMuted)
        {
            _masterMuted = false;
            if (_masterVolumePercent <= 0.5)
            {
                _masterVolumePercent = Math.Clamp(_lastNonZeroMasterVolume, 5.0, 100.0);
                _suppressVolumeEvents = true;
                MasterVolumeSlider.Value = _masterVolumePercent;
                _suppressVolumeEvents = false;
            }
        }
        else
        {
            _masterMuted = true;
        }

        MpvHost.SetMasterVolume(_masterVolumePercent);
        MpvHost.SetMasterMuted(_masterMuted);
        UpdateMasterVolumeVisuals();
        _volumePrefsDirty = true;
        FlushPendingVolumePreferences();
    }

    private void RevealOriginal_Click(object sender, RoutedEventArgs e)
    {
        if (_currentEntry != null)
            FileManagerHelper.RevealFile(_currentEntry.FilePath);
    }

    private async void CreateClip_Click(object sender, RoutedEventArgs e)
    {
        await RunTrimExportAsync(customOutputPath: null, isLibraryClip: true);
    }

    private async void ExportMp4_Click(object sender, RoutedEventArgs e)
    {
        if (_currentEntry == null) return;
        var dlg = new SaveFileDialog
        {
            Title = "Export Trimmed MP4",
            Filter = "MP4 Video (*.mp4)|*.mp4",
            DefaultExt = ".mp4",
            AddExtension = true,
            FileName = ViewerTrimMath.BuildDefaultExportFileName(_currentEntry.GameName, _trimInSecs, _trimOutSecs),
        };
        if (dlg.ShowDialog(Window.GetWindow(this)) != true || string.IsNullOrWhiteSpace(dlg.FileName))
            return;

        await RunTrimExportAsync(customOutputPath: dlg.FileName, isLibraryClip: false);
    }

    private async Task RunTrimExportAsync(string? customOutputPath, bool isLibraryClip)
    {
        if (_client == null || _currentEntry == null || _isExporting) return;
        try
        {
            _isExporting = true;
            SetExportButtonsEnabled(false);
            ExportProgressBar.Value = 0;
            ExportProgressBar.Visibility = Visibility.Visible;
            SetExportStatus(isLibraryClip ? "Creating clip..." : "Starting MP4 export...");

            var gains = BuildFullStreamGainsArray();
            var startRes = await _client.ExportTrimmedClipAsync(
                _currentEntry.FilePath,
                _currentEntry.GameName,
                _trimInSecs,
                _trimOutSecs,
                gains,
                outputPath: customOutputPath);
            ulong jobId = startRes.GetProperty("job_id").GetUInt64();
            string outPath = startRes.GetProperty("output_path").GetString() ?? "";

            while (true)
            {
                await Task.Delay(150);
                var st = await _client.GetExportStatusAsync();
                if (st.JobId != jobId) break;
                ExportProgressBar.Value = st.Percent;
                if (st.Active)
                {
                    SetExportStatus(isLibraryClip
                        ? $"Creating clip ({st.Percent:F0}%)..."
                        : $"Exporting MP4 ({st.Percent:F0}%)...");
                }
                else
                {
                    if (string.IsNullOrEmpty(st.Error))
                    {
                        SetExportStatus(isLibraryClip
                            ? "Clip saved to Library"
                            : $"Exported: {Path.GetFileName(outPath)}");
                        ClipExported?.Invoke();
                    }
                    else
                    {
                        SetExportStatus($"{(isLibraryClip ? "Clip" : "Export")} failed: {st.Error}");
                    }
                    break;
                }
            }
        }
        catch (Exception ex)
        {
            SetExportStatus($"{(isLibraryClip ? "Clip" : "Export")} failed: {ex.Message}");
        }
        finally
        {
            _isExporting = false;
            SetExportButtonsEnabled(_currentEntry != null);
        }
    }
}
