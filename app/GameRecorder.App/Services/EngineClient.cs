using System.Diagnostics;
using System.IO;
using System.IO.Pipes;
using System.Text;
using System.Text.Json;
using System.Text.Json.Serialization;
using GameRecorder.App.Models;

namespace GameRecorder.App.Services;

public sealed class EngineClient
{
    private const string PipeName = "AfterimageEngine_v1";
    private long _reqId;

    private static readonly JsonSerializerOptions JsonOpts = new()
    {
        PropertyNameCaseInsensitive = true,
        DefaultIgnoreCondition = JsonIgnoreCondition.Never,
    };

    private sealed class RpcRequest
    {
        [JsonPropertyName("id")]
        public long Id { get; set; }

        [JsonPropertyName("method")]
        public string Method { get; set; } = "";

        [JsonPropertyName("params")]
        public object? Params { get; set; }
    }

    private sealed class RpcResponse
    {
        [JsonPropertyName("id")]
        public long Id { get; set; }

        [JsonPropertyName("ok")]
        public bool Ok { get; set; }

        [JsonPropertyName("result")]
        public JsonElement? Result { get; set; }

        [JsonPropertyName("error")]
        public string? Error { get; set; }
    }

    public async Task<bool> EnsureEngineRunningAsync(CancellationToken ct = default)
    {
        if (await PingAsync(ct))
            return true;

        var enginePath = LocateEngineExecutable();
        if (enginePath != null)
        {
            var psi = new ProcessStartInfo
            {
                FileName = enginePath,
                Arguments = "--tray",
                WorkingDirectory = Path.GetDirectoryName(enginePath) ?? AppContext.BaseDirectory,
                UseShellExecute = false,
                CreateNoWindow = true,
            };
            Process.Start(psi);

            for (int i = 0; i < 30; i++)
            {
                await Task.Delay(200, ct);
                if (await PingAsync(ct))
                    return true;
            }
        }
        return false;
    }

    public static string? LocateEngineExecutable()
    {
        var baseDir = AppContext.BaseDirectory;
        var candidates = new[]
        {
            Path.Combine(baseDir, "afterimage-engine.exe"),
            Path.GetFullPath(Path.Combine(baseDir, "..", "..", "..", "..", "..", "target", "release", "afterimage-engine.exe")),
            Path.GetFullPath(Path.Combine(baseDir, "..", "..", "..", "..", "..", "target", "debug", "afterimage-engine.exe")),
            Path.GetFullPath(Path.Combine(baseDir, "..", "target", "release", "afterimage-engine.exe")),
            Path.GetFullPath(Path.Combine(baseDir, "..", "target", "debug", "afterimage-engine.exe")),
        };
        return candidates.FirstOrDefault(File.Exists);
    }

    public async Task<bool> PingAsync(CancellationToken ct = default)
    {
        try
        {
            using var pipe = new NamedPipeClientStream(".", PipeName, PipeDirection.InOut, PipeOptions.Asynchronous);
            await pipe.ConnectAsync(350, ct);
            var json = "{\"id\":1,\"method\":\"Ping\",\"params\":{}}\n";
            var bytes = Encoding.UTF8.GetBytes(json);
            await pipe.WriteAsync(bytes, ct);
            await pipe.FlushAsync(ct);
            using var reader = new StreamReader(pipe, Encoding.UTF8, leaveOpen: true);
            var line = await reader.ReadLineAsync(ct);
            return !string.IsNullOrWhiteSpace(line) && line.Contains("\"ok\":true");
        }
        catch
        {
            return false;
        }
    }

    public async Task<T> CallAsync<T>(string method, object? parameters = null, int timeoutMs = 15000, CancellationToken ct = default)
    {
        var elem = await CallRawAsync(method, parameters, timeoutMs, ct);
        var val = elem.Deserialize<T>(JsonOpts);
        return val ?? throw new InvalidOperationException($"Engine returned null for {method}");
    }

    public async Task<JsonElement> CallRawAsync(string method, object? parameters = null, int timeoutMs = 15000, CancellationToken ct = default)
    {
        using var cts = CancellationTokenSource.CreateLinkedTokenSource(ct);
        cts.CancelAfter(timeoutMs);

        using var pipe = new NamedPipeClientStream(".", PipeName, PipeDirection.InOut, PipeOptions.Asynchronous);
        await pipe.ConnectAsync(Math.Min(timeoutMs, 3000), cts.Token);

        var req = new RpcRequest
        {
            Id = Interlocked.Increment(ref _reqId),
            Method = method,
            Params = parameters ?? new { },
        };
        var payload = JsonSerializer.Serialize(req, JsonOpts) + "\n";
        var bytes = Encoding.UTF8.GetBytes(payload);
        await pipe.WriteAsync(bytes, cts.Token);
        await pipe.FlushAsync(cts.Token);

        using var reader = new StreamReader(pipe, Encoding.UTF8, leaveOpen: true);
        var line = await reader.ReadLineAsync(cts.Token)
                   ?? throw new IOException($"Engine closed pipe on {method}");

        var resp = JsonSerializer.Deserialize<RpcResponse>(line, JsonOpts)
                   ?? throw new InvalidOperationException($"Malformed JSON response for {method}");

        if (!resp.Ok)
            throw new InvalidOperationException(resp.Error ?? $"Engine error on {method}");

        return resp.Result ?? default;
    }

    public Task<EngineStatusDto> GetStatusAsync(CancellationToken ct = default) =>
        CallAsync<EngineStatusDto>("GetStatus", null, 3000, ct);

    public Task<RecorderConfigDto> GetConfigAsync(CancellationToken ct = default) =>
        CallAsync<RecorderConfigDto>("GetConfig", null, 5000, ct);

    public Task<RecorderConfigDto> UpdateConfigAsync(RecorderConfigDto cfg, CancellationToken ct = default) =>
        CallAsync<RecorderConfigDto>("UpdateConfig", cfg, 8000, ct);

    public Task<HardwareProbeDto> ProbeHardwareAsync(bool refresh = false, CancellationToken ct = default) =>
        CallAsync<HardwareProbeDto>("ProbeHardware", new { refresh }, 15000, ct);

    public Task<AudioDevicesResponseDto> ListAudioDevicesAsync(CancellationToken ct = default) =>
        CallAsync<AudioDevicesResponseDto>("ListAudioDevices", null, 5000, ct);

    public Task<List<WindowEntryDto>> ListWindowsAsync(CancellationToken ct = default) =>
        CallAsync<List<WindowEntryDto>>("ListWindows", null, 5000, ct);

    public Task<List<RecordingEntryDto>> ListRecordingsAsync(string? kind = null, bool scanDisk = true, CancellationToken ct = default) =>
        CallAsync<List<RecordingEntryDto>>("ListRecordings", new { kind, scan_disk = scanDisk }, 10000, ct);

    public Task<MediaFileInfoDto> ProbeMediaAsync(string filePath, CancellationToken ct = default) =>
        CallAsync<MediaFileInfoDto>("ProbeMedia", new { file_path = filePath }, 8000, ct);

    public Task<JsonElement> DeleteRecordingAsync(long id, bool deleteFile = true, CancellationToken ct = default) =>
        CallRawAsync("DeleteRecording", new { id, delete_file = deleteFile }, 5000, ct);

    public Task<JsonElement> TogglePinRecordingAsync(long id, bool pinned, CancellationToken ct = default) =>
        CallRawAsync("TogglePinRecording", new { id, pinned }, 5000, ct);

    public Task<PlaytimeStatsResponseDto> GetPlaytimeStatsAsync(CancellationToken ct = default) =>
        CallAsync<PlaytimeStatsResponseDto>("GetPlaytimeStats", null, 5000, ct);

    public Task<JsonElement> StartDesktopRecordingAsync(CancellationToken ct = default) =>
        CallRawAsync("StartDesktopRecording", null, 5000, ct);

    public Task<JsonElement> StopRecordingAsync(CancellationToken ct = default) =>
        CallRawAsync("StopRecording", null, 5000, ct);

    public Task<JsonElement> SaveClipAsync(uint durationSecs, CancellationToken ct = default) =>
        CallRawAsync("SaveClip", new { duration_secs = durationSecs }, 8000, ct);

    public Task<JsonElement> ToggleDesktopModeAsync(CancellationToken ct = default) =>
        CallRawAsync("ToggleDesktopMode", null, 5000, ct);

    public Task<JsonElement> ToggleOverlaysAsync(CancellationToken ct = default) =>
        CallRawAsync("ToggleOverlays", null, 5000, ct);

    public Task<JsonElement> ToggleKeyboardOnScreenAsync(CancellationToken ct = default) =>
        CallRawAsync("ToggleKeyboardOnScreen", null, 5000, ct);

    public Task<JsonElement> ToggleKeyboardBurnInAsync(CancellationToken ct = default) =>
        CallRawAsync("ToggleKeyboardBurnIn", null, 5000, ct);

    public Task<JsonElement> SetKeyboardStyleAsync(string style, CancellationToken ct = default) =>
        CallRawAsync("SetKeyboardStyle", new { style }, 5000, ct);

    public Task<JsonElement> TriggerCleanupAsync(CancellationToken ct = default) =>
        CallRawAsync("TriggerCleanup", null, 10000, ct);

    public Task<JsonElement> ExportTrimmedClipAsync(
        string sourcePath,
        string gameName,
        double startSecs,
        double endSecs,
        float[] audioTrackGains,
        string? outputPath = null,
        CancellationToken ct = default) =>
        CallRawAsync(
            "ExportTrimmedClip",
            new
            {
                source_path = sourcePath,
                game_name = gameName,
                start_secs = startSecs,
                end_secs = endSecs,
                audio_track_gains = audioTrackGains,
                output_path = outputPath,
            },
            10000,
            ct);

    public Task<ExportJobStatusDto> GetExportStatusAsync(CancellationToken ct = default) =>
        CallAsync<ExportJobStatusDto>("GetExportStatus", null, 3000, ct);
}
