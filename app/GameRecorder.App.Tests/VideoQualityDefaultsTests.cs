using System.Text.Json;
using GameRecorder.App.Models;
using Xunit;

namespace GameRecorder.App.Tests;

public sealed class VideoQualityDefaultsTests
{
    [Fact]
    public void Defaults_MatchTheHighPreset()
    {
        var video = new VideoQualityConfigDto();

        Assert.Equal("high", video.QualityPreset);
        Assert.Equal("quality", video.Preset);
        Assert.Equal((1920u, 1080u, 60u), (video.Width, video.Height, video.Fps));
    }

    [Fact]
    public void CqVbr_SerializesOnlyTheFieldsTheEngineExpects()
    {
        var json = JsonSerializer.Serialize(new VideoQualityConfigDto().RateControl);

        using var doc = JsonDocument.Parse(json);
        var fields = doc.RootElement.EnumerateObject().ToDictionary(p => p.Name, p => p.Value.ToString());
        Assert.Equal(
            new Dictionary<string, string> { ["mode"] = "cq_vbr", ["cq"] = "19", ["max_bitrate_kbps"] = "50000" },
            fields);
    }
}
