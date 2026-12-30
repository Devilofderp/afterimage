using System.Collections.ObjectModel;
using System.Windows.Media;
using GameRecorder.App.Models;

namespace GameRecorder.App.Services;

/// <summary>
/// Manages the Library grid's ObservableCollection, live recording slot at index 0,
/// focused-only animation gating, artwork pre-warming, and seamless finalization swap.
/// </summary>
public sealed class LibraryLiveSlotCoordinator
{
    private static readonly Brush DefaultClipBrush = CreateFrozenBrush(Color.FromRgb(220, 38, 38));
    private static readonly Brush DefaultSessionBrush = CreateFrozenBrush(Color.FromRgb(45, 56, 78));
    private static readonly TimeSpan[] DefaultThumbRetryDelays =
    {
        TimeSpan.FromMilliseconds(500),
        TimeSpan.FromMilliseconds(1200),
        TimeSpan.FromMilliseconds(2500),
    };

    private readonly Func<bool, CancellationToken, Task<List<RecordingEntryDto>>> _fetchRecordingsAsync;
    private readonly Func<string, string?> _tryGetCachedArtworkPath;
    private readonly Func<string, Task<string?>> _resolveArtworkAsync;
    private readonly Func<string?, int, ImageSource?> _loadBitmap;
    private readonly Action<Action> _runOnUiThread;
    private readonly Brush _clipBadgeBrush;
    private readonly Brush _sessionBadgeBrush;
    private readonly TimeSpan _finalizationPollInterval;
    private readonly int _finalizationMaxPolls;
    private readonly TimeSpan[] _thumbRetryDelays;

    private List<RecordingEntryDto> _allEntries = new();
    private RecordingCardVm? _liveCard;
    private string? _lastPrewarmedGameNorm;
    private bool _sessionsOnly;
    private bool _clipsOnly;
    private string _selectedGame = "All Games";
    private string _searchQuery = string.Empty;

    private bool _isWindowFocused;
    private bool _isMinimized;
    private bool _isLibraryVisible = true;

    private int _renderGeneration;
    private int _finalizationGeneration;
    private CancellationTokenSource? _finalizationCts;
    private Task _activeFinalizationTask = Task.CompletedTask;

    public ObservableCollection<RecordingCardVm> VisibleCards { get; } = new();
    public IReadOnlyList<RecordingEntryDto> AllEntries => _allEntries;
    public RecordingCardVm? LiveCard => _liveCard;
    public bool IsEmpty => VisibleCards.Count == 0;
    public string CountSummary => $"{VisibleCards.Count} item{(VisibleCards.Count == 1 ? "" : "s")}";
    public Task ActiveFinalizationTask => _activeFinalizationTask;

    public event Action? StateChanged;

    public LibraryLiveSlotCoordinator(
        Func<bool, CancellationToken, Task<List<RecordingEntryDto>>> fetchRecordingsAsync,
        Func<string, string?> tryGetCachedArtworkPath,
        Func<string, Task<string?>> resolveArtworkAsync,
        Func<string?, int, ImageSource?> loadBitmap,
        Action<Action> runOnUiThread,
        Brush? clipBadgeBrush = null,
        Brush? sessionBadgeBrush = null,
        TimeSpan? finalizationPollInterval = null,
        int finalizationMaxPolls = 16,
        TimeSpan[]? thumbRetryDelays = null)
    {
        _fetchRecordingsAsync = fetchRecordingsAsync;
        _tryGetCachedArtworkPath = tryGetCachedArtworkPath;
        _resolveArtworkAsync = resolveArtworkAsync;
        _loadBitmap = loadBitmap;
        _runOnUiThread = runOnUiThread;
        _clipBadgeBrush = clipBadgeBrush ?? DefaultClipBrush;
        _sessionBadgeBrush = sessionBadgeBrush ?? DefaultSessionBrush;
        _finalizationPollInterval = finalizationPollInterval ?? TimeSpan.FromMilliseconds(250);
        _finalizationMaxPolls = Math.Max(1, finalizationMaxPolls);
        _thumbRetryDelays = thumbRetryDelays ?? DefaultThumbRetryDelays;
    }

    private static Brush CreateFrozenBrush(Color color)
    {
        var b = new SolidColorBrush(color);
        b.Freeze();
        return b;
    }

    public bool ComputeAnimationActive() =>
        _liveCard != null
        && _liveCard.IsLiveRecording
        && _isWindowFocused
        && !_isMinimized
        && _isLibraryVisible;

    public void SetWindowFocused(bool isFocused)
    {
        _isWindowFocused = isFocused;
        RefreshLiveAnimationState();
    }

    public void SetWindowMinimized(bool isMinimized)
    {
        _isMinimized = isMinimized;
        RefreshLiveAnimationState();
    }

    public void SetLibraryVisible(bool isLibraryVisible)
    {
        _isLibraryVisible = isLibraryVisible;
        RefreshLiveAnimationState();
    }

    public void SetFocusState(bool isWindowFocused, bool isMinimized, bool isLibraryVisible)
    {
        _isWindowFocused = isWindowFocused;
        _isMinimized = isMinimized;
        _isLibraryVisible = isLibraryVisible;
        RefreshLiveAnimationState();
    }

    private void RefreshLiveAnimationState()
    {
        if (_liveCard != null)
        {
            _liveCard.IsAnimationActive = ComputeAnimationActive();
        }
    }

    public List<string> GetAvailableGameFilterOptions()
    {
        var names = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        foreach (var e in _allEntries)
        {
            names.Add(RecordingOrdering.NormalizeGameName(e.GameName));
        }
        if (_liveCard != null)
        {
            names.Add(_liveCard.DisplayGameName);
        }

        var list = names.OrderBy(n => n, StringComparer.OrdinalIgnoreCase).ToList();
        list.Insert(0, "All Games");
        return list;
    }

    public void SetEntries(List<RecordingEntryDto> entries)
    {
        _allEntries = entries ?? new List<RecordingEntryDto>();
        ReconcileVisibleCards();
        StateChanged?.Invoke();
    }

    public void SetFilters(bool sessionsOnly, bool clipsOnly, string? selectedGame, string? searchQuery)
    {
        _sessionsOnly = sessionsOnly;
        _clipsOnly = clipsOnly;
        _selectedGame = string.IsNullOrWhiteSpace(selectedGame) ? "All Games" : selectedGame;
        _searchQuery = (searchQuery ?? string.Empty).Trim();
        ReconcileVisibleCards();
        StateChanged?.Invoke();
    }

    public void UpdateLiveRecordingStatus(EngineStatusDto status)
    {
        if (status == null) return;

        if (status.IsRecording)
        {
            string? newPath = string.IsNullOrWhiteSpace(status.ActiveFilePath) ? null : status.ActiveFilePath;
            string newGame = RecordingOrdering.NormalizeGameName(status.ActiveGameName);

            PrewarmArtworkIfNeeded(status.ActiveGameName);

            if (_liveCard == null)
            {
                CancelFinalization();
                _liveCard = RecordingCardVm.CreateLive(status, ComputeAnimationActive());
                ReconcileVisibleCards();
                StateChanged?.Invoke();
                return;
            }

            if (_liveCard.IsFinalizing)
            {
                string? previousFinalizingPath = _liveCard.ActiveFilePath;
                CancelFinalization();
                _liveCard.UpdateFromLiveStatus(status);
                _liveCard.IsAnimationActive = ComputeAnimationActive();
                ReconcileVisibleCards();
                StateChanged?.Invoke();

                if (!string.IsNullOrWhiteSpace(previousFinalizingPath)
                    && !RecordingOrdering.PathsEqual(previousFinalizingPath, newPath))
                {
                    _ = PollForCompletedPreviousSegmentAsync(previousFinalizingPath);
                }
                return;
            }

            string? prevPath = _liveCard.ActiveFilePath;
            string prevGame = _liveCard.DisplayGameName;
            bool isSourceSwitch = !string.IsNullOrWhiteSpace(prevPath)
                && !string.IsNullOrWhiteSpace(newPath)
                && !RecordingOrdering.PathsEqual(prevPath, newPath);
            bool identityChanged = !string.Equals(prevGame, newGame, StringComparison.OrdinalIgnoreCase)
                || !RecordingOrdering.PathsEqual(prevPath, newPath);

            // Update in-place via INotifyPropertyChanged — zero collection churn on 350 ms ticks.
            _liveCard.UpdateFromLiveStatus(status);
            _liveCard.IsAnimationActive = ComputeAnimationActive();

            if (isSourceSwitch)
            {
                ReconcileVisibleCards();
                StateChanged?.Invoke();
                _ = PollForCompletedPreviousSegmentAsync(prevPath!);
            }
            else if (identityChanged)
            {
                ReconcileVisibleCards();
                StateChanged?.Invoke();
            }
            return;
        }

        // status.IsRecording == false
        _lastPrewarmedGameNorm = null;

        if (_liveCard == null)
            return;

        if (_liveCard.IsFinalizing)
        {
            _liveCard.IsAnimationActive = ComputeAnimationActive();
            return;
        }

        // Recording transitioned true -> false.
        string? finishedPath = _liveCard.ActiveFilePath;
        if (string.IsNullOrWhiteSpace(finishedPath))
        {
            _liveCard.IsAnimationActive = false;
            _liveCard = null;
            ReconcileVisibleCards();
            StateChanged?.Invoke();
            return;
        }

        _liveCard.MarkFinalizing();
        _liveCard.IsAnimationActive = ComputeAnimationActive();
        StartFinalizationBridge(finishedPath);
    }

    public void CancelPendingWork()
    {
        CancelFinalization();
        if (_liveCard != null)
        {
            _liveCard.IsAnimationActive = false;
        }
    }

    private void PrewarmArtworkIfNeeded(string? rawGameName)
    {
        if (GameArtworkService.IsNonGameTitle(rawGameName))
            return;

        var norm = GameArtworkService.NormalizeTitle(rawGameName);
        if (string.IsNullOrEmpty(norm) ||
            string.Equals(_lastPrewarmedGameNorm, norm, StringComparison.OrdinalIgnoreCase))
        {
            return;
        }

        _lastPrewarmedGameNorm = norm;
        _ = PrewarmArtworkSafeAsync(rawGameName!);
    }

    private async Task PrewarmArtworkSafeAsync(string gameName)
    {
        try
        {
            await _resolveArtworkAsync(gameName).ConfigureAwait(false);
        }
        catch
        {
            // Artwork lookup is best-effort.
        }
    }

    private void CancelFinalization()
    {
        Interlocked.Increment(ref _finalizationGeneration);
        try
        {
            _finalizationCts?.Cancel();
            _finalizationCts?.Dispose();
        }
        catch
        {
        }
        _finalizationCts = null;
    }

    private void StartFinalizationBridge(string finishedFilePath)
    {
        CancelFinalization();
        int gen = Interlocked.Increment(ref _finalizationGeneration);
        var cts = new CancellationTokenSource();
        _finalizationCts = cts;
        _activeFinalizationTask = RunFinalizationBridgeAsync(finishedFilePath, gen, cts.Token);
    }

    private async Task RunFinalizationBridgeAsync(string finishedFilePath, int expectedGen, CancellationToken ct)
    {
        try
        {
            RecordingEntryDto? found = null;
            List<RecordingEntryDto>? latestEntries = null;

            for (int attempt = 0; attempt < _finalizationMaxPolls; attempt++)
            {
                if (ct.IsCancellationRequested || Volatile.Read(ref _finalizationGeneration) != expectedGen)
                    return;

                if (attempt > 0)
                    await Task.Delay(_finalizationPollInterval, ct).ConfigureAwait(false);

                try
                {
                    latestEntries = await _fetchRecordingsAsync(false, ct).ConfigureAwait(false);
                    found = latestEntries.FirstOrDefault(e => RecordingOrdering.PathsEqual(e.FilePath, finishedFilePath));
                    if (found != null)
                        break;
                }
                catch (OperationCanceledException)
                {
                    return;
                }
                catch
                {
                    // Engine may still be flushing file metadata to SQLite.
                }
            }

            // One scanDisk: true fallback at the end if still not found.
            if (found == null && !ct.IsCancellationRequested && Volatile.Read(ref _finalizationGeneration) == expectedGen)
            {
                try
                {
                    latestEntries = await _fetchRecordingsAsync(true, ct).ConfigureAwait(false);
                    found = latestEntries.FirstOrDefault(e => RecordingOrdering.PathsEqual(e.FilePath, finishedFilePath));
                }
                catch (OperationCanceledException)
                {
                    return;
                }
                catch
                {
                }
            }

            if (ct.IsCancellationRequested || Volatile.Read(ref _finalizationGeneration) != expectedGen)
                return;

            _runOnUiThread(() =>
            {
                if (Volatile.Read(ref _finalizationGeneration) != expectedGen)
                    return;

                if (_liveCard != null)
                {
                    _liveCard.IsAnimationActive = false;
                    _liveCard = null;
                }

                if (latestEntries != null)
                {
                    _allEntries = latestEntries;
                }

                ReconcileVisibleCards();
                StateChanged?.Invoke();
            });

            if (found != null && NeedsPendingThumbnailRefresh(found))
            {
                _ = RefreshPendingThumbnailAsync(found.FilePath, ct);
            }
        }
        catch (OperationCanceledException)
        {
        }
    }

    private async Task PollForCompletedPreviousSegmentAsync(string previousFilePath)
    {
        for (int attempt = 0; attempt < _finalizationMaxPolls; attempt++)
        {
            try
            {
                if (attempt > 0)
                    await Task.Delay(_finalizationPollInterval).ConfigureAwait(false);

                var entries = await _fetchRecordingsAsync(false, CancellationToken.None).ConfigureAwait(false);
                var found = entries.FirstOrDefault(e => RecordingOrdering.PathsEqual(e.FilePath, previousFilePath));
                if (found != null)
                {
                    _runOnUiThread(() =>
                    {
                        _allEntries = entries;
                        ReconcileVisibleCards();
                        StateChanged?.Invoke();
                    });
                    if (NeedsPendingThumbnailRefresh(found))
                    {
                        _ = RefreshPendingThumbnailAsync(found.FilePath, CancellationToken.None);
                    }
                    return;
                }
            }
            catch
            {
                return;
            }
        }

        try
        {
            var entries = await _fetchRecordingsAsync(true, CancellationToken.None).ConfigureAwait(false);
            _runOnUiThread(() =>
            {
                _allEntries = entries;
                ReconcileVisibleCards();
                StateChanged?.Invoke();
            });
        }
        catch
        {
        }
    }

    private bool NeedsPendingThumbnailRefresh(RecordingEntryDto entry)
    {
        if (GameArtworkService.ShouldUseGameCoverArtwork(entry))
        {
            if (_tryGetCachedArtworkPath(entry.GameName) != null)
                return false;
        }
        return entry.ValidThumbnailPath == null;
    }

    private async Task RefreshPendingThumbnailAsync(string targetFilePath, CancellationToken ct)
    {
        foreach (var delay in _thumbRetryDelays)
        {
            try
            {
                await Task.Delay(delay, ct).ConfigureAwait(false);
                var entries = await _fetchRecordingsAsync(false, ct).ConfigureAwait(false);
                var updated = entries.FirstOrDefault(e => RecordingOrdering.PathsEqual(e.FilePath, targetFilePath));
                if (updated?.ValidThumbnailPath != null)
                {
                    var bmp = _loadBitmap(updated.ValidThumbnailPath, 320);
                    _runOnUiThread(() =>
                    {
                        _allEntries = entries;
                        var card = VisibleCards.FirstOrDefault(c =>
                            !c.IsLiveRecording && RecordingOrdering.PathsEqual(c.Entry.FilePath, targetFilePath));
                        if (card != null && bmp != null && card.ThumbnailImage == null)
                        {
                            card.ThumbnailImage = bmp;
                        }
                        else if (card == null)
                        {
                            ReconcileVisibleCards();
                            StateChanged?.Invoke();
                        }
                    });
                    return;
                }
            }
            catch (OperationCanceledException)
            {
                return;
            }
            catch
            {
                return;
            }
        }
    }

    private void ReconcileVisibleCards()
    {
        bool showLive = _liveCard != null
            && RecordingOrdering.MatchesLiveRecordingFilter(
                _liveCard.DisplayGameName,
                _liveCard.ActiveFilePath,
                sessionsOnly: _sessionsOnly,
                clipsOnly: _clipsOnly,
                selectedGame: _selectedGame,
                searchQuery: _searchQuery);

        string? excludePath = _liveCard != null && !string.IsNullOrWhiteSpace(_liveCard.ActiveFilePath)
            ? _liveCard.ActiveFilePath
            : null;

        var sorted = RecordingOrdering.FilterAndSortNewestFirst(
            _allEntries,
            sessionsOnly: _sessionsOnly,
            clipsOnly: _clipsOnly,
            selectedGame: _selectedGame,
            searchQuery: _searchQuery,
            excludeFilePath: excludePath);

        int gen = Interlocked.Increment(ref _renderGeneration);
        var gamesToResolve = new HashSet<string>(StringComparer.OrdinalIgnoreCase);

        // Index existing regular cards by normalized file path so unchanged cards are reused without flicker.
        var existingByPath = new Dictionary<string, RecordingCardVm>(StringComparer.OrdinalIgnoreCase);
        foreach (var card in VisibleCards)
        {
            if (!card.IsLiveRecording)
            {
                var key = RecordingOrdering.NormalizePathKey(card.Entry.FilePath);
                if (!string.IsNullOrEmpty(key))
                    existingByPath.TryAdd(key, card);
            }
        }

        var desiredRegular = new List<RecordingCardVm>(sorted.Count);
        foreach (var e in sorted)
        {
            ImageSource? img = null;
            bool hasCover = false;
            if (GameArtworkService.ShouldUseGameCoverArtwork(e))
            {
                var cachedCover = _tryGetCachedArtworkPath(e.GameName);
                if (cachedCover != null)
                {
                    img = _loadBitmap(cachedCover, 504);
                    hasCover = img != null;
                }
                else
                {
                    gamesToResolve.Add(e.GameName);
                }
            }

            img ??= _loadBitmap(e.ValidThumbnailPath, 320);

            var key = RecordingOrdering.NormalizePathKey(e.FilePath);
            if (!string.IsNullOrEmpty(key) &&
                existingByPath.TryGetValue(key, out var existingCard) &&
                existingCard.MatchesStandardEntry(e))
            {
                if (img != null && (existingCard.ThumbnailImage == null || hasCover))
                {
                    existingCard.ThumbnailImage = img;
                }
                desiredRegular.Add(existingCard);
            }
            else
            {
                desiredRegular.Add(RecordingCardVm.CreateStandard(
                    e,
                    img,
                    e.IsClip ? _clipBadgeBrush : _sessionBadgeBrush));
            }
        }

        // Build final target sequence.
        var desiredAll = new List<RecordingCardVm>(desiredRegular.Count + (showLive ? 1 : 0));
        if (showLive)
            desiredAll.Add(_liveCard!);
        desiredAll.AddRange(desiredRegular);

        // Reconcile ObservableCollection minimally so index 0 never flickers while recording
        // and swaps cleanly in-place when finalizing finishes.
        int startIdx = 0;
        if (showLive)
        {
            if (VisibleCards.Count > 0 && ReferenceEquals(VisibleCards[0], _liveCard))
            {
                startIdx = 1;
            }
            else
            {
                RemoveAnyLiveCards();
                VisibleCards.Insert(0, _liveCard!);
                startIdx = 1;
            }
        }
        else if (VisibleCards.Count > 0 && VisibleCards[0].IsLiveRecording)
        {
            if (desiredRegular.Count > 0 &&
                (VisibleCards.Count < 2 || !ReferenceEquals(VisibleCards[1], desiredRegular[0])))
            {
                // Seamless direct swap of live slot -> newly finalized recording at index 0.
                VisibleCards[0] = desiredRegular[0];
                startIdx = 1;
            }
            else
            {
                VisibleCards.RemoveAt(0);
            }
            RemoveAnyLiveCards();
        }
        else
        {
            RemoveAnyLiveCards();
        }

        for (int i = startIdx; i < desiredAll.Count; i++)
        {
            if (i < VisibleCards.Count)
            {
                if (ReferenceEquals(VisibleCards[i], desiredAll[i]))
                    continue;

                if (i + 1 < desiredAll.Count && ReferenceEquals(VisibleCards[i], desiredAll[i + 1]))
                {
                    VisibleCards.Insert(i, desiredAll[i]);
                }
                else
                {
                    VisibleCards[i] = desiredAll[i];
                }
            }
            else
            {
                VisibleCards.Add(desiredAll[i]);
            }
        }

        while (VisibleCards.Count > desiredAll.Count)
        {
            VisibleCards.RemoveAt(VisibleCards.Count - 1);
        }

        if (gamesToResolve.Count > 0)
        {
            _ = ResolveSessionCoversInBackgroundAsync(gamesToResolve, gen);
        }
    }

    private void RemoveAnyLiveCards()
    {
        for (int i = VisibleCards.Count - 1; i >= 0; i--)
        {
            if (VisibleCards[i].IsLiveRecording)
                VisibleCards.RemoveAt(i);
        }
    }

    private async Task ResolveSessionCoversInBackgroundAsync(HashSet<string> gameNames, int expectedGeneration)
    {
        var tasks = gameNames.Select(async gameName =>
        {
            string? artPath;
            try
            {
                artPath = await _resolveArtworkAsync(gameName).ConfigureAwait(false);
            }
            catch
            {
                return;
            }

            if (artPath == null || Volatile.Read(ref _renderGeneration) != expectedGeneration)
                return;

            var bmp = _loadBitmap(artPath, 504);
            if (bmp == null)
                return;

            var targetNorm = GameArtworkService.NormalizeTitle(gameName);
            _runOnUiThread(() =>
            {
                if (Volatile.Read(ref _renderGeneration) != expectedGeneration)
                    return;

                foreach (var card in VisibleCards)
                {
                    if (!card.IsLiveRecording &&
                        GameArtworkService.ShouldUseGameCoverArtwork(card.Entry) &&
                        string.Equals(GameArtworkService.NormalizeTitle(card.Entry.GameName), targetNorm, StringComparison.OrdinalIgnoreCase))
                    {
                        card.ThumbnailImage = bmp;
                    }
                }
            });
        });

        await Task.WhenAll(tasks).ConfigureAwait(false);
    }
}
