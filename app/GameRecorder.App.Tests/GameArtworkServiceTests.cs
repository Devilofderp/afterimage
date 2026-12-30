using System.IO;
using System.Net;
using System.Net.Http;
using System.Text;
using GameRecorder.App.Models;
using GameRecorder.App.Services;
using Xunit;

namespace GameRecorder.App.Tests;

public sealed class GameArtworkServiceTests
{
    [Theory]
    [InlineData("Overwatch", "Overwatch\u00AE", true)]
    [InlineData("Overwatch", "Overwatch 2", true)]
    [InlineData("Overwatch", "Overwatch\u00AE Starter Pack 2026: Season 6", false)]
    [InlineData("Moonlighter 2 The Endless Vault Demo", "Moonlighter 2: The Endless Vault Demo", true)]
    [InlineData("Moonlighter 2 The Endless Vault Demo", "Moonlighter 2: The Endless Vault", true)]
    [InlineData("Moonlighter 2 The Endless Vault Demo", "Moonlighter 2: The Endless Vault - Official Soundtrack", false)]
    [InlineData("Piece and Quiet A Stained Glass Restoration", "Piece and Quiet: A Stained Glass Restoration", true)]
    [InlineData("Piece & Quiet: A Stained Glass Restoration", "Piece and Quiet: A Stained Glass Restoration", true)]
    [InlineData("RimWorld", "RimWorld", true)]
    [InlineData("RimWorld", "RimWorld - Biotech", false)]
    [InlineData("RimWorld", "RimWorld - Odyssey", false)]
    [InlineData("ZERO Sievert", "ZERO Sievert", true)]
    [InlineData("ZERO Sievert", "ZERO Sievert 2", false)]
    [InlineData("Saleblazers", "Saleblazers", true)]
    public void StrictTitleMatching_MatchesRealTitlesAndRejectsDlcAndWrongSequels(
        string recorded,
        string candidate,
        bool expectedMatch)
    {
        Assert.Equal(expectedMatch, GameArtworkService.IsStrictTitleMatch(recorded, candidate));
    }

    [Fact]
    public void Routing_UsesCoverArtOnlyForGameSessionsAndNeverForClipsOrDesktop()
    {
        var gameSession = new RecordingEntryDto { Kind = "session", GameName = "Overwatch" };
        var leagueSession = new RecordingEntryDto { Kind = "session", GameName = "League of Legends" };
        var desktopSession = new RecordingEntryDto { Kind = "session", GameName = "Desktop" };
        var allMonitorsSession = new RecordingEntryDto { Kind = "session", GameName = "Desktop_AllMonitors" };
        var blankSession = new RecordingEntryDto { Kind = "session", GameName = "  " };
        var gameClip = new RecordingEntryDto { Kind = "clip", GameName = "Overwatch" };
        var leagueClip = new RecordingEntryDto { Kind = "clip", GameName = "League of Legends" };

        Assert.True(GameArtworkService.ShouldUseGameCoverArtwork(gameSession));
        Assert.True(GameArtworkService.ShouldUseGameCoverArtwork(leagueSession));
        Assert.False(GameArtworkService.ShouldUseGameCoverArtwork(desktopSession));
        Assert.False(GameArtworkService.ShouldUseGameCoverArtwork(allMonitorsSession));
        Assert.False(GameArtworkService.ShouldUseGameCoverArtwork(blankSession));
        Assert.False(GameArtworkService.ShouldUseGameCoverArtwork(gameClip));
        Assert.False(GameArtworkService.ShouldUseGameCoverArtwork(leagueClip));
    }

    [Fact]
    public void CuratedNonSteamLookup_ProvidesPublicUrlsForLeagueAndValorant()
    {
        var lolUrls = GameArtworkService.GetCuratedNonSteamArtworkUrls("League of Legends");
        var valUrls = GameArtworkService.GetCuratedNonSteamArtworkUrls("VALORANT");
        var unknownUrls = GameArtworkService.GetCuratedNonSteamArtworkUrls("RimWorld");

        Assert.NotEmpty(lolUrls);
        Assert.NotEmpty(valUrls);
        Assert.Empty(unknownUrls);
    }

    [Fact]
    public void SteamVdfAndAcfParsers_ExtractLibrariesAndManifests()
    {
        const string vdf = """
        "libraryfolders"
        {
            "0"
            {
                "path"      "C:\\Program Files (x86)\\Steam"
            }
            "1"
            {
                "path"      "H:\\SteamLibrary"
            }
        }
        """;

        var libs = GameArtworkService.ParseSteamLibraryFoldersVdf(vdf);
        Assert.Equal(2, libs.Count);
        Assert.Contains(@"C:\Program Files (x86)\Steam", libs);
        Assert.Contains(@"H:\SteamLibrary", libs);

        const string acf = """
        "AppState"
        {
            "appid"         "294100"
            "name"          "RimWorld"
            "installdir"    "RimWorld"
        }
        """;

        var manifest = GameArtworkService.ParseSteamAppManifestAcf(acf);
        Assert.NotNull(manifest);
        Assert.Equal("294100", manifest!.AppId);
        Assert.Equal("RimWorld", manifest.Name);
        Assert.Equal("RimWorld", manifest.InstallDir);
    }

    [Fact]
    public async Task Tier1LocalSteamCache_SupportsBothModernSubdirAndLegacyFlatLayouts()
    {
        var tmpRoot = Path.Combine(Path.GetTempPath(), $"afterimage_art_t1_{Guid.NewGuid():N}");
        var steamRoot = Path.Combine(tmpRoot, "Steam");
        var steamApps = Path.Combine(steamRoot, "steamapps");
        var libCache = Path.Combine(steamRoot, "appcache", "librarycache");
        var artCache = Path.Combine(tmpRoot, "artwork_cache");

        Directory.CreateDirectory(steamApps);
        Directory.CreateDirectory(Path.Combine(libCache, "294100"));

        try
        {
            await File.WriteAllTextAsync(
                Path.Combine(steamApps, "appmanifest_294100.acf"),
                "\"AppState\"\n{\n\"appid\" \"294100\"\n\"name\" \"RimWorld\"\n\"installdir\" \"RimWorld\"\n}");
            await File.WriteAllTextAsync(
                Path.Combine(steamApps, "appmanifest_1782120.acf"),
                "\"AppState\"\n{\n\"appid\" \"1782120\"\n\"name\" \"ZERO Sievert\"\n\"installdir\" \"ZERO Sievert\"\n}");

            // Valid minimal JPEG payloads >= 2048 bytes (distinguishable sizes to verify priority)
            var headerJpeg = CreateFakeJpegBytes(4096);
            var heroJpeg = CreateFakeJpegBytes(8192);
            // Modern hashed subdir layout: <librarycache>\294100\<hash>\library_header.jpg must beat library_hero.jpg!
            var hashHeaderDir = Path.Combine(libCache, "294100", "88d319d95e47");
            var hashHeroDir = Path.Combine(libCache, "294100", "6d7bd7e3d848");
            Directory.CreateDirectory(hashHeaderDir);
            Directory.CreateDirectory(hashHeroDir);
            await File.WriteAllBytesAsync(Path.Combine(hashHeroDir, "library_hero.jpg"), heroJpeg);
            await File.WriteAllBytesAsync(Path.Combine(hashHeaderDir, "library_header.jpg"), headerJpeg);
            // Legacy flat layout: <librarycache>\1782120_header.jpg
            await File.WriteAllBytesAsync(Path.Combine(libCache, "1782120_header.jpg"), headerJpeg);

            var svc = new GameArtworkService(
                cacheDir: artCache,
                steamRootOverride: steamRoot,
                allowNetwork: false);

            var rimArt = await svc.ResolveArtworkAsync("RimWorld");
            var zsArt = await svc.ResolveArtworkAsync("ZERO Sievert");
            var desktopArt = await svc.ResolveArtworkAsync("Desktop");

            Assert.NotNull(rimArt);
            Assert.True(File.Exists(rimArt));
            Assert.StartsWith(artCache, rimArt, StringComparison.OrdinalIgnoreCase);
            Assert.Equal(headerJpeg.Length, new FileInfo(rimArt!).Length);

            Assert.NotNull(zsArt);
            Assert.True(File.Exists(zsArt));
            Assert.StartsWith(artCache, zsArt, StringComparison.OrdinalIgnoreCase);

            Assert.Null(desktopArt);
        }
        finally
        {
            if (Directory.Exists(tmpRoot))
                Directory.Delete(tmpRoot, recursive: true);
        }
    }

    [Fact]
    public async Task Tier2SteamStoreSearchAndMissCooldown_ResolveExactAppAndCacheNegativeMisses()
    {
        var tmpRoot = Path.Combine(Path.GetTempPath(), $"afterimage_art_t2_{Guid.NewGuid():N}");
        var artCache = Path.Combine(tmpRoot, "artwork_cache");
        var fakeJpeg = CreateFakeJpegBytes(4096);
        int unknownRequests = 0;

        var handler = new StubHttpMessageHandler(req =>
        {
            var url = req.RequestUri!.AbsoluteUri;
            if (url.Contains("storesearch", StringComparison.OrdinalIgnoreCase) &&
                url.Contains("ZERO%20Sievert", StringComparison.OrdinalIgnoreCase))
            {
                // Intentionally place sequel first to verify strict match picks 1782120 instead of 4210060.
                const string json = """
                {
                  "items": [
                    { "id": 4210060, "name": "ZERO Sievert 2" },
                    { "id": 1782120, "name": "ZERO Sievert" }
                  ]
                }
                """;
                return new HttpResponseMessage(HttpStatusCode.OK)
                {
                    Content = new StringContent(json, Encoding.UTF8, "application/json")
                };
            }
            if (url.Contains("appdetails?appids=1782120", StringComparison.OrdinalIgnoreCase))
            {
                const string json = """
                {
                  "1782120": {
                    "success": true,
                    "data": {
                      "header_image": "https://cdn.example.test/1782120/hashed_header.jpg"
                    }
                  }
                }
                """;
                return new HttpResponseMessage(HttpStatusCode.OK)
                {
                    Content = new StringContent(json, Encoding.UTF8, "application/json")
                };
            }
            if (url == "https://cdn.example.test/1782120/hashed_header.jpg")
            {
                return new HttpResponseMessage(HttpStatusCode.OK)
                {
                    Content = new ByteArrayContent(fakeJpeg)
                };
            }
            if (url.Contains("TotallyUnknownAppXYZ", StringComparison.OrdinalIgnoreCase))
            {
                Interlocked.Increment(ref unknownRequests);
                return new HttpResponseMessage(HttpStatusCode.OK)
                {
                    Content = new StringContent("{\"items\":[]}", Encoding.UTF8, "application/json")
                };
            }
            return new HttpResponseMessage(HttpStatusCode.NotFound);
        });

        try
        {
            using var http = new HttpClient(handler);
            var svc = new GameArtworkService(
                cacheDir: artCache,
                httpClient: http,
                steamRootOverride: Path.Combine(tmpRoot, "NoSteam"),
                allowNetwork: true);

            var resolved = await svc.ResolveArtworkAsync("ZERO Sievert");
            Assert.NotNull(resolved);
            Assert.True(File.Exists(resolved));

            // Miss cooldown check: second lookup for unknown title must not re-hit network.
            var miss1 = await svc.ResolveArtworkAsync("TotallyUnknownAppXYZ");
            var miss2 = await svc.ResolveArtworkAsync("TotallyUnknownAppXYZ");
            Assert.Null(miss1);
            Assert.Null(miss2);
            Assert.Equal(1, unknownRequests);
        }
        finally
        {
            if (Directory.Exists(tmpRoot))
                Directory.Delete(tmpRoot, recursive: true);
        }
    }

    private static byte[] CreateFakeJpegBytes(int length)
    {
        var data = new byte[length];
        data[0] = 0xFF;
        data[1] = 0xD8;
        data[2] = 0xFF;
        data[3] = 0xE0;
        return data;
    }

    private sealed class StubHttpMessageHandler : HttpMessageHandler
    {
        private readonly Func<HttpRequestMessage, HttpResponseMessage> _responder;
        public StubHttpMessageHandler(Func<HttpRequestMessage, HttpResponseMessage> responder) => _responder = responder;
        protected override Task<HttpResponseMessage> SendAsync(HttpRequestMessage request, CancellationToken cancellationToken) =>
            Task.FromResult(_responder(request));
    }
}
