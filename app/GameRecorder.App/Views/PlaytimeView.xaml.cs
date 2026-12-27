using System.Windows;
using System.Windows.Controls;
using GameRecorder.App.Models;
using GameRecorder.App.Services;

namespace GameRecorder.App.Views;

public partial class PlaytimeView : UserControl
{
    private EngineClient? _client;

    public sealed class GameStatRowVm
    {
        public required GamePlaytimeStatDto Stat { get; init; }
        public double TotalRatio { get; init; }
        public double FocusedRatio { get; init; }
        public string SessionCountShort => $"{Stat.SessionCount}x";
        public string RowTooltip => $"{Stat.Name} ({Stat.ExeName}) • {Stat.SessionCount} session{(Stat.SessionCount == 1 ? "" : "s")} • {Stat.FocusedPercentText}";
        public string ShortLastPlayed =>
            DateTimeOffset.TryParse(Stat.LastPlayedAt, out var dt)
                ? dt.LocalDateTime.ToString("MMM dd, yyyy")
                : Stat.LastPlayedAt;
    }

    public PlaytimeView()
    {
        InitializeComponent();
    }

    public void AttachClient(EngineClient client)
    {
        _client = client;
    }

    public async Task RefreshAsync()
    {
        if (_client == null) return;
        try
        {
            var data = await _client.GetPlaytimeStatsAsync();
            long totalSecs = data.Games.Sum(g => g.TotalSeconds);
            long focusedSecs = data.Games.Sum(g => g.FocusedSeconds);
            long sessions = data.Games.Sum(g => g.SessionCount);

            KpiTotalTime.Text = GamePlaytimeStatDto.FormatSeconds(totalSecs);
            KpiFocusedInline.Text = totalSecs > 0 ? $"({GamePlaytimeStatDto.FormatSeconds(focusedSecs)} focused)" : "";
            KpiGamesCount.Text = data.Games.Count.ToString();
            KpiSessionsCount.Text = sessions.ToString();

            long maxSecs = Math.Max(1, data.Games.Select(g => g.TotalSeconds).DefaultIfEmpty(1).Max());
            var rows = data.Games.Select(g =>
            {
                double totalRatio = Math.Clamp((double)g.TotalSeconds / maxSecs, 0.02, 1.0);
                double focusedRatio = Math.Clamp((double)g.FocusedSeconds / maxSecs, 0.0, totalRatio);
                return new GameStatRowVm
                {
                    Stat = g,
                    TotalRatio = totalRatio,
                    FocusedRatio = focusedRatio,
                };
            }).ToList();

            GamesList.ItemsSource = rows;
            EmptyGamesText.Visibility = rows.Count == 0 ? Visibility.Visible : Visibility.Collapsed;
            RecentSessionsList.ItemsSource = data.RecentSessions.Take(12).ToList();
            RecentSessionsCard.Visibility = data.RecentSessions.Count > 0 ? Visibility.Visible : Visibility.Collapsed;
        }
        catch
        {
        }
    }

    private async void Refresh_Click(object sender, RoutedEventArgs e) => await RefreshAsync();
}
