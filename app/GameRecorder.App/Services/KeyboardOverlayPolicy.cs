using GameRecorder.App.Models;

namespace GameRecorder.App.Services;

/// Pure visibility and hierarchy rules for the 3-control Keyboard & Mouse Overlay settings model:
/// - Master switch (`BurnIntoRecording`): when ON, always burns into recordings; when OFF, suppresses
///   both burn-in and on-screen display while preserving the user's sub-toggle selections.
/// - Sub-toggle 1 (`ShowOnScreen`): live click-through on-screen display while playing (WDA_EXCLUDEFROMCAPTURE).
/// - Sub-toggle 2 (`DisableInDesktopMode`): hides overlay automatically during desktop capture.
public static class KeyboardOverlayPolicy
{
    public static bool AreSubOptionsEnabled(bool masterEnabled) => masterEnabled;

    public static bool ShouldBurnIntoRecording(KeyboardOverlayConfigDto cfg, bool isGameActive) =>
        cfg.BurnIntoRecording && (!cfg.DisableInDesktopMode || isGameActive);

    public static bool ShouldShowOnScreen(KeyboardOverlayConfigDto cfg, bool isGameActive) =>
        cfg.BurnIntoRecording && cfg.ShowOnScreen && (!cfg.DisableInDesktopMode || isGameActive);
}
