using System.Globalization;
using GameRecorder.App.Models;

namespace GameRecorder.App.Services;

/// <summary>
/// Deterministic newest-first filtering and ordering for Library recordings and clips.
/// </summary>
public static class RecordingOrdering
{
    public static DateTimeOffset ParseSortTimestampUtc(RecordingEntryDto entry)
    {
        if (TryParseTimestampUtc(entry.StartedAt, out var startedUtc))
            return startedUtc;
        if (TryParseTimestampUtc(entry.EndedAt, out var endedUtc))
            return endedUtc;
        return DateTimeOffset.MinValue;
    }

    public static bool TryParseTimestampUtc(string? raw, out DateTimeOffset utc)
    {
        if (!string.IsNullOrWhiteSpace(raw) &&
            DateTimeOffset.TryParse(
                raw.Trim(),
                CultureInfo.InvariantCulture,
                DateTimeStyles.RoundtripKind | DateTimeStyles.AllowWhiteSpaces,
                out var parsed))
        {
            utc = parsed.ToUniversalTime();
            return true;
        }
        utc = DateTimeOffset.MinValue;
        return false;
    }

    public static string NormalizeGameName(string? gameName) =>
        string.IsNullOrWhiteSpace(gameName) ? "Desktop" : gameName.Trim();

    public static List<RecordingEntryDto> FilterAndSortNewestFirst(
        IEnumerable<RecordingEntryDto> entries,
        bool sessionsOnly = false,
        bool clipsOnly = false,
        string? selectedGame = null,
        string? searchQuery = null)
    {
        var query = (searchQuery ?? string.Empty).Trim();
        bool filterByGame = !string.IsNullOrWhiteSpace(selectedGame)
            && !string.Equals(selectedGame, "All Games", StringComparison.OrdinalIgnoreCase);

        return entries
            .Where(e =>
            {
                if (clipsOnly && !e.IsClip) return false;
                if (sessionsOnly && e.IsClip) return false;
                if (filterByGame &&
                    !string.Equals(NormalizeGameName(e.GameName), selectedGame, StringComparison.OrdinalIgnoreCase))
                    return false;
                if (!string.IsNullOrEmpty(query))
                {
                    return NormalizeGameName(e.GameName).Contains(query, StringComparison.OrdinalIgnoreCase)
                        || e.FileName.Contains(query, StringComparison.OrdinalIgnoreCase);
                }
                return true;
            })
            .OrderByDescending(ParseSortTimestampUtc)
            .ThenByDescending(e => e.Id)
            .ThenByDescending(e => e.FilePath ?? string.Empty, StringComparer.OrdinalIgnoreCase)
            .ToList();
    }
}
