using GameRecorder.App.Services;
using Xunit;

namespace GameRecorder.App.Tests;

public sealed class ViewerFeaturesTests
{
    [Theory]
    [InlineData(100, 100, 100, 100, true)]
    [InlineData(100, 100, 103, 104, true)]   // distance = 5.0 px (< 6 px)
    [InlineData(100, 100, 106, 100, false)]  // distance = 6.0 px (drag)
    [InlineData(100, 100, 105, 105, false)]  // distance = 7.07 px (drag)
    [InlineData(100, 100, 80, 120, false)]
    public void VideoClickThreshold_AcceptsSmallClicksAndRejectsDrags(
        int startX, int startY, int endX, int endY, bool expected)
    {
        Assert.Equal(expected, ViewerTrimMath.IsClickWithinThreshold(startX, startY, endX, endY, maxMovementPx: 6));
    }

    [Fact]
    public void PixelToSecondsAndBack_RoundTripsAndClampsAtBounds()
    {
        Assert.Equal(0.0, ViewerTrimMath.PixelToSeconds(-20, 400, 60.0), 3);
        Assert.Equal(30.0, ViewerTrimMath.PixelToSeconds(200, 400, 60.0), 3);
        Assert.Equal(60.0, ViewerTrimMath.PixelToSeconds(550, 400, 60.0), 3);

        Assert.Equal(0.0, ViewerTrimMath.SecondsToPixel(-5, 400, 60.0), 3);
        Assert.Equal(200.0, ViewerTrimMath.SecondsToPixel(30, 400, 60.0), 3);
        Assert.Equal(400.0, ViewerTrimMath.SecondsToPixel(90, 400, 60.0), 3);
    }

    [Fact]
    public void ClampTrimHandles_NeverCrossAndEnforceMinimumSpan()
    {
        // Dragging In handle past Out clamps to Out - MinTrimSpanSecs
        var (in1, out1) = ViewerTrimMath.ClampTrimIn(candidateIn: 12.0, currentOut: 10.0, durationSecs: 30.0);
        Assert.Equal(9.9, in1, 3);
        Assert.Equal(10.0, out1, 3);

        // Dragging Out handle before In clamps to In + MinTrimSpanSecs
        var (in2, out2) = ViewerTrimMath.ClampTrimOut(candidateOut: 4.0, currentIn: 8.0, durationSecs: 30.0);
        Assert.Equal(8.0, in2, 3);
        Assert.Equal(8.1, out2, 3);

        // Clamping beyond duration stays within [0, duration]
        var (in3, out3) = ViewerTrimMath.ClampTrimOut(candidateOut: 99.0, currentIn: 2.0, durationSecs: 30.0);
        Assert.Equal(2.0, in3, 3);
        Assert.Equal(30.0, out3, 3);
    }

    [Fact]
    public void ClipSelectionSummaryAndExportFilename_FormatCleanly()
    {
        Assert.Equal("Clip: 00:05.0 – 00:17.5 (12.5s)", ViewerTrimMath.FormatClipSelectionSummary(5.0, 17.5));
        Assert.Equal("Clip: 00:10.0 – 01:25.0 (01:15.0)", ViewerTrimMath.FormatClipSelectionSummary(10.0, 85.0));

        Assert.Equal("Overwatch_clip_13s.mp4", ViewerTrimMath.BuildDefaultExportFileName("Overwatch", 5.0, 17.6));
        Assert.Equal("Piece_and_Quiet_clip_5s.mp4", ViewerTrimMath.BuildDefaultExportFileName("Piece:and*Quiet", 0.0, 5.0));
        Assert.Equal("Clip_clip_1s.mp4", ViewerTrimMath.BuildDefaultExportFileName("  ", 0.0, 0.2));
    }
}
