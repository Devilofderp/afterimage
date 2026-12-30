using System.Collections.Concurrent;
using System.ComponentModel;
using System.IO;
using System.Runtime.CompilerServices;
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
    private readonly GameArtworkService _artwork = GameArtworkService.Shared;
    private readonly ConcurrentDictionary<string, (long Ticks, ImageSource Image)> _bitmapCache = new(StringComparer.OrdinalIgnoreCase);
    private EngineClient? _client;
    private List<RecordingEntryDto> _allEntries = new();
    private List<RecordingCardVm> _visibleCards = new();
    private string _outputFolder = "";
    private bool _suppressFilterEvents;
    private int _renderGeneration;

    public event Action<RecordingEntryDto>? OpenInViewerRequested;

    public sealed class RecordingCardVm : INotifyPropertyChanged
    {
        private ImageSource? _thumbnailImage;

        public required RecordingEntryDto Entry { get; init; }
        public string DisplayGameName => RecordingOrdering.NormalizeGameName(Entry.GameName);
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

        public event PropertyChangedEventHandler? PropertyChanged;

        private void OnPropertyChanged([CallerMemberName] string? name = null) =>
            PropertyChanged?.Invoke(this, new PropertyChangedEventArgs(name));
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
            .Select(e => RecordingOrdering.NormalizeGameName(e.GameName))
            .Distinct(StringComparer.OrdinalIgnoreCase)
            .OrderBy(n => n, StringComparer.OrdinalIgnoreCase)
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

        var sorted = RecordingOrdering.FilterAndSortNewestFirst(
            _allEntries,
            sessionsOnly: sessionsOnly,
            clipsOnly: clipsOnly,
            selectedGame: selectedGame,
            searchQuery: query);

        var clipBrush = (Brush)FindResource("CrimsonBrush");
        var sessBrush = new SolidColorBrush(Color.FromRgb(45, 56, 78));
        int gen = Interlocked.Increment(ref _renderGeneration);

        var gamesToResolve = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        var cards = new List<RecordingCardVm>(sorted.Count);

        foreach (var e in sorted)
        {
            ImageSource? img = null;
            if (GameArtworkService.ShouldUseGameCoverArtwork(e))
            {
                var cachedCover = _artwork.TryGetCachedArtworkPath(e.GameName);
                if (cachedCover != null)
                {
                    img = LoadBitmapCached(cachedCover, decodePixelWidth: 504);
                }
                else
                {
                    gamesToResolve.Add(e.GameName);
                }
            }

            // Clips always use their midpoint video-frame thumbnail; Sessions fall back to video-frame thumbnail until/unless cover resolves.
            img ??= LoadBitmapCached(e.ValidThumbnailPath, decodePixelWidth: 320);

            cards.Add(new RecordingCardVm
            {
                Entry = e,
                ThumbnailImage = img,
                KindBadgeBrush = e.IsClip ? clipBrush : sessBrush,
                PinnedVisibility = e.Pinned ? Visibility.Visible : Visibility.Collapsed,
            });
        }

        _visibleCards = cards;
        RecordingsList.ItemsSource = cards;
        EmptyStateCard.Visibility = cards.Count == 0 ? Visibility.Visible : Visibility.Collapsed;
        CountSummaryText.Text = $"{cards.Count} item{(cards.Count == 1 ? "" : "s")}";

        if (gamesToResolve.Count > 0)
        {
            _ = ResolveSessionCoversInBackgroundAsync(gamesToResolve, gen);
        }
    }

    private async Task ResolveSessionCoversInBackgroundAsync(HashSet<string> gameNames, int expectedGeneration)
    {
        var tasks = gameNames.Select(async gameName =>
        {
            var artPath = await _artwork.ResolveArtworkAsync(gameName).ConfigureAwait(false);
            if (artPath == null || Volatile.Read(ref _renderGeneration) != expectedGeneration)
                return;

            var bmp = LoadBitmapCached(artPath, decodePixelWidth: 504);
            if (bmp == null)
                return;

            var targetNorm = GameArtworkService.NormalizeTitle(gameName);
            await Dispatcher.InvokeAsync(() =>
            {
                if (Volatile.Read(ref _renderGeneration) != expectedGeneration)
                    return;

                foreach (var card in _visibleCards)
                {
                    if (GameArtworkService.ShouldUseGameCoverArtwork(card.Entry) &&
                        string.Equals(GameArtworkService.NormalizeTitle(card.Entry.GameName), targetNorm, StringComparison.OrdinalIgnoreCase))
                    {
                        card.ThumbnailImage = bmp;
                    }
                }
            });
        });

        await Task.WhenAll(tasks).ConfigureAwait(false);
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
