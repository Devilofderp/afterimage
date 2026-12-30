using System.Globalization;
using System.IO;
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

    public static string NormalizePathKey(string? path)
    {
        if (string.IsNullOrWhiteSpace(path))
            return string.Empty;

        var normalized = path.Trim().Replace('/', '\\');
        if (normalized.StartsWith(@"\\?\", StringComparison.Ordinal))
            normalized = normalized[4..];
        return normalized.ToLowerInvariant();
    }

    public static bool PathsEqual(string? a, string? b)
    {
        var ka = NormalizePathKey(a);
        if (ka.Length == 0) return false;
        var kb = NormalizePathKey(b);
        return kb.Length > 0 && string.Equals(ka, kb, StringComparison.OrdinalIgnoreCase);
    }

    public static bool MatchesLiveRecordingFilter(
        string? activeGameName,
        string? activeFilePath,
        bool sessionsOnly = false,
        bool clipsOnly = false,
        string? selectedGame = null,
        string? searchQuery = null)
    {
        // Live recordings are active sessions, never clips.
        if (clipsOnly) return false;

        var normalizedGame = NormalizeGameName(activeGameName);
        bool filterByGame = !string.IsNullOrWhiteSpace(selectedGame)
            && !string.Equals(selectedGame, "All Games", StringComparison.OrdinalIgnoreCase);
        if (filterByGame &&
            !string.Equals(normalizedGame, selectedGame, StringComparison.OrdinalIgnoreCase))
        {
            return false;
        }

        var query = (searchQuery ?? string.Empty).Trim();
        if (!string.IsNullOrEmpty(query))
        {
            var fileName = string.IsNullOrWhiteSpace(activeFilePath)
                ? string.Empty
                : Path.GetFileName(activeFilePath);
            return normalizedGame.Contains(query, StringComparison.OrdinalIgnoreCase)
                || fileName.Contains(query, StringComparison.OrdinalIgnoreCase);
        }

        return true;
    }

    public static List<RecordingEntryDto> FilterAndSortNewestFirst(
        IEnumerable<RecordingEntryDto> entries,
        bool sessionsOnly = false,
        bool clipsOnly = false,
        string? selectedGame = null,
        string? searchQuery = null,
        string? excludeFilePath = null)
    {
        var query = (searchQuery ?? string.Empty).Trim();
        bool filterByGame = !string.IsNullOrWhiteSpace(selectedGame)
            && !string.Equals(selectedGame, "All Games", StringComparison.OrdinalIgnoreCase);
        bool hasExcludePath = !string.IsNullOrWhiteSpace(excludeFilePath);

        return entries
            .Where(e =>
            {
                if (hasExcludePath && PathsEqual(e.FilePath, excludeFilePath)) return false;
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
