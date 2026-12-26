using System.Runtime.InteropServices;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Interop;
using System.Windows.Media;
using System.Windows.Threading;
using GameRecorder.App.Models;
using GameRecorder.App.Services;

namespace GameRecorder.App;

public partial class MainWindow : Window
{
    private readonly EngineClient _client = new();
    private readonly DispatcherTimer _statusTimer;
    private EngineStatusDto? _lastStatus;
    private string? _lastSeenBannerMsg;
    private bool _engineConnected;
    private int _pollTick;

    [DllImport("dwmapi.dll")]
    private static extern int DwmSetWindowAttribute(IntPtr hwnd, int attr, ref int attrValue, int attrSize);

    public MainWindow()
    {
        InitializeComponent();
        LibraryViewHost.AttachClient(_client);
        ViewerViewHost.AttachClient(_client);
        PlaytimeViewHost.AttachClient(_client);
        SettingsViewHost.AttachClient(_client);

        LibraryViewHost.OpenInViewerRequested += OnOpenInViewerRequested;
        ViewerViewHost.ClipExported += async () => await LibraryViewHost.RefreshAsync(true);
        SettingsViewHost.ConfigSaved += async _ => await RefreshStatusOnceAsync();

        _statusTimer = new DispatcherTimer { Interval = TimeSpan.FromMilliseconds(350) };
        _statusTimer.Tick += StatusTimer_Tick;

        SourceInitialized += (_, _) => EnableDarkTitleBar();
        Loaded += MainWindow_Loaded;
        Closing += MainWindow_Closing;
    }

    private void EnableDarkTitleBar()
    {
        var hwnd = new WindowInteropHelper(this).Handle;
        if (hwnd == IntPtr.Zero) return;
        int dark = 1;
        _ = DwmSetWindowAttribute(hwnd, 20, ref dark, sizeof(int));
    }

    private async void MainWindow_Loaded(object sender, RoutedEventArgs e)
    {
        EngineConnText.Text = "Starting engine...";
        _engineConnected = await _client.EnsureEngineRunningAsync();
        if (_engineConnected)
        {
            EngineConnText.Text = "Engine connected (Tray)";
            await RefreshStatusOnceAsync();
            await LibraryViewHost.RefreshAsync(true);
            await PlaytimeViewHost.RefreshAsync();
            await SettingsViewHost.LoadAsync();
        }
        else
        {
            EngineConnText.Text = "Engine offline";
            ShowAlert("Could not reach recorder-engine.exe. Make sure it is located next to GameRecorder.exe.");
        }
        _statusTimer.Start();
    }

    private void MainWindow_Closing(object? sender, System.ComponentModel.CancelEventArgs e)
    {
        _statusTimer.Stop();
        ViewerViewHost.StopPlayback();
        // Intentionally does NOT stop recorder-engine.exe: background capture stays alive in system tray.
    }

    private async void StatusTimer_Tick(object? sender, EventArgs e)
    {
        await RefreshStatusOnceAsync();
        _pollTick++;
        // Periodically refresh thumbnails / newly saved recordings every ~5s when viewing Library.
        if (_pollTick % 15 == 0 && LibraryViewHost.Visibility == Visibility.Visible)
        {
            await LibraryViewHost.RefreshAsync(false);
        }
    }

    private async Task RefreshStatusOnceAsync()
    {
        try
        {
            var st = await _client.GetStatusAsync();
            _lastStatus = st;
            if (!_engineConnected)
            {
                _engineConnected = true;
                EngineConnText.Text = "Engine connected (Tray)";
            }
            ApplyStatusToChrome(st);
        }
        catch
        {
            if (_engineConnected)
            {
                _engineConnected = false;
                EngineConnText.Text = "Reconnecting...";
            }
        }
    }

    private void ApplyStatusToChrome(EngineStatusDto st)
    {
        var crimson = (Brush)FindResource("CrimsonBrightBrush");
        var emerald = (Brush)FindResource("EmeraldBrush");
        var amber = (Brush)FindResource("AmberBrush");
        var muted = (Brush)FindResource("TextSecondaryBrush");

        if (st.IsRecording)
        {
            BrandStatusDot.Fill = crimson;
            LiveDot.Fill = crimson;
            var elapsed = TimeSpan.FromSeconds(Math.Max(0, st.ElapsedSecs));
            var elapsedStr = elapsed.TotalHours >= 1 ? elapsed.ToString(@"hh\:mm\:ss") : elapsed.ToString(@"mm\:ss");
            LiveStatusLabel.Text = st.ActiveGameName != null
                ? $"REC GAME: {st.ActiveGameName.ToUpperInvariant()}  •  {elapsedStr}"
                : $"REC DESKTOP  •  {elapsedStr}";
            LiveDetailLabel.Text = $"{st.Width}x{st.Height} {st.Fps}fps • {st.EncoderName ?? "HW"} • {st.AudioTracks} Tracks";
            StartStopBtn.Content = "Stop Recording";
        }
        else if (st.State is "paused_storage" or "paused_system")
        {
            BrandStatusDot.Fill = amber;
            LiveDot.Fill = amber;
            LiveStatusLabel.Text = st.State == "paused_storage" ? "PAUSED — STORAGE ALERT" : "PAUSED — SYSTEM";
            LiveDetailLabel.Text = st.LastWarning ?? "Waiting to resume";
            StartStopBtn.Content = "Start Desktop Rec";
        }
        else
        {
            BrandStatusDot.Fill = muted;
            LiveDot.Fill = emerald;
            LiveStatusLabel.Text = "READY — WATCHING FOR GAMES";
            LiveDetailLabel.Text = $"{st.Width}x{st.Height} {st.Fps}fps • Auto-detect active";
            StartStopBtn.Content = "Start Desktop Rec";
        }

        // Audio level meters (tracks 1..4 = Mic, Game, Voice, Desktop)
        if (st.AudioLevels?.Peak?.Length >= 5)
        {
            MeterMic.Width = Math.Max(1, Math.Min(24, st.AudioLevels.Peak[1] * 24.0));
            MeterGame.Width = Math.Max(1, Math.Min(24, st.AudioLevels.Peak[2] * 24.0));
            MeterVoice.Width = Math.Max(1, Math.Min(24, st.AudioLevels.Peak[3] * 24.0));
            MeterDesk.Width = Math.Max(1, Math.Min(24, st.AudioLevels.Peak[4] * 24.0));
        }

        QuickDesktopToggle.IsChecked = st.DesktopFallbackEnabled;
        QuickOverlaysToggle.IsChecked = st.IncludeThirdPartyOverlays;
        QuickKeysToggle.IsChecked = st.KeyboardOnScreen || st.KeyboardBurnIn;

        // Sidebar meters
        SidebarReplayText.Text = $"{st.ReplayBufferSecs:F0}s • {st.ReplayBufferMb:F1} MB";
        double rbFrac = st.ReplayBufferCapMb > 0 ? Math.Clamp(st.ReplayBufferMb / st.ReplayBufferCapMb, 0, 1) : 0;
        ReplayFillBar.Width = Math.Max(2, rbFrac * 176.0);

        SidebarStorageText.Text = st.Storage.UsedSummary;
        StorageFillBar.Width = Math.Max(2, st.Storage.UsedRatio * 176.0);
        SidebarDriveFreeText.Text = st.Storage.DriveFreeSummary;
        LibraryViewHost.SetOutputFolder(st.Storage.OutputDir);

        var bannerMsg = st.Storage.Warning ?? st.LastWarning ?? st.LastNotification;
        if (!string.IsNullOrWhiteSpace(bannerMsg) && bannerMsg != _lastSeenBannerMsg)
        {
            _lastSeenBannerMsg = bannerMsg;
            ShowAlert(bannerMsg);
        }
    }

    private void ShowAlert(string message)
    {
        AlertBannerText.Text = message;
        AlertBanner.Visibility = Visibility.Visible;
    }

    private void DismissAlert_Click(object sender, RoutedEventArgs e)
    {
        AlertBanner.Visibility = Visibility.Collapsed;
    }

    private async void Nav_Checked(object sender, RoutedEventArgs e)
    {
        if (!IsLoaded || sender is not RadioButton rb) return;
        var tag = rb.Tag?.ToString() ?? "library";
        await SwitchPageAsync(tag);
    }

    public async Task SwitchPageAsync(string pageTag)
    {
        if (pageTag != "viewer")
            ViewerViewHost.StopPlayback();

        LibraryViewHost.Visibility = pageTag == "library" ? Visibility.Visible : Visibility.Collapsed;
        ViewerViewHost.Visibility = pageTag == "viewer" ? Visibility.Visible : Visibility.Collapsed;
        PlaytimeViewHost.Visibility = pageTag == "playtime" ? Visibility.Visible : Visibility.Collapsed;
        SettingsViewHost.Visibility = pageTag == "settings" ? Visibility.Visible : Visibility.Collapsed;

        switch (pageTag)
        {
            case "library":
                NavLibrary.IsChecked = true;
                await LibraryViewHost.RefreshAsync(true);
                break;
            case "viewer":
                NavViewer.IsChecked = true;
                break;
            case "playtime":
                NavPlaytime.IsChecked = true;
                await PlaytimeViewHost.RefreshAsync();
                break;
            case "settings":
                NavSettings.IsChecked = true;
                await SettingsViewHost.LoadAsync();
                break;
        }
    }

    private async void OnOpenInViewerRequested(RecordingEntryDto entry)
    {
        await SwitchPageAsync("viewer");
        await ViewerViewHost.LoadRecordingAsync(entry);
    }

    private async void StartStop_Click(object sender, RoutedEventArgs e)
    {
        try
        {
            if (_lastStatus?.IsRecording == true)
                await _client.StopRecordingAsync();
            else
                await _client.StartDesktopRecordingAsync();
            await RefreshStatusOnceAsync();
        }
        catch (Exception ex)
        {
            ShowAlert(ex.Message);
        }
    }

    private async void QuickDesktop_Click(object sender, RoutedEventArgs e)
    {
        try { await _client.ToggleDesktopModeAsync(); await RefreshStatusOnceAsync(); }
        catch (Exception ex) { ShowAlert(ex.Message); }
    }

    private async void QuickOverlays_Click(object sender, RoutedEventArgs e)
    {
        try { await _client.ToggleOverlaysAsync(); await RefreshStatusOnceAsync(); }
        catch (Exception ex) { ShowAlert(ex.Message); }
    }

    private async void QuickKeys_Click(object sender, RoutedEventArgs e)
    {
        try { await _client.ToggleKeyboardOnScreenAsync(); await RefreshStatusOnceAsync(); }
        catch (Exception ex) { ShowAlert(ex.Message); }
    }

    private async void SaveClip_Click(object sender, RoutedEventArgs e)
    {
        if (sender is not Button btn || !uint.TryParse(btn.Tag?.ToString(), out uint secs)) return;
        try
        {
            await _client.SaveClipAsync(secs);
            ShowAlert($"Saving last {secs}s clip to Clips folder...");
        }
        catch (Exception ex)
        {
            ShowAlert($"Clip unavailable: {ex.Message}");
        }
    }
}
