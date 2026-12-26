using System.Diagnostics;
using System.IO;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;
using System.Windows.Media;
using System.Windows.Media.Imaging;
using GameRecorder.App.Models;
using GameRecorder.App.Services;

namespace GameRecorder.App.Views;

public partial class LibraryView : UserControl
{
    private EngineClient? _client;
    private List<RecordingEntryDto> _allEntries = new();
    private string _outputFolder = "";
    private bool _suppressFilterEvents;

    public event Action<RecordingEntryDto>? OpenInViewerRequested;

    public sealed class RecordingCardVm
    {
        public required RecordingEntryDto Entry { get; init; }
        public ImageSource? ThumbnailImage { get; init; }
        public Brush KindBadgeBrush { get; init; } = Brushes.Crimson;
        public Visibility PinnedVisibility { get; init; } = Visibility.Collapsed;
        public string PinButtonText => Entry.Pinned ? "Unpin" : "Pin";
    }

    public sealed class GameGroupVm
    {
        public string GameName { get; init; } = "";
        public List<RecordingCardVm> Items { get; init; } = new();
        public string CountBadge => $"{Items.Count} item{(Items.Count == 1 ? "" : "s")}";
    }

    public LibraryView()
    {
        InitializeComponent();
        GameFilterCombo.ItemsSource = new[] { "All Games" };
        GameFilterCombo.SelectedIndex = 0;
    }

    public void AttachClient(EngineClient client)
    {
        _client = client;
    }

    public void SetOutputFolder(string folder)
    {
        _outputFolder = folder;
    }

    public async Task RefreshAsync(bool scanDisk = true)
    {
        if (_client == null) return;
        try
        {
            _allEntries = await _client.ListRecordingsAsync(null, scanDisk);
            UpdateGameFilterList();
            ApplyFilters();
        }
        catch
        {
            // Engine may still be warming up.
        }
    }

    private void UpdateGameFilterList()
    {
        _suppressFilterEvents = true;
        var prev = GameFilterCombo.SelectedItem as string ?? "All Games";
        var games = _allEntries
            .Select(e => e.GameName)
            .Distinct(StringComparer.OrdinalIgnoreCase)
            .OrderBy(n => n)
            .ToList();
        games.Insert(0, "All Games");
        GameFilterCombo.ItemsSource = games;
        GameFilterCombo.SelectedItem = games.Contains(prev) ? prev : "All Games";
        _suppressFilterEvents = false;
    }

    private void ApplyFilters()
    {
        var query = (SearchBox.Text ?? "").Trim();
        var selectedGame = GameFilterCombo.SelectedItem as string ?? "All Games";
        bool clipsOnly = FilterClips.IsChecked == true;
        bool sessionsOnly = FilterSessions.IsChecked == true;

        var filtered = _allEntries.Where(e =>
        {
            if (clipsOnly && !e.IsClip) return false;
            if (sessionsOnly && e.IsClip) return false;
            if (!string.Equals(selectedGame, "All Games", StringComparison.OrdinalIgnoreCase) &&
                !string.Equals(e.GameName, selectedGame, StringComparison.OrdinalIgnoreCase))
                return false;
            if (!string.IsNullOrEmpty(query))
            {
                return e.GameName.Contains(query, StringComparison.OrdinalIgnoreCase)
                    || e.FileName.Contains(query, StringComparison.OrdinalIgnoreCase);
            }
            return true;
        }).ToList();

        var clipBrush = (Brush)FindResource("CrimsonBrush");
        var sessBrush = new SolidColorBrush(Color.FromRgb(45, 56, 78));

        var groups = filtered
            .GroupBy(e => string.IsNullOrWhiteSpace(e.GameName) ? "Desktop" : e.GameName, StringComparer.OrdinalIgnoreCase)
            .OrderByDescending(g => g.Max(x => x.StartedAt))
            .Select(g => new GameGroupVm
            {
                GameName = g.Key,
                Items = g.Select(e => new RecordingCardVm
                {
                    Entry = e,
                    ThumbnailImage = LoadBitmapSafe(e.ValidThumbnailPath),
                    KindBadgeBrush = e.IsClip ? clipBrush : sessBrush,
                    PinnedVisibility = e.Pinned ? Visibility.Visible : Visibility.Collapsed,
                }).ToList(),
            })
            .ToList();

        GroupsList.ItemsSource = groups;
        EmptyStateCard.Visibility = groups.Count == 0 ? Visibility.Visible : Visibility.Collapsed;
        int clipCount = filtered.Count(e => e.IsClip);
        int sessCount = filtered.Count - clipCount;
        CountSummaryText.Text = $"{filtered.Count} total ({clipCount} clips, {sessCount} sessions)";
    }

    private static ImageSource? LoadBitmapSafe(string? path)
    {
        if (string.IsNullOrWhiteSpace(path) || !File.Exists(path)) return null;
        try
        {
            var bmp = new BitmapImage();
            bmp.BeginInit();
            bmp.CacheOption = BitmapCacheOption.OnLoad;
            bmp.UriSource = new Uri(path, UriKind.Absolute);
            bmp.EndInit();
            bmp.Freeze();
            return bmp;
        }
        catch
        {
            return null;
        }
    }

    private void SearchBox_TextChanged(object sender, TextChangedEventArgs e)
    {
        if (!_suppressFilterEvents && IsLoaded) ApplyFilters();
    }

    private void Filter_Changed(object sender, RoutedEventArgs e)
    {
        if (!_suppressFilterEvents && IsLoaded) ApplyFilters();
    }

    private void GameFilterCombo_SelectionChanged(object sender, SelectionChangedEventArgs e)
    {
        if (!_suppressFilterEvents && IsLoaded) ApplyFilters();
    }

    private async void Refresh_Click(object sender, RoutedEventArgs e) => await RefreshAsync(true);

    private void OpenFolder_Click(object sender, RoutedEventArgs e)
    {
        if (!string.IsNullOrWhiteSpace(_outputFolder) && Directory.Exists(_outputFolder))
        {
            Process.Start(new ProcessStartInfo("explorer.exe", $"\"{_outputFolder}\"") { UseShellExecute = true });
        }
    }

    private void Card_OpenViewer(object sender, MouseButtonEventArgs e)
    {
        if (sender is FrameworkElement fe && fe.DataContext is RecordingCardVm vm)
        {
            OpenInViewerRequested?.Invoke(vm.Entry);
        }
    }

    private void PlayTrim_Click(object sender, RoutedEventArgs e)
    {
        if (sender is Button btn && btn.Tag is RecordingEntryDto entry)
        {
            OpenInViewerRequested?.Invoke(entry);
        }
    }

    private async void Pin_Click(object sender, RoutedEventArgs e)
    {
        if (_client == null || sender is not Button btn || btn.Tag is not RecordingEntryDto entry) return;
        try
        {
            await _client.TogglePinRecordingAsync(entry.Id, !entry.Pinned);
            await RefreshAsync(false);
        }
        catch (Exception ex)
        {
            MessageBox.Show(ex.Message, "Pin Error", MessageBoxButton.OK, MessageBoxImage.Warning);
        }
    }

    private void RevealFile_Click(object sender, RoutedEventArgs e)
    {
        if (sender is Button btn && btn.Tag is RecordingEntryDto entry && File.Exists(entry.FilePath))
        {
            Process.Start(new ProcessStartInfo("explorer.exe", $"/select,\"{entry.FilePath}\"") { UseShellExecute = true });
        }
    }

    private async void Delete_Click(object sender, RoutedEventArgs e)
    {
        if (_client == null || sender is not Button btn || btn.Tag is not RecordingEntryDto entry) return;
        var res = MessageBox.Show(
            $"Delete '{entry.FileName}' from disk?\nThis cannot be undone.",
            "Delete Recording",
            MessageBoxButton.YesNo,
            MessageBoxImage.Warning);
        if (res != MessageBoxResult.Yes) return;

        try
        {
            await _client.DeleteRecordingAsync(entry.Id, true);
            await RefreshAsync(false);
        }
        catch (Exception ex)
        {
            MessageBox.Show(ex.Message, "Delete Failed", MessageBoxButton.OK, MessageBoxImage.Error);
        }
    }
}
