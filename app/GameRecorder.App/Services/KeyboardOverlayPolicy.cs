using GameRecorder.App.Models;

namespace GameRecorder.App.Services;

public static class KeyboardOverlayPolicy
{
    public static bool AreSubOptionsEnabled(bool masterEnabled) => masterEnabled;

    public static bool ShouldBurnIntoRecording(KeyboardOverlayConfigDto cfg, bool isGameActive) =>
        cfg.BurnIntoRecording && (!cfg.DisableInDesktopMode || isGameActive);

    public static bool ShouldShowOnScreen(KeyboardOverlayConfigDto cfg, bool isGameActive) =>
        cfg.BurnIntoRecording && cfg.ShowOnScreen && (!cfg.DisableInDesktopMode || isGameActive);
}
