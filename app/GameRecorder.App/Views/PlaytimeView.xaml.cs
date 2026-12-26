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
        public double TotalBarWidth { get; init; }
        public double FocusedBarWidth { get; init; }
        public string Subtitle => $"{Stat.SessionCount} session{(Stat.SessionCount == 1 ? "" : "s")} • {Stat.ExeName}";
        public string FocusedSubLabel => $"Focused: {Stat.FormattedFocused}";
        public string LastPlayedLabel => $"Last: {Stat.FormattedLastPlayed}";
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
            KpiFocusedTime.Text = GamePlaytimeStatDto.FormatSeconds(focusedSecs);
            KpiGamesCount.Text = data.Games.Count.ToString();
            KpiSessionsCount.Text = sessions.ToString();

            long maxSecs = Math.Max(1, data.Games.Select(g => g.TotalSeconds).DefaultIfEmpty(1).Max());
            const double maxBarPx = 280.0;
            var rows = data.Games.Select(g =>
            {
                double totalW = Math.Max(6.0, (double)g.TotalSeconds / maxSecs * maxBarPx);
                double focusedW = Math.Clamp((double)g.FocusedSeconds / maxSecs * maxBarPx, 0, totalW);
                return new GameStatRowVm
                {
                    Stat = g,
                    TotalBarWidth = totalW,
                    FocusedBarWidth = focusedW,
                };
            }).ToList();

            GamesList.ItemsSource = rows;
            EmptyGamesText.Visibility = rows.Count == 0 ? Visibility.Visible : Visibility.Collapsed;
            RecentSessionsList.ItemsSource = data.RecentSessions;
        }
        catch
        {
        }
    }

    private async void Refresh_Click(object sender, RoutedEventArgs e) => await RefreshAsync();
}
