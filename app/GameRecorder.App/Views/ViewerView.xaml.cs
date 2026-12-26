using System.Windows.Controls;
using GameRecorder.App.Models;
using GameRecorder.App.Services;

namespace GameRecorder.App.Views;

public partial class ViewerView : UserControl
{
    private EngineClient? _client;

    public event Action? ClipExported;

    public ViewerView()
    {
        InitializeComponent();
    }

    public void AttachClient(EngineClient client) => _client = client;

    public Task LoadRecordingAsync(RecordingEntryDto entry)
    {
        ViewerTitleText.Text = entry.FileName;
        ViewerSubtitleText.Text = $"{entry.GameName} • {entry.ResolutionBadge} • {entry.TracksBadge} • {entry.FormattedDuration}";
        return Task.CompletedTask;
    }

    public void StopPlayback()
    {
    }
}
