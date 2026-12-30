using System.Collections.Specialized;
using System.Windows.Media;
using GameRecorder.App.Models;
using GameRecorder.App.Services;
using Xunit;

namespace GameRecorder.App.Tests;

public sealed class LiveRecordingSlotTests
{
    private static readonly ImageSource FakeCoverImage = CreateFrozenDrawingImage();
    private static readonly ImageSource FakeThumbImage = CreateFrozenDrawingImage();

    private static ImageSource CreateFrozenDrawingImage()
    {
        var drawing = new GeometryDrawing(Brushes.Crimson, null, new RectangleGeometry(new System.Windows.Rect(0, 0, 16, 9)));
        var img = new DrawingImage(drawing);
        img.Freeze();
        return img;
    }

    private static RecordingEntryDto MakeEntry(
        long id,
        string gameName,
        string filePath,
        string kind = "session",
        string startedAt = "2026-12-30T10:00:00-07:00") =>
        new()
        {
            Id = id,
            GameName = gameName,
            FilePath = filePath,
            Kind = kind,
            StartedAt = startedAt,
            DurationSecs = 12.0,
            FileSizeBytes = 1024 * 1024,
            Width = 1920,
            Height = 1080,
            Fps = 60,
        };

    private static EngineStatusDto MakeLiveStatus(
        string? gameName,
        string? filePath,
        double elapsedSecs = 0.0,
        bool isRecording = true) =>
        new()
        {
            State = isRecording ? (gameName != null ? "recording_game" : "recording_desktop") : "idle",
            IsRecording = isRecording,
            ActiveGameName = gameName,
            ActiveSourceLabel = gameName ?? "Desktop",
            ActiveFilePath = filePath,
            ElapsedSecs = elapsedSecs,
            Width = 1920,
            Height = 1080,
            Fps = 60,
        };

    [Fact]
    public void LiveSlot_InsertsAtIndex0_HidesEmptyState_AndUpdatesCountSummary()
    {
        var coordinator = new LibraryLiveSlotCoordinator(
            fetchRecordingsAsync: (_, _) => Task.FromResult(new List<RecordingEntryDto>()),
            tryGetCachedArtworkPath: _ => null,
            resolveArtworkAsync: _ => Task.FromResult<string?>(null),
            loadBitmap: (_, _) => null,
            runOnUiThread: a => a());

        Assert.True(coordinator.IsEmpty);
        Assert.Equal("0 items", coordinator.CountSummary);

        coordinator.UpdateLiveRecordingStatus(MakeLiveStatus(
            gameName: null,
            filePath: @"D:\Captures\Sessions\Desktop_2026-12-30_10-15-00_01.mkv",
            elapsedSecs: 1.2));

        Assert.False(coordinator.IsEmpty);
        Assert.Equal("1 item", coordinator.CountSummary);
        Assert.Single(coordinator.VisibleCards);
        Assert.True(coordinator.VisibleCards[0].IsLiveRecording);
        Assert.Equal("Desktop", coordinator.VisibleCards[0].DisplayGameName);
        Assert.Equal("RECORDING", coordinator.VisibleCards[0].LiveBadgeText);
        Assert.Equal("Recording...", coordinator.VisibleCards[0].LiveCenterLabel);
        Assert.Equal("Recording now", coordinator.VisibleCards[0].LiveStatusText);

        // Adding existing entries keeps live slot pinned at index 0.
        coordinator.SetEntries(new List<RecordingEntryDto>
        {
            MakeEntry(1, "RimWorld", @"D:\Captures\Sessions\RimWorld_old.mkv", startedAt: "2026-12-30T09:00:00-07:00"),
            MakeEntry(2, "Overwatch", @"D:\Captures\Clips\Overwatch_clip.mp4", kind: "clip", startedAt: "2026-12-30T09:30:00-07:00"),
        });

        Assert.Equal(3, coordinator.VisibleCards.Count);
        Assert.Equal("3 items", coordinator.CountSummary);
        Assert.True(coordinator.VisibleCards[0].IsLiveRecording);
        Assert.Equal("Desktop", coordinator.VisibleCards[0].DisplayGameName);
        Assert.Equal("Overwatch", coordinator.VisibleCards[1].DisplayGameName);
        Assert.Equal("RimWorld", coordinator.VisibleCards[2].DisplayGameName);
    }

    [Fact]
    public void LiveSlot_RespectsAllSessionsClips_GameFilter_AndSearchQuery()
    {
        var coordinator = new LibraryLiveSlotCoordinator(
            fetchRecordingsAsync: (_, _) => Task.FromResult(new List<RecordingEntryDto>()),
            tryGetCachedArtworkPath: _ => null,
            resolveArtworkAsync: _ => Task.FromResult<string?>(null),
            loadBitmap: (_, _) => null,
            runOnUiThread: a => a());

        coordinator.SetEntries(new List<RecordingEntryDto>
        {
            MakeEntry(1, "RimWorld", @"D:\Captures\Sessions\RimWorld_prev.mkv", kind: "session"),
            MakeEntry(2, "RimWorld", @"D:\Captures\Clips\RimWorld_clip_30s.mp4", kind: "clip"),
            MakeEntry(3, "Overwatch", @"D:\Captures\Sessions\Overwatch_prev.mkv", kind: "session"),
        });

        coordinator.UpdateLiveRecordingStatus(MakeLiveStatus(
            gameName: "RimWorld",
            filePath: @"D:\Captures\Sessions\RimWorld_2026-12-30_10-20-00_01.mkv",
            elapsedSecs: 4.0));

        // FilterAll -> live slot at index 0
        coordinator.SetFilters(sessionsOnly: false, clipsOnly: false, selectedGame: "All Games", searchQuery: "");
        Assert.True(coordinator.VisibleCards[0].IsLiveRecording);
        Assert.Equal(4, coordinator.VisibleCards.Count);

        // FilterSessions -> live slot at index 0
        coordinator.SetFilters(sessionsOnly: true, clipsOnly: false, selectedGame: "All Games", searchQuery: "");
        Assert.True(coordinator.VisibleCards[0].IsLiveRecording);
        Assert.Equal(3, coordinator.VisibleCards.Count);

        // FilterClips -> live slot hidden
        coordinator.SetFilters(sessionsOnly: false, clipsOnly: true, selectedGame: "All Games", searchQuery: "");
        Assert.Single(coordinator.VisibleCards);
        Assert.False(coordinator.VisibleCards[0].IsLiveRecording);

        // GameFilterCombo matching game -> live slot visible
        coordinator.SetFilters(sessionsOnly: false, clipsOnly: false, selectedGame: "RimWorld", searchQuery: "");
        Assert.True(coordinator.VisibleCards[0].IsLiveRecording);
        Assert.Equal(3, coordinator.VisibleCards.Count);

        // GameFilterCombo different game -> live slot hidden
        coordinator.SetFilters(sessionsOnly: false, clipsOnly: false, selectedGame: "Overwatch", searchQuery: "");
        Assert.Single(coordinator.VisibleCards);
        Assert.False(coordinator.VisibleCards[0].IsLiveRecording);

        // SearchBox matching game name -> live slot visible
        coordinator.SetFilters(sessionsOnly: false, clipsOnly: false, selectedGame: "All Games", searchQuery: "rim");
        Assert.True(coordinator.VisibleCards[0].IsLiveRecording);

        // SearchBox matching active filename -> live slot visible
        coordinator.SetFilters(sessionsOnly: false, clipsOnly: false, selectedGame: "All Games", searchQuery: "10-20-00");
        Assert.Single(coordinator.VisibleCards);
        Assert.True(coordinator.VisibleCards[0].IsLiveRecording);

        // SearchBox non-matching -> live slot hidden
        coordinator.SetFilters(sessionsOnly: false, clipsOnly: false, selectedGame: "All Games", searchQuery: "nomatch");
        Assert.Empty(coordinator.VisibleCards);
        Assert.True(coordinator.IsEmpty);
    }

    [Fact]
    public void LiveSlot_DeduplicatesActiveFilePath_CaseInsensitively()
    {
        const string activePath = @"D:\Captures\Sessions\Desktop_2026-12-30_10-30-00_01.mkv";
        var coordinator = new LibraryLiveSlotCoordinator(
            fetchRecordingsAsync: (_, _) => Task.FromResult(new List<RecordingEntryDto>()),
            tryGetCachedArtworkPath: _ => null,
            resolveArtworkAsync: _ => Task.FromResult<string?>(null),
            loadBitmap: (_, _) => null,
            runOnUiThread: a => a());

        coordinator.UpdateLiveRecordingStatus(MakeLiveStatus(null, activePath, elapsedSecs: 2.0));
        coordinator.SetEntries(new List<RecordingEntryDto>
        {
            // Simulate defense-in-depth scenario where DB returned active file with different casing/slashes.
            MakeEntry(10, "Desktop", activePath.ToUpperInvariant().Replace('\\', '/')),
            MakeEntry(11, "Desktop", @"D:\Captures\Sessions\Desktop_older.mkv"),
        });

        Assert.Equal(2, coordinator.VisibleCards.Count);
        Assert.True(coordinator.VisibleCards[0].IsLiveRecording);
        Assert.False(coordinator.VisibleCards[1].IsLiveRecording);
        Assert.Equal(11, coordinator.VisibleCards[1].Entry.Id);
    }

    [Fact]
    public void LiveSlot_RepeatedTicks_UpdateInPlaceWithZeroCollectionChurn()
    {
        const string activePath = @"D:\Captures\Sessions\Desktop_2026-12-30_10-31-00_01.mkv";
        var coordinator = new LibraryLiveSlotCoordinator(
            fetchRecordingsAsync: (_, _) => Task.FromResult(new List<RecordingEntryDto>()),
            tryGetCachedArtworkPath: _ => null,
            resolveArtworkAsync: _ => Task.FromResult<string?>(null),
            loadBitmap: (_, _) => null,
            runOnUiThread: a => a());

        coordinator.SetWindowFocused(true);
        coordinator.UpdateLiveRecordingStatus(MakeLiveStatus(null, activePath, elapsedSecs: 0.4));

        var liveVm = coordinator.VisibleCards[0];
        int collectionChanges = 0;
        var changedProps = new List<string>();
        coordinator.VisibleCards.CollectionChanged += (_, _) => collectionChanges++;
        liveVm.PropertyChanged += (_, e) => { if (e.PropertyName != null) changedProps.Add(e.PropertyName); };

        coordinator.UpdateLiveRecordingStatus(MakeLiveStatus(null, activePath, elapsedSecs: 1.1));
        coordinator.UpdateLiveRecordingStatus(MakeLiveStatus(null, activePath, elapsedSecs: 65.4));
        coordinator.UpdateLiveRecordingStatus(MakeLiveStatus(null, activePath, elapsedSecs: 3665.0));

        Assert.Equal(0, collectionChanges);
        Assert.Same(liveVm, coordinator.VisibleCards[0]);
        Assert.Equal("01:01:05", liveVm.LiveElapsedText);
        Assert.Contains(nameof(RecordingCardVm.LiveElapsedText), changedProps);
    }

    [Fact]
    public void LiveSlot_IsAnimationActive_StrictlyGatedByFocusMinimizedAndLibraryVisibility()
    {
        const string activePath = @"D:\Captures\Sessions\RimWorld_2026-12-30_10-32-00_01.mkv";
        var coordinator = new LibraryLiveSlotCoordinator(
            fetchRecordingsAsync: (_, _) => Task.FromResult(new List<RecordingEntryDto>()),
            tryGetCachedArtworkPath: _ => null,
            resolveArtworkAsync: _ => Task.FromResult<string?>(null),
            loadBitmap: (_, _) => null,
            runOnUiThread: a => a());

        // Start unfocused -> animation MUST be off.
        coordinator.SetFocusState(isWindowFocused: false, isMinimized: false, isLibraryVisible: true);
        coordinator.UpdateLiveRecordingStatus(MakeLiveStatus("RimWorld", activePath, elapsedSecs: 1.0));
        var liveVm = coordinator.VisibleCards[0];
        Assert.False(liveVm.IsAnimationActive);

        // Window gains focus while visible and not minimized -> animation ON.
        coordinator.SetWindowFocused(true);
        Assert.True(liveVm.IsAnimationActive);

        // Window minimized -> animation OFF.
        coordinator.SetWindowMinimized(true);
        Assert.False(liveVm.IsAnimationActive);

        // Restored -> animation ON.
        coordinator.SetWindowMinimized(false);
        Assert.True(liveVm.IsAnimationActive);

        // Switched away from Library tab -> animation OFF.
        coordinator.SetLibraryVisible(false);
        Assert.False(liveVm.IsAnimationActive);

        // Switched back to Library tab -> animation ON.
        coordinator.SetLibraryVisible(true);
        Assert.True(liveVm.IsAnimationActive);

        // Window loses focus (alt-tab to game) -> animation OFF.
        coordinator.SetWindowFocused(false);
        Assert.False(liveVm.IsAnimationActive);
    }

    [Fact]
    public async Task LiveSlot_PrewarmsArtworkOnStart_AndSwapsSeamlesslyToFinishedCardWithGameArt()
    {
        const string activePath = @"D:\Captures\Sessions\RimWorld_2026-12-30_10-35-00_01.mkv";
        const string fakeArtPath = @"C:\ArtworkCache\rimworld_1234.jpg";
        string? cachedArt = null;
        var prewarmedGames = new List<string>();
        int pollCount = 0;

        var existingEntry = MakeEntry(1, "Overwatch", @"D:\Captures\Sessions\Overwatch_old.mkv", startedAt: "2026-12-30T09:00:00-07:00");
        var finishedEntry = MakeEntry(2, "RimWorld", activePath, startedAt: "2026-12-30T10:35:00-07:00");

        var coordinator = new LibraryLiveSlotCoordinator(
            fetchRecordingsAsync: (scanDisk, _) =>
            {
                pollCount++;
                // Appear on 2nd poll (simulating brief async DB flush).
                if (pollCount >= 2)
                    return Task.FromResult(new List<RecordingEntryDto> { existingEntry, finishedEntry });
                return Task.FromResult(new List<RecordingEntryDto> { existingEntry });
            },
            tryGetCachedArtworkPath: game =>
                string.Equals(game, "RimWorld", StringComparison.OrdinalIgnoreCase) ? cachedArt : null,
            resolveArtworkAsync: game =>
            {
                prewarmedGames.Add(game);
                if (string.Equals(game, "RimWorld", StringComparison.OrdinalIgnoreCase))
                    cachedArt = fakeArtPath;
                return Task.FromResult<string?>(cachedArt);
            },
            loadBitmap: (path, width) =>
            {
                if (string.Equals(path, fakeArtPath, StringComparison.OrdinalIgnoreCase) && width == 504)
                    return FakeCoverImage;
                return FakeThumbImage;
            },
            runOnUiThread: a => a(),
            finalizationPollInterval: TimeSpan.FromMilliseconds(5),
            finalizationMaxPolls: 5,
            thumbRetryDelays: Array.Empty<TimeSpan>());

        coordinator.SetEntries(new List<RecordingEntryDto> { existingEntry });
        coordinator.SetWindowFocused(true);

        // Start recording -> artwork pre-warmed immediately, live slot inserted at index 0.
        coordinator.UpdateLiveRecordingStatus(MakeLiveStatus("RimWorld", activePath, elapsedSecs: 0.5));
        Assert.Contains("RimWorld", prewarmedGames);
        Assert.Equal(2, coordinator.VisibleCards.Count);
        Assert.True(coordinator.VisibleCards[0].IsLiveRecording);

        // Stop recording -> transitions to Finalizing... first, then swaps cleanly to finished card with game art.
        coordinator.UpdateLiveRecordingStatus(MakeLiveStatus(null, null, elapsedSecs: 0.0, isRecording: false));
        Assert.True(coordinator.VisibleCards[0].IsLiveRecording);
        Assert.True(coordinator.VisibleCards[0].IsFinalizing);
        Assert.Equal("Finalizing...", coordinator.VisibleCards[0].LiveCenterLabel);

        await coordinator.ActiveFinalizationTask;

        Assert.Equal(2, coordinator.VisibleCards.Count);
        Assert.False(coordinator.VisibleCards[0].IsLiveRecording);
        Assert.Equal(finishedEntry.Id, coordinator.VisibleCards[0].Entry.Id);
        Assert.Equal("RimWorld", coordinator.VisibleCards[0].DisplayGameName);
        Assert.Same(FakeCoverImage, coordinator.VisibleCards[0].ThumbnailImage);
        Assert.Equal(existingEntry.Id, coordinator.VisibleCards[1].Entry.Id);
    }

    [Fact]
    public async Task LiveSlot_FinalizationUsesScanDiskFallback_AndClearsIfFileNeverArrives()
    {
        const string activePath = @"D:\Captures\Sessions\Desktop_2026-12-30_10-40-00_01.mkv";
        var scanDiskCalls = new List<bool>();
        var finishedEntry = MakeEntry(5, "Desktop", activePath, startedAt: "2026-12-30T10:40:00-07:00");

        var coordinator = new LibraryLiveSlotCoordinator(
            fetchRecordingsAsync: (scanDisk, _) =>
            {
                scanDiskCalls.Add(scanDisk);
                return Task.FromResult(scanDisk
                    ? new List<RecordingEntryDto> { finishedEntry }
                    : new List<RecordingEntryDto>());
            },
            tryGetCachedArtworkPath: _ => null,
            resolveArtworkAsync: _ => Task.FromResult<string?>(null),
            loadBitmap: (_, _) => null,
            runOnUiThread: a => a(),
            finalizationPollInterval: TimeSpan.FromMilliseconds(5),
            finalizationMaxPolls: 2,
            thumbRetryDelays: Array.Empty<TimeSpan>());

        coordinator.UpdateLiveRecordingStatus(MakeLiveStatus(null, activePath, elapsedSecs: 2.0));
        coordinator.UpdateLiveRecordingStatus(MakeLiveStatus(null, null, isRecording: false));
        await coordinator.ActiveFinalizationTask;

        // 2 scanDisk:false polls followed by 1 scanDisk:true fallback.
        Assert.Equal(new[] { false, false, true }, scanDiskCalls);
        Assert.Single(coordinator.VisibleCards);
        Assert.False(coordinator.VisibleCards[0].IsLiveRecording);
        Assert.Equal(5, coordinator.VisibleCards[0].Entry.Id);

        // Now verify zero stuck slot when recording never appears even after scanDisk:true.
        var emptyCoordinator = new LibraryLiveSlotCoordinator(
            fetchRecordingsAsync: (_, _) => Task.FromResult(new List<RecordingEntryDto>()),
            tryGetCachedArtworkPath: _ => null,
            resolveArtworkAsync: _ => Task.FromResult<string?>(null),
            loadBitmap: (_, _) => null,
            runOnUiThread: a => a(),
            finalizationPollInterval: TimeSpan.FromMilliseconds(5),
            finalizationMaxPolls: 2,
            thumbRetryDelays: Array.Empty<TimeSpan>());

        emptyCoordinator.UpdateLiveRecordingStatus(MakeLiveStatus(null, activePath, elapsedSecs: 0.2));
        emptyCoordinator.UpdateLiveRecordingStatus(MakeLiveStatus(null, null, isRecording: false));
        await emptyCoordinator.ActiveFinalizationTask;

        Assert.Empty(emptyCoordinator.VisibleCards);
        Assert.True(emptyCoordinator.IsEmpty);
    }

    [Fact]
    public async Task LiveSlot_SourceSwitchMidRecording_UpdatesIndex0AndSurfacesCompletedPreviousSegment()
    {
        const string pathA = @"D:\Captures\Sessions\RimWorld_2026-12-30_10-45-00_01.mkv";
        const string pathB = @"D:\Captures\Sessions\Overwatch_2026-12-30_10-46-00_02.mkv";
        var finishedA = MakeEntry(20, "RimWorld", pathA, startedAt: "2026-12-30T10:45:00-07:00");
        var completedTcs = new TaskCompletionSource();

        var coordinator = new LibraryLiveSlotCoordinator(
            fetchRecordingsAsync: (_, _) => Task.FromResult(new List<RecordingEntryDto> { finishedA }),
            tryGetCachedArtworkPath: _ => null,
            resolveArtworkAsync: _ => Task.FromResult<string?>(null),
            loadBitmap: (_, _) => null,
            runOnUiThread: a => a(),
            finalizationPollInterval: TimeSpan.FromMilliseconds(5),
            finalizationMaxPolls: 3,
            thumbRetryDelays: Array.Empty<TimeSpan>());

        coordinator.StateChanged += () =>
        {
            if (coordinator.VisibleCards.Count == 2 && !coordinator.VisibleCards[1].IsLiveRecording)
                completedTcs.TrySetResult();
        };

        coordinator.UpdateLiveRecordingStatus(MakeLiveStatus("RimWorld", pathA, elapsedSecs: 10.0));
        var liveVm = coordinator.VisibleCards[0];

        // Source switch directly from RimWorld -> Overwatch without dropping IsRecording.
        coordinator.UpdateLiveRecordingStatus(MakeLiveStatus("Overwatch", pathB, elapsedSecs: 0.2));

        await completedTcs.Task.WaitAsync(TimeSpan.FromSeconds(2));

        Assert.Equal(2, coordinator.VisibleCards.Count);
        Assert.Same(liveVm, coordinator.VisibleCards[0]);
        Assert.True(coordinator.VisibleCards[0].IsLiveRecording);
        Assert.Equal("Overwatch", coordinator.VisibleCards[0].DisplayGameName);
        Assert.False(coordinator.VisibleCards[1].IsLiveRecording);
        Assert.Equal(20, coordinator.VisibleCards[1].Entry.Id);
    }
}
