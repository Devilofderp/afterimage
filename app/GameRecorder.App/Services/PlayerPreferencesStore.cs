using System.IO;
using System.Text.Json;
using System.Text.Json.Serialization;

namespace GameRecorder.App.Services;

public sealed class PlayerPreferences
{
    [JsonPropertyName("volume_percent")]
    public double VolumePercent { get; set; } = 100.0;

    [JsonPropertyName("muted")]
    public bool Muted { get; set; }

    public PlayerPreferences Normalized() => new()
    {
        VolumePercent = double.IsFinite(VolumePercent)
            ? Math.Round(Math.Clamp(VolumePercent, 0.0, 100.0), 1)
            : 100.0,
        Muted = Muted,
    };
}

/// <summary>
/// Persists lightweight player UI preferences (master volume and mute state)
/// under %LOCALAPPDATA%\Afterimage\player_prefs.json (or portable exe folder when portable mode is active).
/// </summary>
public static class PlayerPreferencesStore
{
    private const string AppFolderName = "Afterimage";
    private const string PrefsFileName = "player_prefs.json";

    private static readonly JsonSerializerOptions JsonOpts = new()
    {
        WriteIndented = true,
        PropertyNameCaseInsensitive = true,
    };

    public static string DefaultPreferencesPath()
    {
        var baseDir = AppContext.BaseDirectory;
        if (!string.IsNullOrWhiteSpace(baseDir) &&
            (File.Exists(Path.Combine(baseDir, "config.toml")) ||
             File.Exists(Path.Combine(baseDir, "portable.flag"))))
        {
            return Path.Combine(baseDir, PrefsFileName);
        }

        var localAppData = Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData);
        if (!string.IsNullOrWhiteSpace(localAppData))
            return Path.Combine(localAppData, AppFolderName, PrefsFileName);

        return Path.Combine(baseDir, PrefsFileName);
    }

    public static PlayerPreferences Load(string? pathOverride = null)
    {
        var path = string.IsNullOrWhiteSpace(pathOverride) ? DefaultPreferencesPath() : pathOverride;
        try
        {
            if (!File.Exists(path))
                return new PlayerPreferences();
            var json = File.ReadAllText(path);
            var parsed = JsonSerializer.Deserialize<PlayerPreferences>(json, JsonOpts);
            return parsed?.Normalized() ?? new PlayerPreferences();
        }
        catch
        {
            return new PlayerPreferences();
        }
    }

    public static void Save(PlayerPreferences prefs, string? pathOverride = null)
    {
        var path = string.IsNullOrWhiteSpace(pathOverride) ? DefaultPreferencesPath() : pathOverride;
        var normalized = prefs.Normalized();
        try
        {
            var dir = Path.GetDirectoryName(path);
            if (!string.IsNullOrWhiteSpace(dir))
                Directory.CreateDirectory(dir);

            var tmpPath = $"{path}.{Environment.ProcessId}.tmp";
            var json = JsonSerializer.Serialize(normalized, JsonOpts);
            File.WriteAllText(tmpPath, json);
            File.Move(tmpPath, path, overwrite: true);
        }
        catch
        {
            // Non-fatal: never interrupt video playback if preferences disk write fails.
        }
    }
}
