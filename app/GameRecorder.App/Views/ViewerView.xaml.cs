using System.Collections.ObjectModel;
using System.ComponentModel;
using System.Diagnostics;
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
        public string MuteLabel => _isMuted ? "MUTED" : "ON";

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
    private double _durationSecs;
    private double _fps = 60.0;
    private double _trimInSecs;
    private double _trimOutSecs;
    private bool _draggingScrubber;
    private bool _suppressScrubSeek;
    private bool _previewTrimRange;
    private int _totalAudioStreamCount;

    public event Action? ClipExported;

    public ViewerView()
    {
        InitializeComponent();
        TracksList.ItemsSource = _trackControls;

        _playbackTimer = new DispatcherTimer { Interval = TimeSpan.FromMilliseconds(50) };
        _playbackTimer.Tick += PlaybackTimer_Tick;
        SizeChanged += (_, _) => UpdateTrimHighlightVisual();
    }

    public void AttachClient(EngineClient client) => _client = client;

    public async Task LoadRecordingAsync(RecordingEntryDto entry)
    {
        _currentEntry = entry;
        _previewTrimRange = false;
        ExportStatusText.Text = "";
        ExportProgressBar.Visibility = Visibility.Collapsed;

        ViewerTitleText.Text = entry.FileName;
        ViewerMetaText.Text = $"{entry.GameName} • {entry.ResolutionBadge} • {entry.TracksBadge}";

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

        if (count >= 5)
        {
            // For our 5-track recordings, Track 0 is Full Mix and Tracks 1..4 are isolated stems (Mic, Game, Voice, Desktop).
            // Expose the 4 isolated stems so toggling/adjusting each one gives exact independent control without doubling Track 1!
            string[] fallbackNames = { "Full Mix", "Microphone", "Game", "Voice", "Desktop / Music" };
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
                string title = i < titles.Count && !string.IsNullOrWhiteSpace(titles[i]) ? titles[i] : $"Audio Track {i + 1}";
                _trackControls.Add(new TrackMixerVm { StreamIndex = i, DisplayTitle = title, Volume = 1.0, IsMuted = false });
            }
        }
    }

    private float[] BuildFullStreamGainsArray()
    {
        if (_totalAudioStreamCount <= 0) return Array.Empty<float>();
        var gains = new float[_totalAudioStreamCount];
        // Unlisted tracks (e.g., Track 0 Full Mix when 5 tracks exist) remain 0.0 so stems never double.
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
        MpvHost.ApplyTrackMix(BuildFullStreamGainsArray());
    }

    public void StopPlayback()
    {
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

        TimecodeText.Text = $"{FormatTimecode(pos)} / {FormatTimecode(_durationSecs)}";
        PlayPauseBtn.Content = MpvHost.IsPaused ? "Play" : "Pause";
    }

    private void UpdateTrimLabels()
    {
        _trimInSecs = Math.Clamp(_trimInSecs, 0, Math.Max(0, _durationSecs - 0.05));
        _trimOutSecs = Math.Clamp(_trimOutSecs, _trimInSecs + 0.05, Math.Max(0.05, _durationSecs));
        TrimInText.Text = FormatTimecode(_trimInSecs);
        TrimOutText.Text = FormatTimecode(_trimOutSecs);
        TrimLengthText.Text = $"Trim: {FormatTimecode(_trimOutSecs - _trimInSecs)}";
        UpdateTrimHighlightVisual();
    }

    private void UpdateTrimHighlightVisual()
    {
        if (TrimHighlightCanvas == null || TrimHighlightBar == null || _durationSecs <= 0) return;
        double totalW = TrimHighlightCanvas.ActualWidth;
        if (totalW <= 1) return;
        double x1 = (_trimInSecs / _durationSecs) * totalW;
        double x2 = (_trimOutSecs / _durationSecs) * totalW;
        Canvas.SetLeft(TrimHighlightBar, x1);
        TrimHighlightBar.Width = Math.Max(4, x2 - x1);
    }

    private static string FormatTimecode(double secs)
    {
        var ts = TimeSpan.FromSeconds(Math.Max(0, secs));
        return ts.TotalHours >= 1
            ? $"{(int)ts.TotalHours:D2}:{ts.Minutes:D2}:{ts.Seconds:D2}.{ts.Milliseconds:D3}"
            : $"{ts.Minutes:D2}:{ts.Seconds:D2}.{ts.Milliseconds:D3}";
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

    private void NudgeInBack_Click(object sender, RoutedEventArgs e)
    {
        _trimInSecs = Math.Max(0, _trimInSecs - (1.0 / _fps));
        UpdateTrimLabels();
        MpvHost.SetPaused(true);
        MpvHost.SeekExact(_trimInSecs);
    }

    private void NudgeInFwd_Click(object sender, RoutedEventArgs e)
    {
        _trimInSecs = Math.Min(_trimOutSecs - 0.05, _trimInSecs + (1.0 / _fps));
        UpdateTrimLabels();
        MpvHost.SetPaused(true);
        MpvHost.SeekExact(_trimInSecs);
    }

    private void NudgeOutBack_Click(object sender, RoutedEventArgs e)
    {
        _trimOutSecs = Math.Max(_trimInSecs + 0.05, _trimOutSecs - (1.0 / _fps));
        UpdateTrimLabels();
        MpvHost.SetPaused(true);
        MpvHost.SeekExact(_trimOutSecs);
    }

    private void NudgeOutFwd_Click(object sender, RoutedEventArgs e)
    {
        _trimOutSecs = Math.Min(_durationSecs, _trimOutSecs + (1.0 / _fps));
        UpdateTrimLabels();
        MpvHost.SetPaused(true);
        MpvHost.SeekExact(_trimOutSecs);
    }

    private void PreviewTrim_Click(object sender, RoutedEventArgs e)
    {
        if (!MpvHost.IsReady) return;
        _previewTrimRange = true;
        MpvHost.SeekExact(_trimInSecs);
        MpvHost.SetPaused(false);
    }

    private void ResetTrim_Click(object sender, RoutedEventArgs e)
    {
        _trimInSecs = 0;
        _trimOutSecs = _durationSecs;
        UpdateTrimLabels();
    }

    private void TrackControl_Changed(object sender, RoutedEventArgs e) => ApplyCurrentAudioMixToMpv();

    private void TrackSlider_ValueChanged(object sender, RoutedPropertyChangedEventArgs<double> e) => ApplyCurrentAudioMixToMpv();

    private void RevealOriginal_Click(object sender, RoutedEventArgs e)
    {
        if (_currentEntry != null && File.Exists(_currentEntry.FilePath))
            Process.Start(new ProcessStartInfo("explorer.exe", $"/select,\"{_currentEntry.FilePath}\"") { UseShellExecute = true });
    }

    private async void ExportMp4_Click(object sender, RoutedEventArgs e)
    {
        if (_client == null || _currentEntry == null) return;
        try
        {
            ExportMp4Btn.IsEnabled = false;
            ExportProgressBar.Value = 0;
            ExportProgressBar.Visibility = Visibility.Visible;
            ExportStatusText.Text = "Starting frame-accurate MP4 export...";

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
                ExportStatusText.Text = st.Active
                    ? $"Exporting trimmed MP4 ({st.Percent:F0}%)..."
                    : string.IsNullOrEmpty(st.Error)
                        ? $"Exported cleanly: {Path.GetFileName(outPath)}"
                        : $"Export failed: {st.Error}";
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
            ExportStatusText.Text = $"Export failed: {ex.Message}";
        }
        finally
        {
            ExportMp4Btn.IsEnabled = _currentEntry != null;
        }
    }
}
