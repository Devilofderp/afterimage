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
    private readonly ObservableCollection<AudioAppSourceDto> _appSources = new();
    private readonly ObservableCollection<string> _customFolders = new();
    private readonly ObservableCollection<string> _alwaysList = new();
    private readonly ObservableCollection<string> _neverList = new();
    private readonly ObservableCollection<ClipHotkeyBindingDto> _hotkeys = new();
    private bool _loading;
    private bool _updatingBitrateControls;
    private bool _applyingPreset;

    public event Action<RecorderConfigDto>? ConfigSaved;

    public SettingsView()
    {
        InitializeComponent();
        AppSourcesList.ItemsSource = _appSources;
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
        CodecCombo.Items.Add(new ComboBoxItem { Content = "H.265 / HEVC (Recommended)", Tag = "hevc", IsEnabled = hevcAvail });
        CodecCombo.Items.Add(new ComboBoxItem { Content = "H.264 / AVC (Max Compatibility)", Tag = "h264", IsEnabled = h264Avail });
        CodecCombo.Items.Add(new ComboBoxItem
        {
            Content = av1Avail ? "AV1 (Hardware)" : "AV1 (Unsupported on this GPU)",
            Tag = "av1",
            IsEnabled = av1Avail,
        });
        CodecNoteText.Text = av1Avail
            ? "All codecs ready on this GPU."
            : "AV1 disabled (not supported by this GPU).";

        GpuAdapterCombo.Items.Clear();
        GpuAdapterCombo.Items.Add(new ComboBoxItem { Content = "Auto (Best Hardware GPU)", Tag = "" });
        if (_hardware.Adapters.Count > 0)
        {
            foreach (var gpu in _hardware.Adapters)
            {
                GpuAdapterCombo.Items.Add(new ComboBoxItem { Content = gpu.DisplayLabel, Tag = gpu.Name });
            }
        }
        else if (!string.IsNullOrWhiteSpace(_hardware.AdapterName))
        {
            GpuAdapterCombo.Items.Add(new ComboBoxItem { Content = _hardware.AdapterName, Tag = _hardware.AdapterName });
        }
        GpuAdapterCombo.SelectedIndex = 0;

        PreferredMonitorCombo.Items.Clear();
        PreferredMonitorCombo.Items.Add(new ComboBoxItem { Content = "Auto (Primary Monitor)", Tag = "" });
        SpecificMonitorCombo.Items.Clear();
        foreach (var mon in _hardware.Monitors)
        {
            PreferredMonitorCombo.Items.Add(new ComboBoxItem { Content = mon.DisplayLabel, Tag = mon.DeviceName });
            SpecificMonitorCombo.Items.Add(new ComboBoxItem { Content = mon.DisplayLabel, Tag = mon.DeviceName });
        }
        PreferredMonitorCombo.SelectedIndex = 0;
        if (SpecificMonitorCombo.Items.Count > 0)
            SpecificMonitorCombo.SelectedIndex = 0;
    }

    private void PopulateAudioDevicesUi()
    {
        OutputDeviceCombo.Items.Clear();
        OutputDeviceCombo.Items.Add(new ComboBoxItem { Content = "Auto (System Default Output)", Tag = "" });
        if (_audioDevices != null)
        {
            foreach (var dev in _audioDevices.Render)
            {
                OutputDeviceCombo.Items.Add(new ComboBoxItem { Content = dev.DisplayLabel, Tag = dev.Id });
            }
        }
        OutputDeviceCombo.SelectedIndex = 0;

        MicDeviceCombo.Items.Clear();
        MicDeviceCombo.Items.Add(new ComboBoxItem { Content = "Auto (System Default Microphone)", Tag = "" });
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
        _loading = true;
        try
        {
            // Video & Hardware
            SelectComboByTag(GpuAdapterCombo, c.Video.GpuAdapter ?? "");
            SelectComboByTag(PreferredMonitorCombo, c.Video.PreferredMonitor ?? "");
            SelectComboByTag(CaptureMethodCombo, c.Video.CaptureMethod);
            if (!SelectComboByTag(QualityPresetCombo, c.Video.QualityPreset))
                SelectComboByTag(QualityPresetCombo, "custom");

            if (c.Video.NativeResolution)
            {
                SelectComboByTag(ResolutionCombo, "native");
            }
            else
            {
                string resKey = $"{c.Video.Width}x{c.Video.Height}";
                if (!SelectComboByTag(ResolutionCombo, resKey))
                    SelectComboByTag(ResolutionCombo, "custom");
            }
            CustomWidthBox.Text = c.Video.Width.ToString();
            CustomHeightBox.Text = c.Video.Height.ToString();
            UpdateResolutionBoxState();

            SelectComboByTag(FpsCombo, c.Video.Fps.ToString());
            SelectComboByTag(CodecCombo, c.Video.Codec);
            SelectComboByTag(BackendCombo, c.Video.EncoderBackend);
            SelectComboByTag(RateControlCombo, c.Video.RateControl.Mode);

            uint kbps = c.Video.RateControl.TargetKbps ?? c.Video.RateControl.BitrateKbps ?? 15000;
            int mbps = Math.Clamp((int)Math.Round(kbps / 1000.0), 2, 80);
            _updatingBitrateControls = true;
            BitrateMbpsSlider.Value = mbps;
            BitrateMbpsBox.Text = mbps.ToString();
            _updatingBitrateControls = false;

            QpSlider.Value = c.Video.RateControl.Qp ?? c.Video.RateControl.Cq ?? 21;
            QpValueText.Text = ((int)QpSlider.Value).ToString();
            uint cqPeakKbps = c.Video.RateControl.MaxBitrateKbps ?? 25000;
            CqPeakMbpsBox.Text = Math.Clamp((int)Math.Round(cqPeakKbps / 1000.0), 2, 120).ToString();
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
            MultipleAudioTracksCheck.IsChecked = c.Audio.MultipleAudioTracks;
            SelectComboByTag(AudioCaptureModeCombo, c.Audio.CaptureMode);
            SelectAudioDeviceCombo(OutputDeviceCombo, c.Audio.OutputDeviceId, _audioDevices?.Render);
            SelectAudioDeviceCombo(MicDeviceCombo, c.Audio.MicDeviceId, _audioDevices?.Capture);
            SelectComboByTag(AudioBitrateCombo, c.Audio.BitrateKbps.ToString());

            OutputGainSlider.Value = c.Audio.OutputGain;
            MicGainSlider.Value = c.Audio.MicGain;
            GameGainSlider.Value = c.Audio.GameGain;
            DesktopGainSlider.Value = c.Audio.DesktopGain;
            UpdateGainLabels();

            SyncOffsetSlider.Value = Math.Clamp(c.Audio.SyncOffsetMs, -500, 500);
            SyncOffsetText.Text = FormatSyncOffset((int)Math.Round(SyncOffsetSlider.Value));

            RecMicCheck.IsChecked = c.Audio.RecordMic;
            MicNoiseGateCheck.IsChecked = c.Audio.MicNoiseGateEnabled;
            MicNoiseGateSlider.Value = Math.Clamp(c.Audio.MicNoiseGateThresholdDb, -80, -10);
            MicNoiseGateText.Text = $"{(int)Math.Round(MicNoiseGateSlider.Value)} dB";
            MicNoiseGateSlider.IsEnabled = c.Audio.MicNoiseGateEnabled;
            MicNoiseSuppressionCheck.IsChecked = c.Audio.MicNoiseSuppressionEnabled;

            RecGameCheck.IsChecked = c.Audio.RecordGame;
            RecDesktopCheck.IsChecked = c.Audio.RecordDesktop;
            ExcludeSonarCheck.IsChecked = c.Audio.ExcludeSonarPlayback;

            _appSources.Clear();
            var sources = c.Audio.AppSources ?? new List<AudioAppSourceDto>();
            foreach (var src in sources)
            {
                if (!string.IsNullOrWhiteSpace(src.Executable))
                {
                    _appSources.Add(new AudioAppSourceDto
                    {
                        Executable = src.Executable.Trim(),
                        Enabled = src.Enabled,
                        Volume = Math.Clamp(src.Volume, 0f, 2f),
                    });
                }
            }
            UpdateAudioModePanels();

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

            // Keyboard Overlay (Master switch -> BurnIntoRecording; sub-toggles preserved when Master OFF)
            KbEnableMasterCheck.IsChecked = c.KeyboardOverlay.BurnIntoRecording;
            KbShowOnScreenCheck.IsChecked = c.KeyboardOverlay.ShowOnScreen;
            KbHideDesktopCheck.IsChecked = c.KeyboardOverlay.DisableInDesktopMode;
            UpdateKbSubToggleStates();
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
        finally
        {
            _loading = false;
        }
    }

    private RecorderConfigDto ReadConfigFromUi()
    {
        var c = new RecorderConfigDto();

        // Video & Hardware
        var gpuTag = GetSelectedTag(GpuAdapterCombo);
        c.Video.GpuAdapter = string.IsNullOrWhiteSpace(gpuTag) ? null : gpuTag;
        var monTag = GetSelectedTag(PreferredMonitorCombo);
        c.Video.PreferredMonitor = string.IsNullOrWhiteSpace(monTag) ? null : monTag;
        c.Video.CaptureMethod = GetSelectedTag(CaptureMethodCombo) ?? "auto";
        c.Video.QualityPreset = GetSelectedTag(QualityPresetCombo) ?? "custom";

        var resTag = GetSelectedTag(ResolutionCombo) ?? "1920x1080";
        c.Video.NativeResolution = resTag == "native";
        uint.TryParse(CustomWidthBox.Text, out uint w);
        uint.TryParse(CustomHeightBox.Text, out uint h);
        c.Video.Width = Math.Max(320, (w == 0 ? 1920u : w) & ~1u);
        c.Video.Height = Math.Max(240, (h == 0 ? 1080u : h) & ~1u);

        c.Video.Fps = uint.TryParse(GetSelectedTag(FpsCombo), out uint fps) ? fps : 60;
        c.Video.Codec = GetSelectedTag(CodecCombo) ?? "hevc";
        c.Video.EncoderBackend = GetSelectedTag(BackendCombo) ?? "auto";
        c.Video.Preset = GetSelectedTag(PresetCombo) ?? "balanced";
        c.Video.KeyframeIntervalSecs = uint.TryParse(KeyframeBox.Text, out uint kf) && kf >= 1 ? kf : 2;
        c.Video.CaptureCursor = CaptureCursorCheck.IsChecked == true;

        var rcMode = GetSelectedTag(RateControlCombo) ?? "vbr";
        uint qp = (uint)Math.Round(QpSlider.Value);
        uint mbps = uint.TryParse(BitrateMbpsBox.Text, out uint bm)
            ? Math.Clamp(bm, 1u, 150u)
            : (uint)Math.Clamp((int)Math.Round(BitrateMbpsSlider.Value), 1, 150);
        uint targetKbps = mbps * 1000u;
        uint maxVbrKbps = targetKbps + (targetKbps / 2u);
        uint cqPeakKbps = uint.TryParse(CqPeakMbpsBox.Text, out uint cm) ? Math.Clamp(cm, 2u, 150u) * 1000u : 25000u;

        c.Video.RateControl = rcMode switch
        {
            "cqp" => new RateControlDto { Mode = "cqp", Qp = qp },
            "cq_vbr" => new RateControlDto { Mode = "cq_vbr", Cq = qp, MaxBitrateKbps = cqPeakKbps },
            "cbr" => new RateControlDto { Mode = "cbr", BitrateKbps = targetKbps },
            _ => new RateControlDto { Mode = "vbr", TargetKbps = targetKbps, MaxKbps = maxVbrKbps },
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
        c.Audio.MultipleAudioTracks = MultipleAudioTracksCheck.IsChecked == true;
        c.Audio.CaptureMode = GetSelectedTag(AudioCaptureModeCombo) ?? "split_by_process";
        var outTag = GetSelectedTag(OutputDeviceCombo);
        c.Audio.OutputDeviceId = string.IsNullOrWhiteSpace(outTag) ? null : outTag;
        c.Audio.OutputGain = (float)OutputGainSlider.Value;

        var micTag = GetSelectedTag(MicDeviceCombo);
        c.Audio.MicDeviceId = string.IsNullOrWhiteSpace(micTag) ? null : micTag;
        c.Audio.BitrateKbps = uint.TryParse(GetSelectedTag(AudioBitrateCombo), out uint abr) ? abr : 192;
        c.Audio.SyncOffsetMs = Math.Clamp((int)Math.Round(SyncOffsetSlider.Value), -500, 500);

        c.Audio.RecordMic = RecMicCheck.IsChecked == true;
        c.Audio.MicGain = (float)MicGainSlider.Value;
        c.Audio.MicNoiseGateEnabled = MicNoiseGateCheck.IsChecked == true;
        c.Audio.MicNoiseGateThresholdDb = (float)Math.Round(MicNoiseGateSlider.Value);
        c.Audio.MicNoiseSuppressionEnabled = MicNoiseSuppressionCheck.IsChecked == true;

        c.Audio.RecordGame = RecGameCheck.IsChecked == true;
        c.Audio.GameGain = (float)GameGainSlider.Value;
        c.Audio.RecordDesktop = RecDesktopCheck.IsChecked == true;
        c.Audio.DesktopGain = (float)DesktopGainSlider.Value;
        c.Audio.ExcludeSonarPlayback = ExcludeSonarCheck.IsChecked == true;

        c.Audio.AppSources = _appSources
            .Where(s => !string.IsNullOrWhiteSpace(s.Executable))
            .Select(s => new AudioAppSourceDto
            {
                Executable = s.Executable.Trim(),
                Enabled = s.Enabled,
                Volume = Math.Clamp(s.Volume, 0f, 2f),
            })
            .ToList();
        c.Audio.VoiceAppExecutables = c.Audio.AppSources
            .Where(s => s.Enabled)
            .Select(s => s.Executable)
            .ToList();
        c.Audio.RecordVoice = c.Audio.VoiceAppExecutables.Count > 0;
        c.Audio.VoiceGain = c.Audio.AppSources.FirstOrDefault()?.Volume ?? 1.0f;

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

        // Keyboard Overlay (Master ON/OFF -> BurnIntoRecording; preserve sub-toggle selections)
        c.KeyboardOverlay.BurnIntoRecording = KbEnableMasterCheck.IsChecked == true;
        c.KeyboardOverlay.ShowOnScreen = KbShowOnScreenCheck.IsChecked == true;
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

    private static void SelectAudioDeviceCombo(ComboBox combo, string? requested, List<AudioDeviceDto>? devices)
    {
        if (string.IsNullOrWhiteSpace(requested))
        {
            SelectComboByTag(combo, "");
            return;
        }
        if (SelectComboByTag(combo, requested)) return;
        // Also match by friendly name (portable configs or friendly device selection).
        var byName = devices?.FirstOrDefault(d => string.Equals(d.Name, requested, StringComparison.OrdinalIgnoreCase));
        if (byName != null && SelectComboByTag(combo, byName.Id)) return;
        SelectComboByTag(combo, "");
    }

    private static string? GetSelectedTag(ComboBox combo) =>
        (combo.SelectedItem as ComboBoxItem)?.Tag?.ToString();

    private static string FormatSyncOffset(int ms) => ms > 0 ? $"+{ms} ms" : $"{ms} ms";

    private void UpdateResolutionBoxState()
    {
        if (CustomWidthBox == null || CustomHeightBox == null) return;
        bool isNative = GetSelectedTag(ResolutionCombo) == "native";
        CustomWidthBox.IsEnabled = !isNative;
        CustomHeightBox.IsEnabled = !isNative;
    }

    private void UpdateRateControlPanels()
    {
        if (BitrateMbpsPanel == null || QpPanel == null || PeakBitrateHintText == null || CqPeakPanel == null)
            return;
        var mode = GetSelectedTag(RateControlCombo) ?? "vbr";
        bool usesMbps = mode is "vbr" or "cbr";
        BitrateMbpsPanel.Visibility = usesMbps ? Visibility.Visible : Visibility.Collapsed;
        QpPanel.Visibility = usesMbps ? Visibility.Collapsed : Visibility.Visible;
        CqPeakPanel.Visibility = mode == "cq_vbr" ? Visibility.Visible : Visibility.Collapsed;
        UpdatePeakBitrateHint();
    }

    private void UpdatePeakBitrateHint()
    {
        if (PeakBitrateHintText == null || BitrateMbpsSlider == null) return;
        var mode = GetSelectedTag(RateControlCombo) ?? "vbr";
        int mbps = (int)Math.Round(BitrateMbpsSlider.Value);
        PeakBitrateHintText.Text = mode == "vbr"
            ? $"(Peak {mbps * 1.5:F1} Mbps)"
            : "(Constant)";
    }

    private void UpdateAudioModePanels()
    {
        if (SplitSourcesCard == null || OutputDeviceCombo == null) return;
        bool isSplit = (GetSelectedTag(AudioCaptureModeCombo) ?? "split_by_process") == "split_by_process";
        SplitSourcesCard.Opacity = isSplit ? 1.0 : 0.48;
        SplitSourcesCard.IsEnabled = isSplit;
        if (SplitModeHintText != null)
        {
            SplitModeHintText.Text = isSplit
                ? "Game + each enabled app gets its own volume and isolated track"
                : "Switch Capture Mode to Split by Process to configure per-app tracks";
        }
    }

    private void UpdateGainLabels()
    {
        if (OutputGainText != null && OutputGainSlider != null)
            OutputGainText.Text = $"{OutputGainSlider.Value * 100:F0}%";
        if (MicGainText != null && MicGainSlider != null)
            MicGainText.Text = $"{MicGainSlider.Value * 100:F0}%";
        if (GameGainText != null && GameGainSlider != null)
            GameGainText.Text = $"{GameGainSlider.Value * 100:F0}%";
        if (DesktopGainText != null && DesktopGainSlider != null)
            DesktopGainText.Text = $"{DesktopGainSlider.Value * 100:F0}%";
    }

    private void UpdateKbSubToggleStates()
    {
        if (KbSubOptionsPanel == null || KbEnableMasterCheck == null) return;
        bool masterOn = KeyboardOverlayPolicy.AreSubOptionsEnabled(KbEnableMasterCheck.IsChecked == true);
        KbSubOptionsPanel.Opacity = masterOn ? 1.0 : 0.48;
    }

    private void KbEnableMasterCheck_Changed(object sender, RoutedEventArgs e) => UpdateKbSubToggleStates();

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

    private void MarkVideoPresetCustom()
    {
        if (_loading || _applyingPreset || QualityPresetCombo == null) return;
        if (GetSelectedTag(QualityPresetCombo) != "custom")
            SelectComboByTag(QualityPresetCombo, "custom");
    }

    private void QualityPresetCombo_SelectionChanged(object sender, SelectionChangedEventArgs e)
    {
        if (_loading || _applyingPreset) return;
        var preset = GetSelectedTag(QualityPresetCombo);
        if (string.IsNullOrEmpty(preset) || preset == "custom") return;

        _applyingPreset = true;
        try
        {
            switch (preset)
            {
                case "low":
                    SelectComboByTag(ResolutionCombo, "1280x720");
                    CustomWidthBox.Text = "1280";
                    CustomHeightBox.Text = "720";
                    SelectComboByTag(FpsCombo, "30");
                    SelectComboByTag(RateControlCombo, "vbr");
                    SetBitrateMbps(6);
                    SelectComboByTag(PresetCombo, "fast");
                    break;
                case "medium":
                    SelectComboByTag(ResolutionCombo, "1920x1080");
                    CustomWidthBox.Text = "1920";
                    CustomHeightBox.Text = "1080";
                    SelectComboByTag(FpsCombo, "30");
                    SelectComboByTag(RateControlCombo, "vbr");
                    SetBitrateMbps(10);
                    SelectComboByTag(PresetCombo, "balanced");
                    break;
                case "high":
                    SelectComboByTag(ResolutionCombo, "1920x1080");
                    CustomWidthBox.Text = "1920";
                    CustomHeightBox.Text = "1080";
                    SelectComboByTag(FpsCombo, "60");
                    SelectComboByTag(RateControlCombo, "vbr");
                    SetBitrateMbps(15);
                    SelectComboByTag(PresetCombo, "balanced");
                    break;
                case "ultra":
                    SelectComboByTag(ResolutionCombo, "1920x1080");
                    CustomWidthBox.Text = "1920";
                    CustomHeightBox.Text = "1080";
                    SelectComboByTag(FpsCombo, "60");
                    SelectComboByTag(RateControlCombo, "vbr");
                    SetBitrateMbps(25);
                    SelectComboByTag(PresetCombo, "quality");
                    break;
            }
            UpdateResolutionBoxState();
            UpdateRateControlPanels();
        }
        finally
        {
            _applyingPreset = false;
        }
    }

    private void SetBitrateMbps(int mbps)
    {
        _updatingBitrateControls = true;
        BitrateMbpsSlider.Value = Math.Clamp(mbps, 2, 80);
        BitrateMbpsBox.Text = mbps.ToString();
        _updatingBitrateControls = false;
        UpdatePeakBitrateHint();
    }

    private void ResolutionCombo_SelectionChanged(object sender, SelectionChangedEventArgs e)
    {
        if (CustomWidthBox == null || CustomHeightBox == null) return;
        UpdateResolutionBoxState();
        if (_loading) return;
        var tag = GetSelectedTag(ResolutionCombo);
        if (tag != null && tag.Contains('x'))
        {
            var parts = tag.Split('x');
            CustomWidthBox.Text = parts[0];
            CustomHeightBox.Text = parts[1];
        }
        MarkVideoPresetCustom();
    }

    private void ManualVideoSetting_Changed(object sender, SelectionChangedEventArgs e) => MarkVideoPresetCustom();
    private void ManualVideoSetting_TextChanged(object sender, TextChangedEventArgs e) => MarkVideoPresetCustom();

    private void RateControlCombo_SelectionChanged(object sender, SelectionChangedEventArgs e)
    {
        UpdateRateControlPanels();
        MarkVideoPresetCustom();
    }

    private void BitrateMbpsSlider_ValueChanged(object sender, RoutedPropertyChangedEventArgs<double> e)
    {
        if (_updatingBitrateControls || BitrateMbpsBox == null) return;
        _updatingBitrateControls = true;
        BitrateMbpsBox.Text = ((int)Math.Round(e.NewValue)).ToString();
        _updatingBitrateControls = false;
        UpdatePeakBitrateHint();
        MarkVideoPresetCustom();
    }

    private void BitrateMbpsBox_TextChanged(object sender, TextChangedEventArgs e)
    {
        if (_updatingBitrateControls || BitrateMbpsSlider == null) return;
        if (int.TryParse(BitrateMbpsBox.Text, out int v))
        {
            _updatingBitrateControls = true;
            BitrateMbpsSlider.Value = Math.Clamp(v, 2, 80);
            _updatingBitrateControls = false;
            UpdatePeakBitrateHint();
            MarkVideoPresetCustom();
        }
    }

    private void AudioCaptureModeCombo_SelectionChanged(object sender, SelectionChangedEventArgs e) =>
        UpdateAudioModePanels();

    private void SyncOffsetSlider_ValueChanged(object sender, RoutedPropertyChangedEventArgs<double> e)
    {
        if (SyncOffsetText != null)
            SyncOffsetText.Text = FormatSyncOffset((int)Math.Round(e.NewValue));
    }

    private void ResetSyncOffset_Click(object sender, RoutedEventArgs e)
    {
        SyncOffsetSlider.Value = 0;
        SyncOffsetText.Text = "0 ms";
    }

    private void MicNoiseGateCheck_Changed(object sender, RoutedEventArgs e)
    {
        if (MicNoiseGateSlider != null)
            MicNoiseGateSlider.IsEnabled = MicNoiseGateCheck.IsChecked == true;
    }

    private void MicNoiseGateSlider_ValueChanged(object sender, RoutedPropertyChangedEventArgs<double> e)
    {
        if (MicNoiseGateText != null)
            MicNoiseGateText.Text = $"{(int)Math.Round(e.NewValue)} dB";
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
            SelectComboByTag(GpuAdapterCombo, _config.Video.GpuAdapter ?? "");
            SelectComboByTag(PreferredMonitorCombo, _config.Video.PreferredMonitor ?? "");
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
            SelectAudioDeviceCombo(OutputDeviceCombo, _config.Audio.OutputDeviceId, _audioDevices.Render);
            SelectAudioDeviceCombo(MicDeviceCombo, _config.Audio.MicDeviceId, _audioDevices.Capture);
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

    private void AddAppSource_Click(object sender, RoutedEventArgs e)
    {
        var raw = AddAppSourceBox.Text.Trim();
        if (string.IsNullOrEmpty(raw)) return;
        if (!raw.EndsWith(".exe", StringComparison.OrdinalIgnoreCase))
            raw += ".exe";
        if (!_appSources.Any(s => string.Equals(s.Executable, raw, StringComparison.OrdinalIgnoreCase)))
        {
            _appSources.Add(new AudioAppSourceDto { Executable = raw, Enabled = true, Volume = 1.0f });
        }
        AddAppSourceBox.Clear();
    }

    private void RemoveAppSource_Click(object sender, RoutedEventArgs e)
    {
        if (sender is Button btn && btn.Tag is AudioAppSourceDto item)
            _appSources.Remove(item);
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
