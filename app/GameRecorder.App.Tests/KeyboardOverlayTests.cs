using GameRecorder.App.Models;
using GameRecorder.App.Services;
using Xunit;

namespace GameRecorder.App.Tests;

public sealed class KeyboardOverlayTests
{
    [Fact]
    public void MasterOff_SuppressesBothBurnInAndOnScreen_WhilePreservingSubToggles()
    {
        var cfg = new KeyboardOverlayConfigDto
        {
            BurnIntoRecording = false,
            ShowOnScreen = true,
            DisableInDesktopMode = false,
        };

        Assert.False(KeyboardOverlayPolicy.AreSubOptionsEnabled(cfg.BurnIntoRecording));
        Assert.False(KeyboardOverlayPolicy.ShouldBurnIntoRecording(cfg, isGameActive: true));
        Assert.False(KeyboardOverlayPolicy.ShouldBurnIntoRecording(cfg, isGameActive: false));
        Assert.False(KeyboardOverlayPolicy.ShouldShowOnScreen(cfg, isGameActive: true));
        Assert.False(KeyboardOverlayPolicy.ShouldShowOnScreen(cfg, isGameActive: false));
        // Sub-toggle preference remains preserved in DTO when Master is toggled OFF.
        Assert.True(cfg.ShowOnScreen);
    }

    [Fact]
    public void MasterOn_EnablesBurnIn_AndHonorsShowOnScreenAndDesktopHide()
    {
        var cfg = new KeyboardOverlayConfigDto
        {
            BurnIntoRecording = true,
            ShowOnScreen = false,
            DisableInDesktopMode = true,
        };

        Assert.True(KeyboardOverlayPolicy.AreSubOptionsEnabled(cfg.BurnIntoRecording));
        // Game active: burns in, does not show on screen because ShowOnScreen is false.
        Assert.True(KeyboardOverlayPolicy.ShouldBurnIntoRecording(cfg, isGameActive: true));
        Assert.False(KeyboardOverlayPolicy.ShouldShowOnScreen(cfg, isGameActive: true));
        // Desktop capture: hidden automatically because DisableInDesktopMode is true.
        Assert.False(KeyboardOverlayPolicy.ShouldBurnIntoRecording(cfg, isGameActive: false));
        Assert.False(KeyboardOverlayPolicy.ShouldShowOnScreen(cfg, isGameActive: false));

        // Enable live on-screen display while playing.
        cfg.ShowOnScreen = true;
        Assert.True(KeyboardOverlayPolicy.ShouldShowOnScreen(cfg, isGameActive: true));
        Assert.False(KeyboardOverlayPolicy.ShouldShowOnScreen(cfg, isGameActive: false));

        // Allow during desktop capture too.
        cfg.DisableInDesktopMode = false;
        Assert.True(KeyboardOverlayPolicy.ShouldBurnIntoRecording(cfg, isGameActive: false));
        Assert.True(KeyboardOverlayPolicy.ShouldShowOnScreen(cfg, isGameActive: false));
    }
}
