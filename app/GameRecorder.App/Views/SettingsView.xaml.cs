using System.Collections.ObjectModel;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;
using GameRecorder.App.Models;
using GameRecorder.App.Services;
using Microsoft.Win32;

namespace GameRecorder.App.Views;

public partial class SettingsView : UserControl
{
    private EngineClient? _client;
    private RecorderConfigDto _config = new();
    private HardwareProbeDto? _hardware;
    private AudioDevicesResponseDto? _audioDevices;
    private ObservableCollection<string> _voiceApps = new();
    private ObservableCollection<string> _customFolders = new();
    private ObservableCollection<string> _alwaysList = new();
    private ObservableCollection<string> _neverList = new();
    private ObservableCollection<ClipHotkeyBindingDto> _hotkeys = new();
    private bool _loading;

    public event Action<RecorderConfigDto>? ConfigSaved;

    public SettingsView()
    {
        InitializeComponent();
        VoiceAppsList.ItemsSource = _voiceApps;
        CustomFoldersList.ItemsSource = _customFolders;
        AlwaysList.ItemsSource = _alwaysList;
        NeverList.ItemsSource = _neverList;
        HotkeysList.ItemsSource = _hotkeys;
    }

    public void AttachClient(EngineClient client) => _client = client;

    public async Task LoadAsync()
    {
        if (_client == null) return;
        _loading = true;
        try
        {
            var cfgTask = _client.GetConfigAsync();
            var hwTask = _client.ProbeHardwareAsync(false);
            var audTask = _client.ListAudioDevicesAsync();
            var winTask = _client.ListWindowsAsync();
            await Task.WhenAll(cfgTask, hwTask, audTask, winTask);

            _config = cfgTask.Result;
            _hardware = hwTask.Result;
            _audioDevices = audTask.Result;

            PopulateHardwareUi();
            PopulateAudioDevicesUi();
            PopulateRunningWindowsUi(winTask.Result);
            BindConfigToUi(_config);
            SaveFeedbackText.Text = "Settings loaded from engine.";
        }
        catch (Exception ex)
        {
            SaveFeedbackText.Text = $"Failed to load settings: {ex.Message}";
        }
        finally
        {
            _loading = false;
        }
    }

    private void PopulateHardwareUi()
    {
        if (_hardware == null) return;
        GpuBannerTitle.Text = $"{_hardware.AdapterName} ({_hardware.DedicatedVramMb:N0} MiB VRAM)";

        var availEncoders = _hardware.Encoders.Where(e => e.Available).ToList();
        var summaryParts = availEncoders.Select(e => $"{e.FfmpegName} ({(e.ZeroCopyD3d11 ? "D3D11 zero-copy" : "HW")})");
        GpuCapabilitiesSummary.Text = availEncoders.Count > 0
            ? "Supported hardware encoders: " + string.Join("  •  ", summaryParts)
            : "No hardware encoders detected.";

        bool h264Avail = _hardware.Encoders.Any(e => e.Codec == "h264" && e.Available);
        bool hevcAvail = _hardware.Encoders.Any(e => e.Codec == "hevc" && e.Available);
        bool av1Avail = _hardware.Encoders.Any(e => e.Codec == "av1" && e.Available);

        CodecCombo.Items.Clear();
        CodecCombo.Items.Add(new ComboBoxItem { Content = "H.264 (Recommended)", Tag = "h264", IsEnabled = h264Avail });
        CodecCombo.Items.Add(new ComboBoxItem { Content = "HEVC / H.265 (Smaller files)", Tag = "hevc", IsEnabled = hevcAvail });
        CodecCombo.Items.Add(new ComboBoxItem
        {
            Content = av1Avail ? "AV1 (Hardware)" : "AV1 (Unsupported on this GPU)",
            Tag = "av1",
            IsEnabled = av1Avail,
        });
        CodecNoteText.Text = av1Avail
            ? "All codecs ready on this GPU."
            : "AV1 is hidden/disabled because this GPU does not support hardware AV1 encoding.";

        SpecificMonitorCombo.Items.Clear();
        foreach (var mon in _hardware.Monitors)
        {
            SpecificMonitorCombo.Items.Add(new ComboBoxItem { Content = mon.DisplayLabel, Tag = mon.DeviceName });
        }
        if (SpecificMonitorCombo.Items.Count > 0)
            SpecificMonitorCombo.SelectedIndex = 0;
    }

    private void PopulateAudioDevicesUi()
    {
        MicDeviceCombo.Items.Clear();
        MicDeviceCombo.Items.Add(new ComboBoxItem { Content = "System Default Microphone", Tag = "" });
        if (_audioDevices != null)
        {
            foreach (var dev in _audioDevices.Capture)
            {
                MicDeviceCombo.Items.Add(new ComboBoxItem { Content = dev.DisplayLabel, Tag = dev.Id });
            }
        }
        MicDeviceCombo.SelectedIndex = 0;
    }

    private void PopulateRunningWindowsUi(List<WindowEntryDto> windows)
    {
        RunningWindowsCombo.Items.Clear();
        foreach (var w in windows.Take(40))
        {
            RunningWindowsCombo.Items.Add(new ComboBoxItem { Content = w.DisplayLabel, Tag = w.ExeName });
        }
        if (RunningWindowsCombo.Items.Count > 0)
            RunningWindowsCombo.SelectedIndex = 0;
    }

    private void BindConfigToUi(RecorderConfigDto c)
    {
        // Video
        string resKey = $"{c.Video.Width}x{c.Video.Height}";
        if (!SelectComboByTag(ResolutionCombo, resKey))
            SelectComboByTag(ResolutionCombo, "custom");
        CustomWidthBox.Text = c.Video.Width.ToString();
        CustomHeightBox.Text = c.Video.Height.ToString();
        SelectComboByTag(FpsCombo, c.Video.Fps.ToString());
        SelectComboByTag(CodecCombo, c.Video.Codec);
        SelectComboByTag(BackendCombo, c.Video.EncoderBackend);
        SelectComboByTag(RateControlCombo, c.Video.RateControl.Mode);
        QpSlider.Value = c.Video.RateControl.Qp ?? c.Video.RateControl.Cq ?? 23;
        QpValueText.Text = ((int)QpSlider.Value).ToString();
        TargetBitrateBox.Text = (c.Video.RateControl.TargetKbps ?? c.Video.RateControl.BitrateKbps ?? 20000).ToString();
        MaxBitrateBox.Text = (c.Video.RateControl.MaxKbps ?? c.Video.RateControl.MaxBitrateKbps ?? 30000).ToString();
        UpdateRateControlPanels();
        SelectComboByTag(PresetCombo, c.Video.Preset);
        KeyframeBox.Text = c.Video.KeyframeIntervalSecs.ToString();
        CaptureCursorCheck.IsChecked = c.Video.CaptureCursor;

        // Recording & Desktop
        SaveFullSessionsCheck.IsChecked = c.Recording.SaveFullSessions;
        SplitOnSwitchCheck.IsChecked = c.Recording.SplitFileOnSourceSwitch;
        DesktopFallbackCheck.IsChecked = c.Recording.DesktopFallbackEnabled;
        SelectComboByTag(AltTabCombo, c.Recording.AltTabBehavior);
        SelectComboByTag(DesktopTargetCombo, c.Recording.DesktopTarget.Mode);
        if (!string.IsNullOrEmpty(c.Recording.DesktopTarget.DeviceName))
            SelectComboByTag(SpecificMonitorCombo, c.Recording.DesktopTarget.DeviceName);
        SpecificMonitorCombo.IsEnabled = c.Recording.DesktopTarget.Mode == "specific_monitor";

        IncludeOverlaysCheck.IsChecked = c.Overlays.IncludeThirdPartyOverlays;
        SelectComboByTag(OverlayStrategyCombo, c.Overlays.IncludeStrategy);
        HideBorderCheck.IsChecked = c.Overlays.HideCaptureBorder;

        // Audio
        AudioEnabledCheck.IsChecked = c.Audio.Enabled;
        SelectComboByTag(MicDeviceCombo, c.Audio.MicDeviceId ?? "");
        SelectComboByTag(AudioBitrateCombo, c.Audio.BitrateKbps.ToString());
        ExcludeSonarCheck.IsChecked = c.Audio.ExcludeSonarPlayback;
        RecMicCheck.IsChecked = c.Audio.RecordMic;
        RecGameCheck.IsChecked = c.Audio.RecordGame;
        RecVoiceCheck.IsChecked = c.Audio.RecordVoice;
        RecDesktopCheck.IsChecked = c.Audio.RecordDesktop;
        MicGainSlider.Value = c.Audio.MicGain;
        GameGainSlider.Value = c.Audio.GameGain;
        VoiceGainSlider.Value = c.Audio.VoiceGain;
        DesktopGainSlider.Value = c.Audio.DesktopGain;
        UpdateGainLabels();

        _voiceApps.Clear();
        foreach (var v in c.Audio.VoiceAppExecutables) _voiceApps.Add(v);

        // Clips & Hotkeys
        EnableClipsCheck.IsChecked = c.Recording.EnableHotkeyClips;
        RamCapSlider.Value = c.Hotkeys.ReplayBufferMaxMb;
        RamCapText.Text = $"{c.Hotkeys.ReplayBufferMaxMb} MB";
        ClipSoundCheck.IsChecked = c.Hotkeys.SoundConfirmation;
        ClipToastCheck.IsChecked = c.Hotkeys.ToastConfirmation;

        _hotkeys.Clear();
        foreach (var b in c.Hotkeys.Bindings)
        {
            _hotkeys.Add(new ClipHotkeyBindingDto
            {
                DurationSecs = b.DurationSecs,
                Modifiers = b.Modifiers,
                VkCode = b.VkCode,
                Display = b.Display,
                Enabled = b.Enabled,
            });
        }

        // Game Detection
        ScanSteamCheck.IsChecked = c.Detection.ScanSteamLibraries;
        ScanRiotCheck.IsChecked = c.Detection.ScanRiotGames;
        ScanEpicCheck.IsChecked = c.Detection.ScanEpicGames;
        _customFolders.Clear();
        foreach (var f in c.Detection.CustomGameFolders) _customFolders.Add(f);
        _alwaysList.Clear();
        foreach (var a in c.Detection.AlwaysRecord) _alwaysList.Add(a);
        _neverList.Clear();
        foreach (var n in c.Detection.NeverRecord) _neverList.Add(n);

        // Keyboard Overlay
        KbShowOnScreenCheck.IsChecked = c.KeyboardOverlay.ShowOnScreen;
        KbBurnInCheck.IsChecked = c.KeyboardOverlay.BurnIntoRecording;
        KbHideDesktopCheck.IsChecked = c.KeyboardOverlay.DisableInDesktopMode;
        StyleObsidianRadio.IsChecked = c.KeyboardOverlay.Style == "obsidian_crimson";
        StyleGlassRadio.IsChecked = c.KeyboardOverlay.Style == "minimal_glass";
        StyleCompactRadio.IsChecked = c.KeyboardOverlay.Style == "compact_keys";
        KbPosXSlider.Value = c.KeyboardOverlay.PositionXPct;
        KbPosYSlider.Value = c.KeyboardOverlay.PositionYPct;
        KbScaleSlider.Value = c.KeyboardOverlay.Scale;
        KbOpacitySlider.Value = c.KeyboardOverlay.Opacity;
        UpdateKbLabels();

        // Storage & General
        OutputDirBox.Text = c.Storage.OutputDir ?? "";
        MaxStorageGbBox.Text = c.Storage.MaxStorageGb.ToString();
        RetentionDaysBox.Text = (c.Storage.RetentionDays ?? 0).ToString();
        AutoDeleteOldestCheck.IsChecked = c.Storage.AutoDeleteOldestSessions;
        IncludeClipsInLimitCheck.IsChecked = c.Storage.IncludeClipsInStorageLimit;
        UpdateClipPolicyBanner();
        StartWithWindowsCheck.IsChecked = c.General.StartWithWindows;
        MinimizeToTrayCheck.IsChecked = c.General.MinimizeToTray;
        ShowTrayNotifCheck.IsChecked = c.General.ShowTrayNotifications;
    }

    private RecorderConfigDto ReadConfigFromUi()
    {
        var c = new RecorderConfigDto();

        // Video
        uint.TryParse(CustomWidthBox.Text, out uint w);
        uint.TryParse(CustomHeightBox.Text, out uint h);
        c.Video.Width = Math.Max(320, w & ~1u);
        c.Video.Height = Math.Max(240, h & ~1u);
        c.Video.Fps = uint.TryParse(GetSelectedTag(FpsCombo), out uint fps) ? fps : 60;
        c.Video.Codec = GetSelectedTag(CodecCombo) ?? "h264";
        c.Video.EncoderBackend = GetSelectedTag(BackendCombo) ?? "auto";
        c.Video.Preset = GetSelectedTag(PresetCombo) ?? "balanced";
        c.Video.KeyframeIntervalSecs = uint.TryParse(KeyframeBox.Text, out uint kf) && kf >= 1 ? kf : 2;
        c.Video.CaptureCursor = CaptureCursorCheck.IsChecked == true;

        var rcMode = GetSelectedTag(RateControlCombo) ?? "cqp";
        uint qp = (uint)Math.Round(QpSlider.Value);
        uint targetKbps = uint.TryParse(TargetBitrateBox.Text, out uint tk) ? Math.Max(500, tk) : 20000;
        uint maxKbps = uint.TryParse(MaxBitrateBox.Text, out uint mk) ? Math.Max(targetKbps, mk) : Math.Max(targetKbps, 30000);
        c.Video.RateControl = rcMode switch
        {
            "cq_vbr" => new RateControlDto { Mode = "cq_vbr", Cq = qp, MaxBitrateKbps = maxKbps },
            "vbr" => new RateControlDto { Mode = "vbr", TargetKbps = targetKbps, MaxKbps = maxKbps },
            "cbr" => new RateControlDto { Mode = "cbr", BitrateKbps = targetKbps },
            _ => new RateControlDto { Mode = "cqp", Qp = qp },
        };

        // Recording & Desktop
        c.Recording.SaveFullSessions = SaveFullSessionsCheck.IsChecked == true;
        c.Recording.EnableHotkeyClips = EnableClipsCheck.IsChecked == true;
        c.Recording.SplitFileOnSourceSwitch = SplitOnSwitchCheck.IsChecked == true;
        c.Recording.DesktopFallbackEnabled = DesktopFallbackCheck.IsChecked == true;
        c.Recording.AltTabBehavior = GetSelectedTag(AltTabCombo) ?? "stay_until_closed_or_minimized";
        var dtMode = GetSelectedTag(DesktopTargetCombo) ?? "primary";
        c.Recording.DesktopTarget = dtMode == "specific_monitor"
            ? new DesktopTargetDto { Mode = dtMode, DeviceName = GetSelectedTag(SpecificMonitorCombo) ?? "" }
            : new DesktopTargetDto { Mode = dtMode };
        c.Recording.ClipLengthsSeconds = _hotkeys.Select(b => b.DurationSecs).ToList();

        c.Overlays.IncludeThirdPartyOverlays = IncludeOverlaysCheck.IsChecked == true;
        c.Overlays.IncludeStrategy = GetSelectedTag(OverlayStrategyCombo) ?? "auto";
        c.Overlays.HideCaptureBorder = HideBorderCheck.IsChecked == true;

        // Audio
        c.Audio.Enabled = AudioEnabledCheck.IsChecked == true;
        var micTag = GetSelectedTag(MicDeviceCombo);
        c.Audio.MicDeviceId = string.IsNullOrWhiteSpace(micTag) ? null : micTag;
        c.Audio.BitrateKbps = uint.TryParse(GetSelectedTag(AudioBitrateCombo), out uint abr) ? abr : 192;
        c.Audio.ExcludeSonarPlayback = ExcludeSonarCheck.IsChecked == true;
        c.Audio.RecordMic = RecMicCheck.IsChecked == true;
        c.Audio.RecordGame = RecGameCheck.IsChecked == true;
        c.Audio.RecordVoice = RecVoiceCheck.IsChecked == true;
        c.Audio.RecordDesktop = RecDesktopCheck.IsChecked == true;
        c.Audio.MicGain = (float)MicGainSlider.Value;
        c.Audio.GameGain = (float)GameGainSlider.Value;
        c.Audio.VoiceGain = (float)VoiceGainSlider.Value;
        c.Audio.DesktopGain = (float)DesktopGainSlider.Value;
        c.Audio.VoiceAppExecutables = _voiceApps.ToList();

        // Hotkeys
        c.Hotkeys.Bindings = _hotkeys.ToList();
        c.Hotkeys.ReplayBufferMaxMb = (uint)Math.Round(RamCapSlider.Value);
        c.Hotkeys.SoundConfirmation = ClipSoundCheck.IsChecked == true;
        c.Hotkeys.ToastConfirmation = ClipToastCheck.IsChecked == true;

        // Detection
        c.Detection.ScanSteamLibraries = ScanSteamCheck.IsChecked == true;
        c.Detection.ScanRiotGames = ScanRiotCheck.IsChecked == true;
        c.Detection.ScanEpicGames = ScanEpicCheck.IsChecked == true;
        c.Detection.CustomGameFolders = _customFolders.ToList();
        c.Detection.AlwaysRecord = _alwaysList.ToList();
        c.Detection.NeverRecord = _neverList.ToList();

        // Keyboard Overlay
        c.KeyboardOverlay.ShowOnScreen = KbShowOnScreenCheck.IsChecked == true;
        c.KeyboardOverlay.BurnIntoRecording = KbBurnInCheck.IsChecked == true;
        c.KeyboardOverlay.DisableInDesktopMode = KbHideDesktopCheck.IsChecked == true;
        c.KeyboardOverlay.Style = StyleGlassRadio.IsChecked == true
            ? "minimal_glass"
            : StyleCompactRadio.IsChecked == true
                ? "compact_keys"
                : "obsidian_crimson";
        c.KeyboardOverlay.PositionXPct = (float)KbPosXSlider.Value;
        c.KeyboardOverlay.PositionYPct = (float)KbPosYSlider.Value;
        c.KeyboardOverlay.Scale = (float)KbScaleSlider.Value;
        c.KeyboardOverlay.Opacity = (float)KbOpacitySlider.Value;

        // Storage & General
        var outDir = OutputDirBox.Text.Trim();
        c.Storage.OutputDir = string.IsNullOrWhiteSpace(outDir) ? null : outDir;
        c.Storage.MaxStorageGb = ulong.TryParse(MaxStorageGbBox.Text, out ulong gb) && gb >= 1 ? gb : 300;
        c.Storage.RetentionDays = uint.TryParse(RetentionDaysBox.Text, out uint rd) && rd > 0 ? rd : null;
        c.Storage.AutoDeleteOldestSessions = AutoDeleteOldestCheck.IsChecked == true;
        c.Storage.IncludeClipsInStorageLimit = IncludeClipsInLimitCheck.IsChecked == true;

        c.General.StartWithWindows = StartWithWindowsCheck.IsChecked == true;
        c.General.MinimizeToTray = MinimizeToTrayCheck.IsChecked == true;
        c.General.ShowTrayNotifications = ShowTrayNotifCheck.IsChecked == true;
        return c;
    }

    private static bool SelectComboByTag(ComboBox combo, string tag)
    {
        foreach (var item in combo.Items)
        {
            if (item is ComboBoxItem cbi && string.Equals(cbi.Tag?.ToString(), tag, StringComparison.OrdinalIgnoreCase))
            {
                combo.SelectedItem = cbi;
                return true;
            }
        }
        return false;
    }

    private static string? GetSelectedTag(ComboBox combo) =>
        (combo.SelectedItem as ComboBoxItem)?.Tag?.ToString();

    private void UpdateRateControlPanels()
    {
        var mode = GetSelectedTag(RateControlCombo) ?? "cqp";
        QpPanel.Visibility = mode is "cqp" or "cq_vbr" ? Visibility.Visible : Visibility.Collapsed;
        BitratePanel.Visibility = mode is "vbr" or "cbr" or "cq_vbr" ? Visibility.Visible : Visibility.Collapsed;
    }

    private void UpdateGainLabels()
    {
        if (MicGainText != null && MicGainSlider != null)
            MicGainText.Text = $"{MicGainSlider.Value * 100:F0}%";
        if (GameGainText != null && GameGainSlider != null)
            GameGainText.Text = $"{GameGainSlider.Value * 100:F0}%";
        if (VoiceGainText != null && VoiceGainSlider != null)
            VoiceGainText.Text = $"{VoiceGainSlider.Value * 100:F0}%";
        if (DesktopGainText != null && DesktopGainSlider != null)
            DesktopGainText.Text = $"{DesktopGainSlider.Value * 100:F0}%";
    }

    private void UpdateKbLabels()
    {
        if (KbPosXText != null && KbPosXSlider != null)
            KbPosXText.Text = $"{KbPosXSlider.Value * 100:F0}%";
        if (KbPosYText != null && KbPosYSlider != null)
            KbPosYText.Text = $"{KbPosYSlider.Value * 100:F0}%";
        if (KbScaleText != null && KbScaleSlider != null)
            KbScaleText.Text = $"{KbScaleSlider.Value * 100:F0}%";
        if (KbOpacityText != null && KbOpacitySlider != null)
            KbOpacityText.Text = $"{KbOpacitySlider.Value * 100:F0}%";
    }

    private void ResolutionCombo_SelectionChanged(object sender, SelectionChangedEventArgs e)
    {
        if (_loading || CustomWidthBox == null || CustomHeightBox == null) return;
        var tag = GetSelectedTag(ResolutionCombo);
        if (tag != null && tag.Contains('x'))
        {
            var parts = tag.Split('x');
            CustomWidthBox.Text = parts[0];
            CustomHeightBox.Text = parts[1];
        }
    }

    private void RateControlCombo_SelectionChanged(object sender, SelectionChangedEventArgs e)
    {
        if (QpPanel != null && BitratePanel != null) UpdateRateControlPanels();
    }

    private void DesktopTargetCombo_SelectionChanged(object sender, SelectionChangedEventArgs e)
    {
        if (SpecificMonitorCombo != null)
            SpecificMonitorCombo.IsEnabled = GetSelectedTag(DesktopTargetCombo) == "specific_monitor";
    }

    private void QpSlider_ValueChanged(object sender, RoutedPropertyChangedEventArgs<double> e)
    {
        if (QpValueText != null) QpValueText.Text = ((int)Math.Round(e.NewValue)).ToString();
    }

    private void RamCapSlider_ValueChanged(object sender, RoutedPropertyChangedEventArgs<double> e)
    {
        if (RamCapText != null) RamCapText.Text = $"{(int)Math.Round(e.NewValue)} MB";
    }

    private void GainSlider_Changed(object sender, RoutedPropertyChangedEventArgs<double> e) => UpdateGainLabels();
    private void KbSlider_Changed(object sender, RoutedPropertyChangedEventArgs<double> e) => UpdateKbLabels();

    private async void KbStyle_Click(object sender, RoutedEventArgs e)
    {
        if (_loading || _client == null || sender is not RadioButton rb) return;
        var style = rb.Tag?.ToString() ?? "obsidian_crimson";
        try
        {
            await _client.SetKeyboardStyleAsync(style);
            SaveFeedbackText.Text = $"Keyboard overlay style switched live ({style.Replace('_', ' ')}).";
        }
        catch { }
    }

    private void HotkeyBox_PreviewKeyDown(object sender, KeyEventArgs e)
    {
        e.Handled = true;
        if (sender is not TextBox tb || tb.Tag is not ClipHotkeyBindingDto binding) return;

        var key = e.Key == Key.System ? e.SystemKey : e.Key;
        if (key is Key.LeftAlt or Key.RightAlt or Key.LeftCtrl or Key.RightCtrl or Key.LeftShift or Key.RightShift or Key.LWin or Key.RWin)
            return;

        uint mods = 0;
        var parts = new List<string>();
        if (Keyboard.Modifiers.HasFlag(ModifierKeys.Control)) { mods |= 0x0002; parts.Add("Ctrl"); }
        if (Keyboard.Modifiers.HasFlag(ModifierKeys.Alt)) { mods |= 0x0001; parts.Add("Alt"); }
        if (Keyboard.Modifiers.HasFlag(ModifierKeys.Shift)) { mods |= 0x0004; parts.Add("Shift"); }
        parts.Add(key.ToString());

        binding.Modifiers = mods;
        binding.VkCode = (uint)KeyInterop.VirtualKeyFromKey(key);
        binding.Display = string.Join("+", parts);
        tb.Text = binding.Display;
    }

    private async void Save_Click(object sender, RoutedEventArgs e)
    {
        if (_client == null) return;
        try
        {
            SaveButton.IsEnabled = false;
            var updated = ReadConfigFromUi();
            _config = await _client.UpdateConfigAsync(updated);
            SaveFeedbackText.Text = $"Saved and applied at {DateTime.Now:HH:mm:ss}.";
            ConfigSaved?.Invoke(_config);
        }
        catch (Exception ex)
        {
            SaveFeedbackText.Text = $"Save failed: {ex.Message}";
            MessageBox.Show(ex.Message, "Settings Validation Error", MessageBoxButton.OK, MessageBoxImage.Warning);
        }
        finally
        {
            SaveButton.IsEnabled = true;
        }
    }

    private async void Reload_Click(object sender, RoutedEventArgs e) => await LoadAsync();

    private async void ReprobeGpu_Click(object sender, RoutedEventArgs e)
    {
        if (_client == null) return;
        try
        {
            _hardware = await _client.ProbeHardwareAsync(true);
            PopulateHardwareUi();
            SelectComboByTag(CodecCombo, _config.Video.Codec);
        }
        catch { }
    }

    private async void RefreshAudio_Click(object sender, RoutedEventArgs e)
    {
        if (_client == null) return;
        try
        {
            _audioDevices = await _client.ListAudioDevicesAsync();
            PopulateAudioDevicesUi();
            SelectComboByTag(MicDeviceCombo, _config.Audio.MicDeviceId ?? "");
        }
        catch { }
    }

    private async void RefreshWindows_Click(object sender, RoutedEventArgs e)
    {
        if (_client == null) return;
        try
        {
            var wins = await _client.ListWindowsAsync();
            PopulateRunningWindowsUi(wins);
        }
        catch { }
    }

    private void AddVoiceApp_Click(object sender, RoutedEventArgs e)
    {
        var v = AddVoiceAppBox.Text.Trim();
        if (!string.IsNullOrEmpty(v) && !_voiceApps.Contains(v, StringComparer.OrdinalIgnoreCase))
        {
            _voiceApps.Add(v);
            AddVoiceAppBox.Clear();
        }
    }

    private void RemoveVoiceApp_Click(object sender, RoutedEventArgs e)
    {
        if (VoiceAppsList.SelectedItem is string s) _voiceApps.Remove(s);
    }

    private void AddCustomFolder_Click(object sender, RoutedEventArgs e)
    {
        var dlg = new OpenFolderDialog { Title = "Select Game Library Folder" };
        if (dlg.ShowDialog() == true && !_customFolders.Contains(dlg.FolderName, StringComparer.OrdinalIgnoreCase))
            _customFolders.Add(dlg.FolderName);
    }

    private void RemoveCustomFolder_Click(object sender, RoutedEventArgs e)
    {
        if (CustomFoldersList.SelectedItem is string s) _customFolders.Remove(s);
    }

    private void AddAlways_Click(object sender, RoutedEventArgs e)
    {
        var v = AlwaysInputBox.Text.Trim();
        if (!string.IsNullOrEmpty(v) && !_alwaysList.Contains(v, StringComparer.OrdinalIgnoreCase))
        {
            _alwaysList.Add(v);
            AlwaysInputBox.Clear();
        }
    }

    private void PickWindowAlways_Click(object sender, RoutedEventArgs e)
    {
        var exe = GetSelectedTag(RunningWindowsCombo);
        if (!string.IsNullOrWhiteSpace(exe) && !_alwaysList.Contains(exe, StringComparer.OrdinalIgnoreCase))
            _alwaysList.Add(exe);
    }

    private void RemoveAlways_Click(object sender, RoutedEventArgs e)
    {
        if (AlwaysList.SelectedItem is string s) _alwaysList.Remove(s);
    }

    private void AddNever_Click(object sender, RoutedEventArgs e)
    {
        var v = NeverInputBox.Text.Trim();
        if (!string.IsNullOrEmpty(v) && !_neverList.Contains(v, StringComparer.OrdinalIgnoreCase))
        {
            _neverList.Add(v);
            NeverInputBox.Clear();
        }
    }

    private void PickWindowNever_Click(object sender, RoutedEventArgs e)
    {
        var exe = GetSelectedTag(RunningWindowsCombo);
        if (!string.IsNullOrWhiteSpace(exe) && !_neverList.Contains(exe, StringComparer.OrdinalIgnoreCase))
            _neverList.Add(exe);
    }

    private void RemoveNever_Click(object sender, RoutedEventArgs e)
    {
        if (NeverList.SelectedItem is string s) _neverList.Remove(s);
    }

    private void BrowseFolder_Click(object sender, RoutedEventArgs e)
    {
        var dlg = new OpenFolderDialog { Title = "Select Recordings Save Folder" };
        if (dlg.ShowDialog() == true)
            OutputDirBox.Text = dlg.FolderName;
    }

    private void IncludeClipsInLimitCheck_Changed(object sender, RoutedEventArgs e)
    {
        UpdateClipPolicyBanner();
    }

    private void UpdateClipPolicyBanner()
    {
        if (ClipPolicyBanner == null || ClipPolicyText == null || IncludeClipsInLimitCheck == null)
            return;

        if (IncludeClipsInLimitCheck.IsChecked == true)
        {
            var amber = (System.Windows.Media.Brush)FindResource("AmberBrush");
            ClipPolicyBanner.Background = new System.Windows.Media.SolidColorBrush(System.Windows.Media.Color.FromRgb(42, 31, 14));
            ClipPolicyBanner.BorderBrush = amber;
            ClipPolicyText.Foreground = amber;
            ClipPolicyText.Text = "Clips count toward cap: unpinned sessions prune first, then oldest unpinned clips (pinned items kept).";
        }
        else
        {
            var emerald = (System.Windows.Media.Brush)FindResource("EmeraldBrush");
            ClipPolicyBanner.Background = new System.Windows.Media.SolidColorBrush(System.Windows.Media.Color.FromRgb(16, 41, 32));
            ClipPolicyBanner.BorderBrush = emerald;
            ClipPolicyText.Foreground = emerald;
            ClipPolicyText.Text = "Saved clips are excluded from the storage limit and never auto-deleted.";
        }
    }

    private async void RunCleanup_Click(object sender, RoutedEventArgs e)
    {
        if (_client == null) return;
        try
        {
            var res = await _client.TriggerCleanupAsync();
            int del = res.GetProperty("deleted_count").GetInt32();
            ulong freed = res.GetProperty("freed_bytes").GetUInt64();
            SaveFeedbackText.Text = $"Cleanup complete: removed {del} old recording(s), freed {StorageStatusDto.FormatBytes(freed)}.";
        }
        catch (Exception ex)
        {
            SaveFeedbackText.Text = $"Cleanup error: {ex.Message}";
        }
    }
}
