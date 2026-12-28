using System.Collections.ObjectModel;
using System.ComponentModel;
using System.IO;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Threading;
using GameRecorder.App.Models;
using GameRecorder.App.Services;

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
    private bool _suppressScrubSeek;
    private bool _suppressVolumeEvents;
    private bool _previewTrimRange;
    private int _totalAudioStreamCount;
    private bool _track0IsFullMix;
    private double _masterVolumePercent = 100.0;
    private double _lastNonZeroMasterVolume = 100.0;
    private bool _masterMuted;
    private bool _volumePrefsDirty;

    public event Action? ClipExported;

    public ViewerView()
    {
        InitializeComponent();
        TracksList.ItemsSource = _trackControls;

        _playbackTimer = new DispatcherTimer { Interval = TimeSpan.FromMilliseconds(50) };
        _playbackTimer.Tick += PlaybackTimer_Tick;

        _volumeSaveTimer = new DispatcherTimer { Interval = TimeSpan.FromMilliseconds(250) };
        _volumeSaveTimer.Tick += (_, _) =>
        {
            _volumeSaveTimer.Stop();
            FlushPendingVolumePreferences();
        };

        LoadSavedPlayerVolume();
        SizeChanged += (_, _) => UpdateTrimHighlightVisual();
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
            ExportMp4Btn.IsEnabled = false;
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
        TimecodeText.Text = $"{FormatTimeCompact(0)} / {FormatTimeCompact(_durationSecs)}";

        if (!MpvHost.IsReady && !string.IsNullOrEmpty(MpvHost.InitError))
        {
            OverlayPromptText.Text = MpvHost.InitError;
            ViewerEmptyOverlay.Visibility = Visibility.Visible;
        }
        else
        {
            ViewerEmptyOverlay.Visibility = Visibility.Collapsed;
            MpvHost.LoadFile(entry.FilePath);
            // Allow mpv brief init before applying multi-track lavfi-complex mix.
            await Task.Delay(180);
            ApplyCurrentAudioMixToMpv();
            _playbackTimer.Start();
        }

        ExportMp4Btn.IsEnabled = true;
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

        if (!_draggingScrubber)
        {
            _suppressScrubSeek = true;
            ScrubSlider.Value = pos;
            _suppressScrubSeek = false;
        }

        TimecodeText.Text = $"{FormatTimeCompact(pos)} / {FormatTimeCompact(_durationSecs)}";
        PlayPauseBtn.Content = MpvHost.IsPaused ? "Play" : "Pause";
    }

    private void UpdateTrimLabels()
    {
        _trimInSecs = Math.Clamp(_trimInSecs, 0, Math.Max(0, _durationSecs - 0.05));
        _trimOutSecs = Math.Clamp(_trimOutSecs, _trimInSecs + 0.05, Math.Max(0.05, _durationSecs));

        bool isTrimmed = _trimInSecs > 0.02 || (_durationSecs - _trimOutSecs) > 0.02;
        TrimRangeText.Text = isTrimmed
            ? $"[{FormatTimeCompact(_trimInSecs)}–{FormatTimeCompact(_trimOutSecs)}]"
            : "";
        TrimRangeText.ToolTip = $"Trim length: {FormatTimeCompact(_trimOutSecs - _trimInSecs)}";
        UpdateTrimHighlightVisual();
    }

    private void UpdateTrimHighlightVisual()
    {
        if (TrimHighlightCanvas == null || TrimHighlightBar == null || _durationSecs <= 0) return;
        double totalW = TrimHighlightCanvas.ActualWidth;
        if (totalW <= 1) return;
        double x1 = Math.Clamp((_trimInSecs / _durationSecs) * totalW, 0, totalW);
        double x2 = Math.Clamp((_trimOutSecs / _durationSecs) * totalW, x1, totalW);
        Canvas.SetLeft(TrimHighlightBar, x1);
        TrimHighlightBar.Width = Math.Max(2, x2 - x1);
        if (TrimInMarker != null)
            Canvas.SetLeft(TrimInMarker, Math.Clamp(x1 - 1, 0, Math.Max(0, totalW - 2)));
        if (TrimOutMarker != null)
            Canvas.SetLeft(TrimOutMarker, Math.Clamp(x2 - 1, 0, Math.Max(0, totalW - 2)));
    }

    private static string FormatTimeCompact(double secs)
    {
        var ts = TimeSpan.FromSeconds(Math.Max(0, secs));
        int tenths = ts.Milliseconds / 100;
        return ts.TotalHours >= 1
            ? $"{(int)ts.TotalHours}:{ts.Minutes:D2}:{ts.Seconds:D2}.{tenths}"
            : $"{ts.Minutes:D2}:{ts.Seconds:D2}.{tenths}";
    }

    private void SetExportStatus(string message)
    {
        ExportStatusText.Text = message;
        ExportStatusText.Visibility = string.IsNullOrWhiteSpace(message) ? Visibility.Collapsed : Visibility.Visible;
    }

    private void ScrubSlider_DragStart(object sender, System.Windows.Input.MouseButtonEventArgs e) => _draggingScrubber = true;

    private void ScrubSlider_DragEnd(object sender, System.Windows.Input.MouseButtonEventArgs e)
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

    private void PlayPause_Click(object sender, RoutedEventArgs e)
    {
        if (!MpvHost.IsReady) return;
        _previewTrimRange = false;
        MpvHost.SetPaused(!MpvHost.IsPaused);
    }

    private void StepBack_Click(object sender, RoutedEventArgs e) => MpvHost.FrameStepBackward();
    private void StepForward_Click(object sender, RoutedEventArgs e) => MpvHost.FrameStepForward();

    private void SetIn_Click(object sender, RoutedEventArgs e)
    {
        _trimInSecs = MpvHost.IsReady ? MpvHost.TimePos : ScrubSlider.Value;
        if (_trimInSecs >= _trimOutSecs - 0.05) _trimOutSecs = Math.Min(_durationSecs, _trimInSecs + 0.5);
        UpdateTrimLabels();
    }

    private void SetOut_Click(object sender, RoutedEventArgs e)
    {
        _trimOutSecs = MpvHost.IsReady ? MpvHost.TimePos : ScrubSlider.Value;
        if (_trimOutSecs <= _trimInSecs + 0.05) _trimInSecs = Math.Max(0, _trimOutSecs - 0.5);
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

    private void MasterVolumeSlider_DragEnd(object sender, System.Windows.Input.MouseButtonEventArgs e)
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

    private async void ExportMp4_Click(object sender, RoutedEventArgs e)
    {
        if (_client == null || _currentEntry == null) return;
        try
        {
            ExportMp4Btn.IsEnabled = false;
            ExportProgressBar.Value = 0;
            ExportProgressBar.Visibility = Visibility.Visible;
            SetExportStatus("Starting MP4 export...");

            var gains = BuildFullStreamGainsArray();
            var startRes = await _client.ExportTrimmedClipAsync(
                _currentEntry.FilePath,
                _currentEntry.GameName,
                _trimInSecs,
                _trimOutSecs,
                gains);
            ulong jobId = startRes.GetProperty("job_id").GetUInt64();
            string outPath = startRes.GetProperty("output_path").GetString() ?? "";

            while (true)
            {
                await Task.Delay(150);
                var st = await _client.GetExportStatusAsync();
                if (st.JobId != jobId) break;
                ExportProgressBar.Value = st.Percent;
                SetExportStatus(st.Active
                    ? $"Exporting MP4 ({st.Percent:F0}%)..."
                    : string.IsNullOrEmpty(st.Error)
                        ? $"Exported: {Path.GetFileName(outPath)}"
                        : $"Export failed: {st.Error}");
                if (!st.Active)
                {
                    if (string.IsNullOrEmpty(st.Error))
                        ClipExported?.Invoke();
                    break;
                }
            }
        }
        catch (Exception ex)
        {
            SetExportStatus($"Export failed: {ex.Message}");
        }
        finally
        {
            ExportMp4Btn.IsEnabled = _currentEntry != null;
        }
    }
}
