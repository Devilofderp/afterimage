using System.Collections.Concurrent;
using System.IO;
using System.Net.Http;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using System.Text.RegularExpressions;
using GameRecorder.App.Models;
using Microsoft.Win32;

namespace GameRecorder.App.Services;

/// <summary>
/// Resolves and caches 16:9 game cover artwork for Session cards without requiring any API keys.
/// Tier 1: Local Steam librarycache (offline, instant)
/// Tier 2: Curated public 16:9 key art for major non-Steam titles (e.g. League of Legends, VALORANT)
/// Tier 3: Public Steam Store Search + appdetails header image (strict normalized title matching)
/// Tier 4: Fallback to existing video-frame thumbnail
/// </summary>
public sealed class GameArtworkService
{
    public static GameArtworkService Shared { get; } = new();

    private static readonly TimeSpan MissCooldown = TimeSpan.FromHours(24);
    private static readonly string[] ImageExtensions = { ".jpg", ".jpeg", ".png", ".webp" };

    private static readonly HashSet<string> NonGameTitles = new(StringComparer.OrdinalIgnoreCase)
    {
        "",
        "desktop",
        "desktop allmonitors",
        "desktop all monitors",
        "recording",
        "screen",
        "monitor",
        "display",
        "clip",
        "export",
    };

    private static readonly string[] TrailingEditionSuffixes =
    {
        " open beta",
        " closed beta",
        " public test",
        " demo",
        " playtest",
        " prologue",
        " beta",
        " alpha",
        " trial",
        " ptr",
    };

    /// <summary>
    /// Exact franchise title equivalences where local exe/process naming differs slightly from Store naming.
    /// </summary>
    private static readonly Dictionary<string, string[]> FranchiseAliases = new(StringComparer.OrdinalIgnoreCase)
    {
        ["overwatch"] = new[] { "overwatch 2" },
        ["overwatch 2"] = new[] { "overwatch" },
        ["cs2"] = new[] { "counter strike 2" },
        ["counter strike 2"] = new[] { "cs2" },
    };

    /// <summary>
    /// Verified public 16:9 key-art URLs for popular non-Steam PC games (zero API keys).
    /// </summary>
    private static readonly Dictionary<string, string[]> CuratedNonSteamArtwork = new(StringComparer.OrdinalIgnoreCase)
    {
        ["league of legends"] = new[]
        {
            "https://cdn1.epicgames.com/offer/24b9b5e323bc40eea252a10cdd3b2f10/EGS_LeagueofLegends_RiotGames_S1_2560x1440-80471666c140f790f28dff68d72c384b",
            "https://cmsassets.rgpub.io/sanity/images/dsfx7636/news/565197caf987af4e4da307df6e2b235a28714736-837x469.jpg",
        },
        ["valorant"] = new[]
        {
            "https://media.valorant-api.com/maps/7eaecc1b-4337-bbf6-6ab9-04b8f06b3319/splash.png",
        },
    };

    private static readonly Regex PunctuationRegex = new(@"[^a-z0-9]+", RegexOptions.Compiled);
    private static readonly Regex VdfKeyValRegex = new(@"""([^""]+)""\s+""([^""]*)""", RegexOptions.Compiled);

    private readonly string _cacheDir;
    private readonly string _missesFilePath;
    private readonly HttpClient _http;
    private readonly string? _steamRootOverride;
    private readonly bool _allowNetwork;

    private readonly ConcurrentDictionary<string, string?> _memoryCache = new(StringComparer.OrdinalIgnoreCase);
    private readonly ConcurrentDictionary<string, Task<string?>> _inFlight = new(StringComparer.OrdinalIgnoreCase);
    private readonly object _missLock = new();
    private Dictionary<string, long>? _missesUtc;

    private readonly object _steamIndexLock = new();
    private SteamLocalIndex? _steamIndex;

    public sealed record SteamManifestEntry(string AppId, string Name, string InstallDir);

    private sealed class SteamLocalIndex
    {
        public string? LibraryCacheDir { get; init; }
        public Dictionary<string, string> NormalizedTitleToAppId { get; } = new(StringComparer.OrdinalIgnoreCase);
        public List<SteamManifestEntry> Manifests { get; } = new();
    }

    public GameArtworkService(
        string? cacheDir = null,
        HttpClient? httpClient = null,
        string? steamRootOverride = null,
        bool allowNetwork = true)
    {
        _cacheDir = string.IsNullOrWhiteSpace(cacheDir)
            ? Path.Combine(
                Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
                "Afterimage",
                "artwork")
            : cacheDir;
        _missesFilePath = Path.Combine(_cacheDir, "misses.json");
        _steamRootOverride = steamRootOverride;
        _allowNetwork = allowNetwork;

        if (httpClient != null)
        {
            _http = httpClient;
        }
        else
        {
            _http = new HttpClient { Timeout = TimeSpan.FromSeconds(8) };
            _http.DefaultRequestHeaders.UserAgent.ParseAdd("Afterimage/1.0");
        }
    }

    public string CacheDirectory => _cacheDir;

    /// <summary>
    /// Sessions resolve 16:9 game cover artwork; Clips ALWAYS keep their midpoint video-frame thumbnail.
    /// Desktop/monitor captures and unrecognized generic labels also keep their video-frame thumbnail.
    /// </summary>
    public static bool ShouldUseGameCoverArtwork(RecordingEntryDto entry)
    {
        if (entry == null || entry.IsClip)
            return false;

        return !IsNonGameTitle(entry.GameName);
    }

    public static bool IsNonGameTitle(string? rawGameName)
    {
        var norm = NormalizeTitle(rawGameName);
        if (string.IsNullOrEmpty(norm))
            return true;
        if (NonGameTitles.Contains(norm))
            return true;
        if (norm.StartsWith("desktop ", StringComparison.OrdinalIgnoreCase))
            return true;
        return false;
    }

    public static string NormalizeTitle(string? raw)
    {
        if (string.IsNullOrWhiteSpace(raw))
            return string.Empty;

        var cleaned = raw
            .Replace("\u00AE", "") // ®
            .Replace("\u2122", "") // ™
            .Replace("\u00A9", "") // ©
            .Replace("&", " and ")
            .Replace("'", "")
            .Replace("\u2019", "")
            .ToLowerInvariant();

        return PunctuationRegex.Replace(cleaned, " ").Trim();
    }

    public static string StripEditionSuffix(string normalizedTitle)
    {
        if (string.IsNullOrWhiteSpace(normalizedTitle))
            return string.Empty;

        string current = normalizedTitle.Trim();
        bool changed;
        do
        {
            changed = false;
            foreach (var suffix in TrailingEditionSuffixes)
            {
                if (current.EndsWith(suffix, StringComparison.OrdinalIgnoreCase) &&
                    current.Length > suffix.Length + 1)
                {
                    current = current[..^suffix.Length].Trim();
                    changed = true;
                    break;
                }
            }
        } while (changed);

        return current;
    }

    public static IReadOnlyList<string> BuildSearchCandidates(string rawGameName)
    {
        var list = new List<string>();
        var seen = new HashSet<string>(StringComparer.OrdinalIgnoreCase);

        void AddIfNew(string s)
        {
            var trimmed = s.Trim();
            if (!string.IsNullOrEmpty(trimmed) && seen.Add(trimmed))
                list.Add(trimmed);
        }

        var norm = NormalizeTitle(rawGameName);
        if (string.IsNullOrEmpty(norm))
            return list;

        AddIfNew(norm);

        var stripped = StripEditionSuffix(norm);
        if (!string.Equals(stripped, norm, StringComparison.OrdinalIgnoreCase))
            AddIfNew(stripped);

        if (FranchiseAliases.TryGetValue(norm, out var aliases))
        {
            foreach (var alias in aliases)
                AddIfNew(alias);
        }
        else if (FranchiseAliases.TryGetValue(stripped, out var strippedAliases))
        {
            foreach (var alias in strippedAliases)
                AddIfNew(alias);
        }

        return list;
    }

    /// <summary>
    /// Strict title match scoring (0 = reject, 90..100 = accept).
    /// Prevents false positives such as DLC packs, soundtracks, bundles, or wrong sequels
    /// (e.g. "ZERO Sievert" never matches "ZERO Sievert 2"; "RimWorld" never matches "RimWorld - Biotech").
    /// </summary>
    public static int ScoreTitleMatch(string recordedGameName, string candidateTitle)
    {
        var recNorm = NormalizeTitle(recordedGameName);
        var candNorm = NormalizeTitle(candidateTitle);
        if (string.IsNullOrEmpty(recNorm) || string.IsNullOrEmpty(candNorm))
            return 0;

        // 1. Exact normalized match (e.g. "Overwatch" == "Overwatch®", "Piece and Quiet A Stained Glass Restoration" == "Piece and Quiet: A Stained Glass Restoration").
        if (string.Equals(recNorm, candNorm, StringComparison.OrdinalIgnoreCase))
            return 100;

        // 2. Demo/beta/playtest suffix stripped from recorded game matches main title (e.g. "Moonlighter 2 The Endless Vault Demo" -> "Moonlighter 2: The Endless Vault").
        var recBase = StripEditionSuffix(recNorm);
        if (!string.Equals(recBase, recNorm, StringComparison.OrdinalIgnoreCase) &&
            string.Equals(recBase, candNorm, StringComparison.OrdinalIgnoreCase))
            return 95;

        // 3. Recorded base matches demo/playtest store entry only if recorded itself also had an edition suffix.
        var candBase = StripEditionSuffix(candNorm);
        if (!string.Equals(recBase, recNorm, StringComparison.OrdinalIgnoreCase) &&
            string.Equals(recBase, candBase, StringComparison.OrdinalIgnoreCase))
            return 92;

        // 4. Explicit franchise alias (e.g. "Overwatch" <-> "Overwatch 2").
        if (FranchiseAliases.TryGetValue(recNorm, out var aliases) &&
            aliases.Any(a => string.Equals(a, candNorm, StringComparison.OrdinalIgnoreCase)))
            return 90;

        if (FranchiseAliases.TryGetValue(recBase, out var baseAliases) &&
            baseAliases.Any(a => string.Equals(a, candNorm, StringComparison.OrdinalIgnoreCase)))
            return 88;

        return 0;
    }

    public static bool IsStrictTitleMatch(string recordedGameName, string candidateTitle) =>
        ScoreTitleMatch(recordedGameName, candidateTitle) > 0;

    public static IReadOnlyList<string> GetCuratedNonSteamArtworkUrls(string rawGameName)
    {
        var norm = NormalizeTitle(rawGameName);
        if (CuratedNonSteamArtwork.TryGetValue(norm, out var urls))
            return urls;

        var stripped = StripEditionSuffix(norm);
        if (CuratedNonSteamArtwork.TryGetValue(stripped, out var baseUrls))
            return baseUrls;

        return Array.Empty<string>();
    }

    public static List<string> ParseSteamLibraryFoldersVdf(string vdfContent)
    {
        var folders = new List<string>();
        var seen = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        if (string.IsNullOrWhiteSpace(vdfContent))
            return folders;

        foreach (Match m in VdfKeyValRegex.Matches(vdfContent))
        {
            var key = m.Groups[1].Value;
            if (!string.Equals(key, "path", StringComparison.OrdinalIgnoreCase))
                continue;
            var rawVal = m.Groups[2].Value.Replace(@"\\", @"\").Trim();
            if (!string.IsNullOrEmpty(rawVal) && seen.Add(rawVal))
                folders.Add(rawVal);
        }
        return folders;
    }

    public static SteamManifestEntry? ParseSteamAppManifestAcf(string acfContent)
    {
        if (string.IsNullOrWhiteSpace(acfContent))
            return null;

        string? appId = null;
        string? name = null;
        string? installDir = null;

        foreach (Match m in VdfKeyValRegex.Matches(acfContent))
        {
            var key = m.Groups[1].Value;
            var val = m.Groups[2].Value.Replace(@"\\", @"\").Trim();
            if (string.Equals(key, "appid", StringComparison.OrdinalIgnoreCase) && appId == null)
                appId = val;
            else if (string.Equals(key, "name", StringComparison.OrdinalIgnoreCase) && name == null)
                name = val;
            else if (string.Equals(key, "installdir", StringComparison.OrdinalIgnoreCase) && installDir == null)
                installDir = val;
        }

        if (string.IsNullOrWhiteSpace(appId))
            return null;

        return new SteamManifestEntry(appId, name ?? string.Empty, installDir ?? string.Empty);
    }

    /// <summary>
    /// Locates a local 16:9 Steam header or hero image inside Steam's `appcache\librarycache`,
    /// supporting both the modern `<appid>\header.jpg` subdir layout and legacy `<appid>_header.jpg` flat layout.
    /// </summary>
    public static string? FindLocalSteamArtworkFile(string? libraryCacheDir, string appId)
    {
        if (string.IsNullOrWhiteSpace(libraryCacheDir) || string.IsNullOrWhiteSpace(appId) || !Directory.Exists(libraryCacheDir))
            return null;

        var appDir = Path.Combine(libraryCacheDir, appId);
        var directHeaderCandidates = new[]
        {
            Path.Combine(appDir, "library_header.jpg"),
            Path.Combine(appDir, "library_header.png"),
            Path.Combine(appDir, "header.jpg"),
            Path.Combine(appDir, "header.png"),
            Path.Combine(libraryCacheDir, $"{appId}_library_header.jpg"),
            Path.Combine(libraryCacheDir, $"{appId}_header.jpg"),
            Path.Combine(libraryCacheDir, $"{appId}_header.png"),
        };

        foreach (var candidate in directHeaderCandidates)
        {
            if (File.Exists(candidate) && new FileInfo(candidate).Length >= 2048)
                return candidate;
        }

        // Steam 2024+ stores hashed subdirs inside <librarycache>\<appid>\<hash>\library_header.jpg (and header*.jpg).
        // Always prefer true cover headers (with title logo) over wide 1920x620 library_hero banners.
        if (Directory.Exists(appDir))
        {
            try
            {
                var nestedHeader = Directory.EnumerateFiles(appDir, "*header*.jpg", SearchOption.AllDirectories)
                    .Concat(Directory.EnumerateFiles(appDir, "*header*.png", SearchOption.AllDirectories))
                    .Where(p => !Path.GetFileName(p).Contains("blur", StringComparison.OrdinalIgnoreCase))
                    .OrderByDescending(p => Path.GetFileName(p).Equals("library_header.jpg", StringComparison.OrdinalIgnoreCase))
                    .ThenByDescending(p => Path.GetFileName(p).Equals("header.jpg", StringComparison.OrdinalIgnoreCase))
                    .FirstOrDefault(p => new FileInfo(p).Length >= 2048);
                if (nestedHeader != null)
                    return nestedHeader;
            }
            catch
            {
                // Ignore directory enumeration errors on restricted paths.
            }
        }

        var heroFallbacks = new[]
        {
            Path.Combine(appDir, "library_hero.jpg"),
            Path.Combine(libraryCacheDir, $"{appId}_library_hero.jpg"),
        };
        foreach (var candidate in heroFallbacks)
        {
            if (File.Exists(candidate) && new FileInfo(candidate).Length >= 2048)
                return candidate;
        }

        if (Directory.Exists(appDir))
        {
            try
            {
                var nestedHero = Directory.EnumerateFiles(appDir, "*library_hero*.jpg", SearchOption.AllDirectories)
                    .Where(p => !Path.GetFileName(p).Contains("blur", StringComparison.OrdinalIgnoreCase))
                    .FirstOrDefault(p => new FileInfo(p).Length >= 2048);
                if (nestedHero != null)
                    return nestedHero;
            }
            catch
            {
            }
        }

        return null;
    }

    public static string BuildCacheKey(string rawGameName)
    {
        var norm = NormalizeTitle(rawGameName);
        var slug = Regex.Replace(norm, @"[^a-z0-9]+", "_").Trim('_');
        if (slug.Length > 40)
            slug = slug[..40].TrimEnd('_');
        if (string.IsNullOrEmpty(slug))
            slug = "game";

        var hashBytes = SHA256.HashData(Encoding.UTF8.GetBytes(norm));
        var shortHash = Convert.ToHexString(hashBytes[..4]).ToLowerInvariant();
        return $"{slug}_{shortHash}";
    }

    /// <summary>
    /// Fast, non-blocking check for already-cached local artwork (memory or disk).
    /// </summary>
    public string? TryGetCachedArtworkPath(string? rawGameName)
    {
        if (IsNonGameTitle(rawGameName))
            return null;

        var norm = NormalizeTitle(rawGameName);
        if (_memoryCache.TryGetValue(norm, out var memPath))
        {
            if (memPath == null || File.Exists(memPath))
                return memPath;
            _memoryCache.TryRemove(norm, out _);
        }

        var diskPath = FindCachedFileOnDisk(rawGameName!);
        if (diskPath != null)
        {
            _memoryCache[norm] = diskPath;
            return diskPath;
        }

        return null;
    }

    /// <summary>
    /// Resolves 16:9 artwork asynchronously off the UI thread with deduplication and persistent disk caching.
    /// </summary>
    public Task<string?> ResolveArtworkAsync(string? rawGameName, CancellationToken ct = default)
    {
        if (IsNonGameTitle(rawGameName))
            return Task.FromResult<string?>(null);

        var norm = NormalizeTitle(rawGameName);
        var cached = TryGetCachedArtworkPath(rawGameName);
        if (cached != null)
            return Task.FromResult<string?>(cached);

        if (IsRecentMiss(norm))
        {
            _memoryCache[norm] = null;
            return Task.FromResult<string?>(null);
        }

        var task = _inFlight.GetOrAdd(norm, _ => ResolveAndCacheCoreAsync(rawGameName!, norm));
        if (!ct.CanBeCanceled)
            return task;

        return task.WaitAsync(ct);
    }

    private async Task<string?> ResolveAndCacheCoreAsync(string rawGameName, string normKey)
    {
        try
        {
            Directory.CreateDirectory(_cacheDir);

            // Re-check disk in case another run populated it.
            var existing = FindCachedFileOnDisk(rawGameName);
            if (existing != null)
            {
                _memoryCache[normKey] = existing;
                return existing;
            }

            // Tier 1: Local Steam librarycache (offline, instant)
            var localSteamArt = TryResolveFromLocalSteamCache(rawGameName);
            if (localSteamArt != null)
            {
                var cachedLocal = CopyToArtworkCache(rawGameName, localSteamArt);
                if (cachedLocal != null)
                {
                    _memoryCache[normKey] = cachedLocal;
                    ClearMiss(normKey);
                    return cachedLocal;
                }
            }

            if (_allowNetwork)
            {
                // Tier 3 (fast path for known non-Steam games like League of Legends, VALORANT)
                var curatedUrls = GetCuratedNonSteamArtworkUrls(rawGameName);
                foreach (var url in curatedUrls)
                {
                    var saved = await TryDownloadToCacheAsync(rawGameName, url).ConfigureAwait(false);
                    if (saved != null)
                    {
                        _memoryCache[normKey] = saved;
                        ClearMiss(normKey);
                        return saved;
                    }
                }

                // Tier 2: Public Steam Store Search + appdetails (strict title match, zero API key)
                var steamWebArt = await TryResolveFromSteamStoreAsync(rawGameName).ConfigureAwait(false);
                if (steamWebArt != null)
                {
                    _memoryCache[normKey] = steamWebArt;
                    ClearMiss(normKey);
                    return steamWebArt;
                }
            }

            RecordMiss(normKey);
            _memoryCache[normKey] = null;
            return null;
        }
        catch
        {
            return null;
        }
        finally
        {
            _inFlight.TryRemove(normKey, out _);
        }
    }

    private string? FindCachedFileOnDisk(string rawGameName)
    {
        if (!Directory.Exists(_cacheDir))
            return null;

        var key = BuildCacheKey(rawGameName);
        foreach (var ext in ImageExtensions)
        {
            var path = Path.Combine(_cacheDir, key + ext);
            if (File.Exists(path) && new FileInfo(path).Length >= 2048)
                return path;
        }
        return null;
    }

    private string? CopyToArtworkCache(string rawGameName, string sourceFile)
    {
        try
        {
            Directory.CreateDirectory(_cacheDir);
            var ext = Path.GetExtension(sourceFile).ToLowerInvariant();
            if (!ImageExtensions.Contains(ext))
                ext = ".jpg";

            var dest = Path.Combine(_cacheDir, BuildCacheKey(rawGameName) + ext);
            var tmp = dest + ".tmp";
            File.Copy(sourceFile, tmp, overwrite: true);
            File.Move(tmp, dest, overwrite: true);
            return dest;
        }
        catch
        {
            return null;
        }
    }

    private string? TryResolveFromLocalSteamCache(string rawGameName)
    {
        var index = GetOrBuildSteamLocalIndex();
        if (index.LibraryCacheDir == null)
            return null;

        // Fast exact normalized lookup first
        foreach (var candidate in BuildSearchCandidates(rawGameName))
        {
            if (index.NormalizedTitleToAppId.TryGetValue(candidate, out var directAppId))
            {
                var found = FindLocalSteamArtworkFile(index.LibraryCacheDir, directAppId);
                if (found != null)
                    return found;
            }
        }

        // Strict scored scan across all installed Steam manifests
        var best = index.Manifests
            .Select(m => new
            {
                m.AppId,
                Score = Math.Max(
                    ScoreTitleMatch(rawGameName, m.Name),
                    ScoreTitleMatch(rawGameName, m.InstallDir))
            })
            .Where(x => x.Score > 0)
            .OrderByDescending(x => x.Score)
            .ToList();

        foreach (var match in best)
        {
            var found = FindLocalSteamArtworkFile(index.LibraryCacheDir, match.AppId);
            if (found != null)
                return found;
        }

        return null;
    }

    private SteamLocalIndex GetOrBuildSteamLocalIndex()
    {
        lock (_steamIndexLock)
        {
            if (_steamIndex != null)
                return _steamIndex;

            var steamRoot = ResolveSteamRootPath();
            var idx = new SteamLocalIndex
            {
                LibraryCacheDir = steamRoot != null ? Path.Combine(steamRoot, "appcache", "librarycache") : null,
            };

            if (steamRoot != null && Directory.Exists(steamRoot))
            {
                var libRoots = new List<string> { steamRoot };
                var vdfPath = Path.Combine(steamRoot, "steamapps", "libraryfolders.vdf");
                if (File.Exists(vdfPath))
                {
                    try
                    {
                        var vdfText = File.ReadAllText(vdfPath);
                        foreach (var dir in ParseSteamLibraryFoldersVdf(vdfText))
                        {
                            if (!libRoots.Contains(dir, StringComparer.OrdinalIgnoreCase))
                                libRoots.Add(dir);
                        }
                    }
                    catch
                    {
                        // Ignore unreadable VDF.
                    }
                }

                foreach (var libRoot in libRoots)
                {
                    var steamappsDir = Path.Combine(libRoot, "steamapps");
                    if (!Directory.Exists(steamappsDir))
                        continue;

                    IEnumerable<string> manifests;
                    try
                    {
                        manifests = Directory.EnumerateFiles(steamappsDir, "appmanifest_*.acf");
                    }
                    catch
                    {
                        continue;
                    }

                    foreach (var acfPath in manifests)
                    {
                        try
                        {
                            var entry = ParseSteamAppManifestAcf(File.ReadAllText(acfPath));
                            if (entry == null)
                                continue;

                            idx.Manifests.Add(entry);
                            var nameNorm = NormalizeTitle(entry.Name);
                            if (!string.IsNullOrEmpty(nameNorm))
                                idx.NormalizedTitleToAppId.TryAdd(nameNorm, entry.AppId);

                            var dirNorm = NormalizeTitle(entry.InstallDir);
                            if (!string.IsNullOrEmpty(dirNorm))
                                idx.NormalizedTitleToAppId.TryAdd(dirNorm, entry.AppId);
                        }
                        catch
                        {
                            // Ignore individual malformed manifests.
                        }
                    }
                }
            }

            _steamIndex = idx;
            return idx;
        }
    }

    private string? ResolveSteamRootPath()
    {
        if (!string.IsNullOrWhiteSpace(_steamRootOverride))
            return Directory.Exists(_steamRootOverride) ? _steamRootOverride : null;

        try
        {
            using var hkcu = Registry.CurrentUser.OpenSubKey(@"Software\Valve\Steam");
            var p = hkcu?.GetValue("SteamPath") as string;
            if (!string.IsNullOrWhiteSpace(p))
            {
                p = p.Replace('/', Path.DirectorySeparatorChar);
                if (Directory.Exists(p))
                    return p;
            }
        }
        catch { }

        try
        {
            using var hklm = Registry.LocalMachine.OpenSubKey(@"SOFTWARE\WOW6432Node\Valve\Steam");
            var p = hklm?.GetValue("InstallPath") as string;
            if (!string.IsNullOrWhiteSpace(p) && Directory.Exists(p))
                return p;
        }
        catch { }

        var fallbacks = new[]
        {
            @"C:\Program Files (x86)\Steam",
            @"C:\Program Files\Steam",
        };
        return fallbacks.FirstOrDefault(Directory.Exists);
    }

    private async Task<string?> TryResolveFromSteamStoreAsync(string rawGameName)
    {
        var rankedMatches = new List<(int Score, string AppId)>();
        var seenAppIds = new HashSet<string>(StringComparer.OrdinalIgnoreCase);

        foreach (var query in BuildSearchCandidates(rawGameName))
        {
            var url = $"https://store.steampowered.com/api/storesearch/?term={Uri.EscapeDataString(query)}&l=english&cc=US";
            try
            {
                using var resp = await _http.GetAsync(url).ConfigureAwait(false);
                if (!resp.IsSuccessStatusCode)
                    continue;

                var json = await resp.Content.ReadAsStringAsync().ConfigureAwait(false);
                using var doc = JsonDocument.Parse(json);
                if (!doc.RootElement.TryGetProperty("items", out var items) || items.ValueKind != JsonValueKind.Array)
                    continue;

                foreach (var item in items.EnumerateArray())
                {
                    if (!item.TryGetProperty("id", out var idElem) ||
                        !item.TryGetProperty("name", out var nameElem))
                        continue;

                    var appId = idElem.ValueKind == JsonValueKind.Number
                        ? idElem.GetInt64().ToString()
                        : idElem.GetString();
                    var itemName = nameElem.GetString();
                    if (string.IsNullOrWhiteSpace(appId) || string.IsNullOrWhiteSpace(itemName))
                        continue;

                    int score = ScoreTitleMatch(rawGameName, itemName);
                    if (score > 0 && seenAppIds.Add(appId))
                        rankedMatches.Add((score, appId));
                }

                if (rankedMatches.Any(m => m.Score >= 100))
                    break;
            }
            catch
            {
                // Transient network error — try next candidate or fall back cleanly.
            }
        }

        foreach (var match in rankedMatches.OrderByDescending(m => m.Score))
        {
            var candidateUrls = new List<string>();

            // Fetch appdetails first because newer Steam apps use content-hashed header_image URLs.
            var headerFromDetails = await TryFetchSteamAppDetailsHeaderUrlAsync(match.AppId).ConfigureAwait(false);
            if (!string.IsNullOrWhiteSpace(headerFromDetails))
                candidateUrls.Add(headerFromDetails);

            candidateUrls.Add($"https://shared.akamai.steamstatic.com/store_item_assets/steam/apps/{match.AppId}/capsule_616x353.jpg");
            candidateUrls.Add($"https://shared.akamai.steamstatic.com/store_item_assets/steam/apps/{match.AppId}/header.jpg");

            foreach (var imgUrl in candidateUrls.Distinct(StringComparer.OrdinalIgnoreCase))
            {
                var saved = await TryDownloadToCacheAsync(rawGameName, imgUrl).ConfigureAwait(false);
                if (saved != null)
                    return saved;
            }
        }

        return null;
    }

    private async Task<string?> TryFetchSteamAppDetailsHeaderUrlAsync(string appId)
    {
        try
        {
            var url = $"https://store.steampowered.com/api/appdetails?appids={Uri.EscapeDataString(appId)}&filters=basic";
            using var resp = await _http.GetAsync(url).ConfigureAwait(false);
            if (!resp.IsSuccessStatusCode)
                return null;

            var json = await resp.Content.ReadAsStringAsync().ConfigureAwait(false);
            using var doc = JsonDocument.Parse(json);
            if (!doc.RootElement.TryGetProperty(appId, out var appEntry))
                return null;
            if (!appEntry.TryGetProperty("success", out var okElem) || !okElem.GetBoolean())
                return null;
            if (!appEntry.TryGetProperty("data", out var dataElem))
                return null;

            if (dataElem.TryGetProperty("header_image", out var hdr) && hdr.ValueKind == JsonValueKind.String)
                return hdr.GetString();
        }
        catch
        {
            // Ignore and fall back to canonical Steam CDN URLs.
        }
        return null;
    }

    private async Task<string?> TryDownloadToCacheAsync(string rawGameName, string imageUrl)
    {
        try
        {
            using var resp = await _http.GetAsync(imageUrl).ConfigureAwait(false);
            if (!resp.IsSuccessStatusCode)
                return null;

            var bytes = await resp.Content.ReadAsByteArrayAsync().ConfigureAwait(false);
            if (bytes.Length < 2048)
                return null;

            var ext = DetectImageExtension(bytes);
            if (ext == null)
                return null;

            Directory.CreateDirectory(_cacheDir);
            var dest = Path.Combine(_cacheDir, BuildCacheKey(rawGameName) + ext);
            var tmp = dest + ".tmp";
            await File.WriteAllBytesAsync(tmp, bytes).ConfigureAwait(false);
            File.Move(tmp, dest, overwrite: true);
            return dest;
        }
        catch
        {
            return null;
        }
    }

    public static string? DetectImageExtension(byte[] bytes)
    {
        if (bytes == null || bytes.Length < 12)
            return null;

        // JPEG: FF D8 FF
        if (bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF)
            return ".jpg";

        // PNG: 89 50 4E 47 0D 0A 1A 0A
        if (bytes[0] == 0x89 && bytes[1] == 0x50 && bytes[2] == 0x4E && bytes[3] == 0x47)
            return ".png";

        // WebP: RIFF....WEBP
        if (bytes[0] == (byte)'R' && bytes[1] == (byte)'I' && bytes[2] == (byte)'F' && bytes[3] == (byte)'F' &&
            bytes[8] == (byte)'W' && bytes[9] == (byte)'E' && bytes[10] == (byte)'B' && bytes[11] == (byte)'P')
            return ".webp";

        return null;
    }

    private bool IsRecentMiss(string normKey)
    {
        lock (_missLock)
        {
            var misses = LoadMissesLocked();
            if (!misses.TryGetValue(normKey, out var ts))
                return false;

            var now = DateTimeOffset.UtcNow.ToUnixTimeSeconds();
            if (now - ts < (long)MissCooldown.TotalSeconds)
                return true;

            misses.Remove(normKey);
            SaveMissesLocked(misses);
            return false;
        }
    }

    private void RecordMiss(string normKey)
    {
        lock (_missLock)
        {
            var misses = LoadMissesLocked();
            misses[normKey] = DateTimeOffset.UtcNow.ToUnixTimeSeconds();
            SaveMissesLocked(misses);
        }
    }

    private void ClearMiss(string normKey)
    {
        lock (_missLock)
        {
            var misses = LoadMissesLocked();
            if (misses.Remove(normKey))
                SaveMissesLocked(misses);
        }
    }

    private Dictionary<string, long> LoadMissesLocked()
    {
        if (_missesUtc != null)
            return _missesUtc;

        _missesUtc = new Dictionary<string, long>(StringComparer.OrdinalIgnoreCase);
        try
        {
            if (File.Exists(_missesFilePath))
            {
                var parsed = JsonSerializer.Deserialize<Dictionary<string, long>>(File.ReadAllText(_missesFilePath));
                if (parsed != null)
                {
                    foreach (var kv in parsed)
                        _missesUtc[kv.Key] = kv.Value;
                }
            }
        }
        catch
        {
            // Ignore corrupted miss cache.
        }
        return _missesUtc;
    }

    private void SaveMissesLocked(Dictionary<string, long> misses)
    {
        try
        {
            Directory.CreateDirectory(_cacheDir);
            var json = JsonSerializer.Serialize(misses);
            File.WriteAllText(_missesFilePath, json);
        }
        catch
        {
            // Non-fatal cache write error.
        }
    }
}
