using System.IO;
using System.Text;

namespace GameRecorder.App.Services;

/// <summary>
/// Pure helper math for Viewer video click detection, draggable In/Out trim handles,
/// clip duration formatting, and standalone MP4 export filename generation.
/// </summary>
public static class ViewerTrimMath
{
    public const double MinTrimSpanSecs = 0.1;

    public static bool IsClickWithinThreshold(
        int startX,
        int startY,
        int endX,
        int endY,
        int maxMovementPx = 6)
    {
        if (maxMovementPx <= 0) return startX == endX && startY == endY;
        long dx = endX - startX;
        long dy = endY - startY;
        return (dx * dx + dy * dy) < (long)maxMovementPx * maxMovementPx;
    }

    public static double PixelToSeconds(double pixelX, double trackWidth, double durationSecs)
    {
        if (!double.IsFinite(pixelX) || !double.IsFinite(trackWidth) || !double.IsFinite(durationSecs)
            || trackWidth <= 0.0 || durationSecs <= 0.0)
        {
            return 0.0;
        }
        double frac = Math.Clamp(pixelX / trackWidth, 0.0, 1.0);
        return frac * durationSecs;
    }

    public static double SecondsToPixel(double seconds, double trackWidth, double durationSecs)
    {
        if (!double.IsFinite(seconds) || !double.IsFinite(trackWidth) || !double.IsFinite(durationSecs)
            || trackWidth <= 0.0 || durationSecs <= 0.0)
        {
            return 0.0;
        }
        double frac = Math.Clamp(seconds / durationSecs, 0.0, 1.0);
        return frac * trackWidth;
    }

    public static (double InSecs, double OutSecs) ClampTrimIn(
        double candidateIn,
        double currentOut,
        double durationSecs,
        double minSpanSecs = MinTrimSpanSecs)
    {
        double dur = Math.Max(0.05, durationSecs);
        double span = Math.Min(Math.Max(0.05, minSpanSecs), dur);
        double clampedOut = Math.Clamp(currentOut, span, dur);
        double clampedIn = Math.Clamp(candidateIn, 0.0, Math.Max(0.0, clampedOut - span));
        return (clampedIn, clampedOut);
    }

    public static (double InSecs, double OutSecs) ClampTrimOut(
        double candidateOut,
        double currentIn,
        double durationSecs,
        double minSpanSecs = MinTrimSpanSecs)
    {
        double dur = Math.Max(0.05, durationSecs);
        double span = Math.Min(Math.Max(0.05, minSpanSecs), dur);
        double clampedIn = Math.Clamp(currentIn, 0.0, Math.Max(0.0, dur - span));
        double clampedOut = Math.Clamp(candidateOut, Math.Min(dur, clampedIn + span), dur);
        return (clampedIn, clampedOut);
    }

    public static string FormatTimeCompact(double secs)
    {
        var ts = TimeSpan.FromSeconds(Math.Max(0, double.IsFinite(secs) ? secs : 0));
        int tenths = ts.Milliseconds / 100;
        return ts.TotalHours >= 1
            ? $"{(int)ts.TotalHours}:{ts.Minutes:D2}:{ts.Seconds:D2}.{tenths}"
            : $"{ts.Minutes:D2}:{ts.Seconds:D2}.{tenths}";
    }

    public static string FormatClipDurationLabel(double clipSecs)
    {
        double s = Math.Max(0.0, double.IsFinite(clipSecs) ? clipSecs : 0.0);
        if (s >= 60.0)
            return FormatTimeCompact(s);
        return $"{s:F1}s";
    }

    public static string FormatClipSelectionSummary(double trimInSecs, double trimOutSecs)
    {
        double dur = Math.Max(0.0, trimOutSecs - trimInSecs);
        return $"Clip: {FormatTimeCompact(trimInSecs)} – {FormatTimeCompact(trimOutSecs)} ({FormatClipDurationLabel(dur)})";
    }

    public static string BuildDefaultExportFileName(string? gameName, double trimInSecs, double trimOutSecs)
    {
        string raw = string.IsNullOrWhiteSpace(gameName) ? "Clip" : gameName.Trim();
        var invalid = Path.GetInvalidFileNameChars();
        var sb = new StringBuilder(raw.Length);
        foreach (char c in raw)
        {
            if (Array.IndexOf(invalid, c) >= 0 || char.IsWhiteSpace(c))
                sb.Append('_');
            else
                sb.Append(c);
        }
        string safe = sb.ToString().Trim('_');
        if (string.IsNullOrEmpty(safe)) safe = "Clip";
        int durSecs = Math.Max(1, (int)Math.Round(Math.Max(0.0, trimOutSecs - trimInSecs)));
        return $"{safe}_clip_{durSecs}s.mp4";
    }
}
