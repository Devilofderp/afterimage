using System.Collections.Concurrent;
using System.IO;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;
using System.Windows.Media;
using System.Windows.Media.Imaging;
using GameRecorder.App.Models;
using GameRecorder.App.Services;

namespace GameRecorder.App.Views;

public sealed class RecordingCardTemplateSelector : DataTemplateSelector
{
    public DataTemplate? StandardTemplate { get; set; }
    public DataTemplate? LiveTemplate { get; set; }

    public override DataTemplate? SelectTemplate(object item, DependencyObject container)
    {
        if (item is RecordingCardVm vm && vm.IsLiveRecording)
            return LiveTemplate ?? StandardTemplate;
        return StandardTemplate;
    }
}

public partial class LibraryView : UserControl
{
    private readonly GameArtworkService _artwork = GameArtworkService.Shared;
    private readonly ConcurrentDictionary<string, (long Ticks, ImageSource Image)> _bitmapCache = new(StringComparer.OrdinalIgnoreCase);
    private readonly LibraryLiveSlotCoordinator _coordinator;
    private EngineClient? _client;
    private string _outputFolder = "";
    private bool _suppressFilterEvents;
    private List<string> _lastGameFilterOptions = new() { "All Games" };

    public event Action<RecordingEntryDto>? OpenInViewerRequested;

    public LibraryView()
    {
        InitializeComponent();

        var clipBrush = TryFindResource("CrimsonBrush") as Brush ?? Brushes.Crimson;
        var sessBrush = new SolidColorBrush(Color.FromRgb(45, 56, 78));
        sessBrush.Freeze();

        _coordinator = new LibraryLiveSlotCoordinator(
            fetchRecordingsAsync: FetchRecordingsCoreAsync,
            tryGetCachedArtworkPath: game => _artwork.TryGetCachedArtworkPath(game),
            resolveArtworkAsync: game => _artwork.ResolveArtworkAsync(game),
            loadBitmap: LoadBitmapCached,
            runOnUiThread: RunOnUiThread,
            clipBadgeBrush: clipBrush,
            sessionBadgeBrush: sessBrush);
        _coordinator.StateChanged += OnCoordinatorStateChanged;

        RecordingsList.ItemsSource = _coordinator.VisibleCards;
        GameFilterCombo.ItemsSource = _lastGameFilterOptions;
        GameFilterCombo.SelectedIndex = 0;
        Unloaded += (_, _) => _coordinator.CancelPendingWork();
    }

    public void AttachClient(EngineClient client)
    {
        _client = client;
    }

    public void SetOutputFolder(string folder)
    {
        _outputFolder = folder;
    }

    public void UpdateLiveRecordingStatus(EngineStatusDto status)
    {
        _coordinator.UpdateLiveRecordingStatus(status);
    }

    public void SetWindowFocused(bool isFocused)
    {
        _coordinator.SetWindowFocused(isFocused);
    }

    public void SetWindowFocusState(bool isWindowFocused, bool isMinimized, bool isLibraryVisible)
    {
        _coordinator.SetFocusState(isWindowFocused, isMinimized, isLibraryVisible);
    }

    public async Task RefreshAsync(bool scanDisk = true)
    {
        if (_client == null) return;
        try
        {
            var entries = await _client.ListRecordingsAsync(null, scanDisk);
            _coordinator.SetEntries(entries);
        }
        catch
        {
            // Engine may still be warming up.
        }
    }

    private Task<List<RecordingEntryDto>> FetchRecordingsCoreAsync(bool scanDisk, CancellationToken ct)
    {
        if (_client == null)
            return Task.FromResult(new List<RecordingEntryDto>());
        return _client.ListRecordingsAsync(null, scanDisk, ct);
    }

    private void RunOnUiThread(Action action)
    {
        if (Dispatcher.CheckAccess())
            action();
        else
            _ = Dispatcher.InvokeAsync(action);
    }

    private void OnCoordinatorStateChanged()
    {
        UpdateGameFilterListIfNeeded();
        EmptyStateCard.Visibility = _coordinator.IsEmpty ? Visibility.Visible : Visibility.Collapsed;
        CountSummaryText.Text = _coordinator.CountSummary;
    }

    private void UpdateGameFilterListIfNeeded()
    {
        var games = _coordinator.GetAvailableGameFilterOptions();
        if (games.SequenceEqual(_lastGameFilterOptions, StringComparer.OrdinalIgnoreCase))
            return;

        _suppressFilterEvents = true;
        var prev = GameFilterCombo.SelectedItem as string ?? "All Games";
        _lastGameFilterOptions = games;
        GameFilterCombo.ItemsSource = games;
        GameFilterCombo.SelectedItem = games.Contains(prev, StringComparer.OrdinalIgnoreCase)
            ? games.First(g => string.Equals(g, prev, StringComparison.OrdinalIgnoreCase))
            : "All Games";
        _suppressFilterEvents = false;
    }

    private void ApplyFilters()
    {
        var query = (SearchBox.Text ?? "").Trim();
        var selectedGame = GameFilterCombo.SelectedItem as string ?? "All Games";
        bool clipsOnly = FilterClips.IsChecked == true;
        bool sessionsOnly = FilterSessions.IsChecked == true;

        _coordinator.SetFilters(
            sessionsOnly: sessionsOnly,
            clipsOnly: clipsOnly,
            selectedGame: selectedGame,
            searchQuery: query);
    }

    private ImageSource? LoadBitmapCached(string? path, int decodePixelWidth)
    {
        if (string.IsNullOrWhiteSpace(path) || !File.Exists(path)) return null;
        try
        {
            var ticks = File.GetLastWriteTimeUtc(path).Ticks;
            var cacheKey = $"{path}|{decodePixelWidth}";
            if (_bitmapCache.TryGetValue(cacheKey, out var cached) && cached.Ticks == ticks)
                return cached.Image;

            if (_bitmapCache.Count > 256)
                _bitmapCache.Clear();

            var bmp = new BitmapImage();
            bmp.BeginInit();
            bmp.CacheOption = BitmapCacheOption.OnLoad;
            bmp.DecodePixelWidth = decodePixelWidth;
            bmp.UriSource = new Uri(path, UriKind.Absolute);
            bmp.EndInit();
            bmp.Freeze();

            _bitmapCache[cacheKey] = (ticks, bmp);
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
        if (!string.IsNullOrWhiteSpace(_outputFolder))
        {
            FileManagerHelper.OpenFolder(_outputFolder);
        }
    }

    private void Card_OpenViewer(object sender, MouseButtonEventArgs e)
    {
        if (sender is FrameworkElement fe && fe.DataContext is RecordingCardVm vm && !vm.IsLiveRecording)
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
        if (sender is Button btn && btn.Tag is RecordingEntryDto entry)
        {
            FileManagerHelper.RevealFile(entry.FilePath);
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
