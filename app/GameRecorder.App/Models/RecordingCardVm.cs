using System.ComponentModel;
using System.IO;
using System.Runtime.CompilerServices;
using System.Windows;
using System.Windows.Media;
using GameRecorder.App.Services;

namespace GameRecorder.App.Models;

public sealed class RecordingCardVm : INotifyPropertyChanged
{
    private ImageSource? _thumbnailImage;
    private string _displayGameName = "Desktop";
    private string? _activeFilePath;
    private bool _isFinalizing;
    private bool _isAnimationActive;
    private double _liveElapsedSecs;
    private string _liveElapsedText = "00:00";
    private string _liveResolutionText = "";
    private string _liveSubtitleText = "Live capture";

    public required RecordingEntryDto Entry { get; init; }
    public bool IsLiveRecording { get; init; }

    public string DisplayGameName
    {
        get => _displayGameName;
        private set
        {
            if (!string.Equals(_displayGameName, value, StringComparison.Ordinal))
            {
                _displayGameName = value;
                OnPropertyChanged();
                OnPropertyChanged(nameof(LiveAutomationName));
            }
        }
    }

    public ImageSource? ThumbnailImage
    {
        get => _thumbnailImage;
        set
        {
            if (!ReferenceEquals(_thumbnailImage, value))
            {
                _thumbnailImage = value;
                OnPropertyChanged();
            }
        }
    }

    public Brush KindBadgeBrush { get; init; } = Brushes.Crimson;
    public Visibility PinnedVisibility { get; init; } = Visibility.Collapsed;
    public string PinButtonText => Entry.Pinned ? "Unpin" : "Pin";

    public string? ActiveFilePath
    {
        get => _activeFilePath;
        private set
        {
            if (!string.Equals(_activeFilePath, value, StringComparison.Ordinal))
            {
                _activeFilePath = value;
                OnPropertyChanged();
            }
        }
    }

    public bool IsFinalizing
    {
        get => _isFinalizing;
        private set
        {
            if (_isFinalizing != value)
            {
                _isFinalizing = value;
                OnPropertyChanged();
                OnPropertyChanged(nameof(LiveBadgeText));
                OnPropertyChanged(nameof(LiveCenterLabel));
                OnPropertyChanged(nameof(LiveStatusText));
                OnPropertyChanged(nameof(LiveFooterText));
                OnPropertyChanged(nameof(LiveAutomationStatus));
            }
        }
    }

    public bool IsAnimationActive
    {
        get => _isAnimationActive;
        set
        {
            bool effective = IsLiveRecording && value;
            if (_isAnimationActive != effective)
            {
                _isAnimationActive = effective;
                OnPropertyChanged();
                OnPropertyChanged(nameof(LiveAutomationStatus));
            }
        }
    }

    public double LiveElapsedSecs
    {
        get => _liveElapsedSecs;
        private set
        {
            if (Math.Abs(_liveElapsedSecs - value) > 0.01)
            {
                _liveElapsedSecs = value;
                OnPropertyChanged();
            }
        }
    }

    public string LiveElapsedText
    {
        get => _liveElapsedText;
        private set
        {
            if (!string.Equals(_liveElapsedText, value, StringComparison.Ordinal))
            {
                _liveElapsedText = value;
                OnPropertyChanged();
            }
        }
    }

    public string LiveResolutionText
    {
        get => _liveResolutionText;
        private set
        {
            if (!string.Equals(_liveResolutionText, value, StringComparison.Ordinal))
            {
                _liveResolutionText = value;
                OnPropertyChanged();
            }
        }
    }

    public string LiveSubtitleText
    {
        get => _liveSubtitleText;
        private set
        {
            if (!string.Equals(_liveSubtitleText, value, StringComparison.Ordinal))
            {
                _liveSubtitleText = value;
                OnPropertyChanged();
            }
        }
    }

    public string LiveBadgeText => _isFinalizing ? "FINALIZING" : "RECORDING";
    public string LiveCenterLabel => _isFinalizing ? "Finalizing..." : "Recording...";
    public string LiveStatusText => _isFinalizing ? "Finalizing..." : "Recording now";
    public string LiveFooterText => _isFinalizing ? "Saving to library..." : "Live capture in progress";
    public string LiveAutomationName => $"Live Recording - {DisplayGameName}";
    public string LiveAutomationStatus =>
        $"state={(_isFinalizing ? "finalizing" : "recording")};anim={(_isAnimationActive ? "on" : "off")}";

    public static RecordingCardVm CreateStandard(
        RecordingEntryDto entry,
        ImageSource? thumbnailImage,
        Brush kindBadgeBrush)
    {
        return new RecordingCardVm
        {
            Entry = entry,
            IsLiveRecording = false,
            _displayGameName = RecordingOrdering.NormalizeGameName(entry.GameName),
            _thumbnailImage = thumbnailImage,
            KindBadgeBrush = kindBadgeBrush,
            PinnedVisibility = entry.Pinned ? Visibility.Visible : Visibility.Collapsed,
        };
    }

    public static RecordingCardVm CreateLive(EngineStatusDto status, bool isAnimationActive)
    {
        var vm = new RecordingCardVm
        {
            Entry = new RecordingEntryDto
            {
                Id = -1,
                Kind = "session",
                GameName = RecordingOrdering.NormalizeGameName(status.ActiveGameName),
                FilePath = status.ActiveFilePath ?? string.Empty,
                Width = status.Width,
                Height = status.Height,
                Fps = status.Fps,
            },
            IsLiveRecording = true,
            KindBadgeBrush = Brushes.Crimson,
            PinnedVisibility = Visibility.Collapsed,
        };
        vm.UpdateFromLiveStatus(status);
        vm.IsAnimationActive = isAnimationActive;
        return vm;
    }

    public void UpdateFromLiveStatus(EngineStatusDto status)
    {
        if (!IsLiveRecording) return;

        IsFinalizing = false;
        DisplayGameName = RecordingOrdering.NormalizeGameName(status.ActiveGameName);
        ActiveFilePath = string.IsNullOrWhiteSpace(status.ActiveFilePath) ? null : status.ActiveFilePath;
        LiveElapsedSecs = Math.Max(0, status.ElapsedSecs);
        LiveElapsedText = FormatElapsed(LiveElapsedSecs);

        var resText = status.Width > 0 && status.Height > 0
            ? $"{status.Width}x{status.Height} {status.Fps}fps"
            : $"{status.Fps}fps";
        LiveResolutionText = resText;

        var fileName = !string.IsNullOrWhiteSpace(ActiveFilePath)
            ? Path.GetFileName(ActiveFilePath)
            : string.Empty;
        LiveSubtitleText = !string.IsNullOrWhiteSpace(fileName) ? fileName : "Live capture";
    }

    public void MarkFinalizing()
    {
        if (!IsLiveRecording) return;
        IsFinalizing = true;
    }

    public bool MatchesStandardEntry(RecordingEntryDto other)
    {
        if (IsLiveRecording) return false;
        return Entry.Id == other.Id
            && RecordingOrdering.PathsEqual(Entry.FilePath, other.FilePath)
            && Entry.Pinned == other.Pinned
            && Math.Abs(Entry.DurationSecs - other.DurationSecs) < 0.05
            && Entry.FileSizeBytes == other.FileSizeBytes
            && string.Equals(Entry.GameName, other.GameName, StringComparison.Ordinal)
            && string.Equals(Entry.ThumbnailPath, other.ThumbnailPath, StringComparison.OrdinalIgnoreCase);
    }

    public static string FormatElapsed(double secs)
    {
        var ts = TimeSpan.FromSeconds(Math.Max(0, secs));
        return ts.TotalHours >= 1 ? ts.ToString(@"hh\:mm\:ss") : ts.ToString(@"mm\:ss");
    }

    public event PropertyChangedEventHandler? PropertyChanged;

    private void OnPropertyChanged([CallerMemberName] string? name = null) =>
        PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(name));
}
