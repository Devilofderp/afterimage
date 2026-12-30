using System.Runtime.InteropServices;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;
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
    private readonly CancellationTokenSource _lifecycleCts = new();
    private EngineStatusDto? _lastStatus;
    private string? _lastSeenBannerMsg;
    private bool _engineConnected;
    private bool _isShuttingDown;
    private bool _showingOfflineAlert;
    private int _consecutiveConnFailures;
    private int _pollTick;
    private bool _isViewerFullscreen;
    private WindowStyle _savedWindowStyle = WindowStyle.SingleBorderWindow;
    private ResizeMode _savedResizeMode = ResizeMode.CanResize;
    private WindowState _savedWindowState = WindowState.Normal;
    private Rect _savedWindowBounds;
    private bool _savedAlertWasVisible;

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
        ViewerViewHost.FullscreenToggleRequested += SetViewerFullscreen;
        ViewerViewHost.EscapePressed += () =>
        {
            if (_isViewerFullscreen)
                SetViewerFullscreen(false);
        };
        SettingsViewHost.ConfigSaved += async _ => await RefreshStatusOnceAsync();

        _statusTimer = new DispatcherTimer { Interval = TimeSpan.FromMilliseconds(350) };
        _statusTimer.Tick += StatusTimer_Tick;

        SourceInitialized += (_, _) => EnableDarkTitleBar();
        Loaded += MainWindow_Loaded;
        Closing += MainWindow_Closing;
        PreviewKeyDown += MainWindow_PreviewKeyDown;
        Activated += (_, _) => UpdateLibraryFocusState();
        Deactivated += (_, _) => UpdateLibraryFocusState();
        StateChanged += (_, _) => UpdateLibraryFocusState();
        IsVisibleChanged += (_, _) => UpdateLibraryFocusState();
    }

    private void UpdateLibraryFocusState()
    {
        bool focusedAndVisible = !_isShuttingDown
            && IsActive
            && IsVisible
            && WindowState != WindowState.Minimized
            && LibraryViewHost.Visibility == Visibility.Visible;
        LibraryViewHost.SetWindowFocused(focusedAndVisible);
    }

    private void EnableDarkTitleBar()
    {
        var hwnd = new WindowInteropHelper(this).Handle;
        if (hwnd == IntPtr.Zero) return;
        int dark = 1;
        _ = DwmSetWindowAttribute(hwnd, 20, ref dark, sizeof(int));
    }

    public void PrepareForAppExit()
    {
        if (_isViewerFullscreen)
            SetViewerFullscreen(false);
        _isShuttingDown = true;
        _statusTimer.Stop();
        try { _lifecycleCts.Cancel(); } catch { }
        ViewerViewHost.StopPlayback();
    }

    private void MainWindow_PreviewKeyDown(object sender, KeyEventArgs e)
    {
        if (e.Key == Key.Escape && _isViewerFullscreen)
        {
            SetViewerFullscreen(false);
            e.Handled = true;
        }
    }

    public void SetViewerFullscreen(bool enable)
    {
        if (_isViewerFullscreen == enable) return;
        _isViewerFullscreen = enable;

        if (enable)
        {
            _savedWindowStyle = WindowStyle;
            _savedResizeMode = ResizeMode;
            _savedWindowState = WindowState;
            _savedWindowBounds = WindowState == WindowState.Normal
                ? new Rect(Left, Top, Width, Height)
                : RestoreBounds;
            _savedAlertWasVisible = AlertBanner.Visibility == Visibility.Visible;

            SidebarColumn.Width = new GridLength(0);
            SidebarBorder.Visibility = Visibility.Collapsed;
            TopStatusBarBorder.Visibility = Visibility.Collapsed;
            AlertBanner.Visibility = Visibility.Collapsed;
            RightContentGrid.Margin = new Thickness(0);
            ViewerViewHost.SetFullscreenMode(true);

            // Step Maximized -> Normal -> WindowStyle=None -> Maximized so Windows covers the taskbar cleanly.
            if (WindowState == WindowState.Maximized)
            {
                WindowState = WindowState.Normal;
            }
            WindowStyle = WindowStyle.None;
            ResizeMode = ResizeMode.NoResize;
            WindowState = WindowState.Maximized;
        }
        else
        {
            SidebarColumn.Width = new GridLength(196);
            SidebarBorder.Visibility = Visibility.Visible;
            TopStatusBarBorder.Visibility = Visibility.Visible;
            AlertBanner.Visibility = _savedAlertWasVisible ? Visibility.Visible : Visibility.Collapsed;
            RightContentGrid.Margin = new Thickness(14, 10, 14, 12);
            ViewerViewHost.SetFullscreenMode(false);

            WindowState = WindowState.Normal;
            WindowStyle = _savedWindowStyle;
            ResizeMode = _savedResizeMode;
            if (_savedWindowBounds.Width > 100 && _savedWindowBounds.Height > 100)
            {
                Left = _savedWindowBounds.Left;
                Top = _savedWindowBounds.Top;
                Width = _savedWindowBounds.Width;
                Height = _savedWindowBounds.Height;
            }
            if (_savedWindowState == WindowState.Maximized)
            {
                WindowState = WindowState.Maximized;
            }
        }
    }

    private async void MainWindow_Loaded(object sender, RoutedEventArgs e)
    {
        UpdateLibraryFocusState();
        try
        {
            _engineConnected = await _client.EnsureEngineRunningAsync(_lifecycleCts.Token);
        }
        catch (OperationCanceledException)
        {
            return;
        }
        if (_isShuttingDown) return;

        if (_engineConnected)
        {
            _showingOfflineAlert = false;
            _consecutiveConnFailures = 0;
            await RefreshStatusOnceAsync();
            if (_isShuttingDown) return;
            await LibraryViewHost.RefreshAsync(true);
            await PlaytimeViewHost.RefreshAsync();
            await SettingsViewHost.LoadAsync();
        }
        else
        {
            _showingOfflineAlert = true;
            ShowAlert("Could not reach afterimage-engine.exe. Make sure it is located next to Afterimage.exe.");
        }
        if (!_isShuttingDown)
        {
            _statusTimer.Start();
        }
    }

    private void MainWindow_Closing(object? sender, System.ComponentModel.CancelEventArgs e)
    {
        if (_isViewerFullscreen)
            SetViewerFullscreen(false);
        _isShuttingDown = true;
        _statusTimer.Stop();
        LibraryViewHost.SetWindowFocused(false);
        try { _lifecycleCts.Cancel(); } catch { }
        ViewerViewHost.StopPlayback();
        // Intentionally does NOT stop afterimage-engine.exe: background capture stays alive in system tray.
    }

    private async void StatusTimer_Tick(object? sender, EventArgs e)
    {
        if (_isShuttingDown) return;
        await RefreshStatusOnceAsync();
        if (_isShuttingDown) return;
        _pollTick++;
        // Periodically refresh thumbnails / newly saved recordings every ~5s when viewing Library.
        if (_pollTick % 15 == 0 && LibraryViewHost.Visibility == Visibility.Visible)
        {
            await LibraryViewHost.RefreshAsync(false);
        }
    }

    private async Task RefreshStatusOnceAsync()
    {
        if (_isShuttingDown) return;
        try
        {
            var st = await _client.GetStatusAsync(_lifecycleCts.Token);
            if (_isShuttingDown) return;
            _lastStatus = st;
            _consecutiveConnFailures = 0;
            if (!_engineConnected)
            {
                _engineConnected = true;
            }
            if (_showingOfflineAlert)
            {
                _showingOfflineAlert = false;
                AlertBanner.Visibility = Visibility.Collapsed;
            }
            ApplyStatusToChrome(st);
        }
        catch (OperationCanceledException)
        {
            // Normal during app shutdown.
        }
        catch
        {
            if (_isShuttingDown) return;
            _consecutiveConnFailures++;
            if (_consecutiveConnFailures >= 3 && !_showingOfflineAlert)
            {
                _engineConnected = false;
                _showingOfflineAlert = true;
                ShowAlert("Could not reach afterimage-engine.exe. Trying to reconnect...");
            }
        }
    }

    private void ApplyStatusToChrome(EngineStatusDto st)
    {
        var crimson = (Brush)FindResource("CrimsonBrightBrush");
        var crimsonGlow = (Brush)FindResource("CrimsonGlowBgBrush");
        var emerald = (Brush)FindResource("EmeraldBrush");
        var amber = (Brush)FindResource("AmberBrush");
        var elevated = (Brush)FindResource("BgElevatedBrush");
        var crisp = (Brush)FindResource("BorderCrispBrush");
        var idleTileBorder = new LinearGradientBrush(
            new GradientStopCollection
            {
                new(Color.FromRgb(100, 116, 152), 0.0),
                new(Color.FromRgb(55, 66, 93), 0.5),
                new(Color.FromRgb(34, 41, 61), 1.0),
            },
            new Point(0, 0),
            new Point(0, 1));
        var idleCoralDot = new SolidColorBrush(Color.FromRgb(244, 63, 94));

        if (st.IsRecording)
        {
            BrandTileBorder.Stroke = crimson;
            BrandStatusDot.Fill = crimson;
            LiveDot.Fill = crimson;
            StatusPillBorder.Background = crimsonGlow;
            StatusPillBorder.BorderBrush = crimson;
            var elapsed = TimeSpan.FromSeconds(Math.Max(0, st.ElapsedSecs));
            var elapsedStr = elapsed.TotalHours >= 1 ? elapsed.ToString(@"hh\:mm\:ss") : elapsed.ToString(@"mm\:ss");
            LiveStatusLabel.Text = st.ActiveGameName != null
                ? $"REC • {st.ActiveGameName.ToUpperInvariant()} • {elapsedStr}"
                : $"REC DESKTOP • {elapsedStr}";
            LiveDetailLabel.Text = $"{st.Width}x{st.Height} {st.Fps}fps • {st.EncoderName ?? "HW"} • {st.AudioTracks} tracks";
            StartStopBtn.Content = "Stop Recording";
        }
        else if (st.State is "paused_storage" or "paused_system")
        {
            BrandTileBorder.Stroke = amber;
            BrandStatusDot.Fill = amber;
            LiveDot.Fill = amber;
            StatusPillBorder.Background = elevated;
            StatusPillBorder.BorderBrush = amber;
            LiveStatusLabel.Text = st.State == "paused_storage" ? "PAUSED • STORAGE" : "PAUSED • SYSTEM";
            LiveDetailLabel.Text = st.LastWarning ?? "Waiting to resume";
            StartStopBtn.Content = "Record Desktop";
        }
        else
        {
            BrandTileBorder.Stroke = idleTileBorder;
            BrandStatusDot.Fill = idleCoralDot;
            LiveDot.Fill = emerald;
            StatusPillBorder.Background = elevated;
            StatusPillBorder.BorderBrush = crisp;
            LiveStatusLabel.Text = "READY";
            LiveDetailLabel.Text = $"{st.Width}x{st.Height} {st.Fps}fps • Watching for games";
            StartStopBtn.Content = "Record Desktop";
        }

        // Sidebar meters
        SidebarReplayText.Text = $"{st.ReplayBufferSecs:F0}s • {st.ReplayBufferMb:F1} MB";
        double rbFrac = st.ReplayBufferCapMb > 0 ? Math.Clamp(st.ReplayBufferMb / st.ReplayBufferCapMb, 0, 1) : 0;
        ReplayFillBar.Width = Math.Max(2, rbFrac * 154.0);

        SidebarStorageText.Text = st.Storage.UsedSummary;
        StorageFillBar.Width = Math.Max(2, st.Storage.UsedRatio * 154.0);
        SidebarDriveFreeText.Text = st.Storage.DriveFreeSummary;
        LibraryViewHost.SetOutputFolder(st.Storage.OutputDir);
        LibraryViewHost.UpdateLiveRecordingStatus(st);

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
        if (_isViewerFullscreen)
        {
            _savedAlertWasVisible = true;
            return;
        }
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
        {
            if (_isViewerFullscreen)
                SetViewerFullscreen(false);
            ViewerViewHost.StopPlayback();
        }

        LibraryViewHost.Visibility = pageTag == "library" ? Visibility.Visible : Visibility.Collapsed;
        ViewerViewHost.Visibility = pageTag == "viewer" ? Visibility.Visible : Visibility.Collapsed;
        PlaytimeViewHost.Visibility = pageTag == "playtime" ? Visibility.Visible : Visibility.Collapsed;
        SettingsViewHost.Visibility = pageTag == "settings" ? Visibility.Visible : Visibility.Collapsed;
        UpdateLibraryFocusState();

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
            bool wasRecording = _lastStatus?.IsRecording == true;
            if (wasRecording)
                await _client.StopRecordingAsync();
            else
                await _client.StartDesktopRecordingAsync();

            await RefreshStatusOnceAsync();

            // When starting manual desktop recording, CaptureWorker initializes on the next engine tick (~20-100ms).
            // Poll briefly so the live slot appears immediately without waiting for the 350ms timer.
            if (!wasRecording)
            {
                for (int i = 0; i < 6 && !_isShuttingDown && _lastStatus?.IsRecording != true; i++)
                {
                    await Task.Delay(100, _lifecycleCts.Token);
                    await RefreshStatusOnceAsync();
                }
            }
        }
        catch (OperationCanceledException)
        {
        }
        catch (Exception ex)
        {
            ShowAlert(ex.Message);
        }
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
