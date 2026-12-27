using System.Diagnostics;
using System.IO;
using Microsoft.Win32;

namespace GameRecorder.App.Services;

/// <summary>
/// Opens folders and reveals files using Windows' registered default file manager
/// (e.g., RustyFiles when registered under HKCU\Software\Classes\Folder\shell\open\command),
/// falling back cleanly to Windows Explorer on standard setups.
/// </summary>
public static class FileManagerHelper
{
    private const string FolderCommandSubKey = @"Software\Classes\Folder\shell\open\command";

    public readonly record struct LaunchPlan(
        string FileName,
        IReadOnlyList<string> Arguments,
        string? ShellArguments,
        bool UseShellExecute);

    /// <summary>
    /// Opens a directory in the user's registered default file manager (or Explorer fallback).
    /// </summary>
    public static bool OpenFolder(string folderPath)
    {
        if (string.IsNullOrWhiteSpace(folderPath) || !Directory.Exists(folderPath))
            return false;

        var plan = BuildOpenFolderPlan(folderPath, ResolveRegisteredCustomFileManagerExe());
        return ExecutePlan(plan);
    }

    /// <summary>
    /// Reveals/selects a file in the user's registered default file manager.
    /// Uses `--select` directly for RustyFiles (zero Explorer flash), opens the parent directory
    /// for other custom file managers, or falls back to `explorer.exe /select,"<filePath>"`.
    /// </summary>
    public static bool RevealFile(string filePath)
    {
        if (string.IsNullOrWhiteSpace(filePath) || !File.Exists(filePath))
            return false;

        var plan = BuildRevealFilePlan(filePath, ResolveRegisteredCustomFileManagerExe());
        return ExecutePlan(plan);
    }

    /// <summary>
    /// Reads HKCU\Software\Classes\Folder\shell\open\command (default value) and returns the
    /// resolved executable path if a custom (non-Explorer) file manager is registered and exists.
    /// </summary>
    public static string? ResolveRegisteredCustomFileManagerExe()
    {
        try
        {
            using var key = Registry.CurrentUser.OpenSubKey(FolderCommandSubKey);
            var command = key?.GetValue(null) as string;
            return ResolveCustomFileManagerExeFromCommand(command, File.Exists);
        }
        catch
        {
            return null;
        }
    }

    /// <summary>
    /// Parses a shell open command template and returns the custom file manager executable path
    /// when it exists and is not standard Windows Explorer.
    /// </summary>
    internal static string? ResolveCustomFileManagerExeFromCommand(
        string? commandTemplate,
        Func<string, bool> fileExists)
    {
        var parsed = ParseExecutablePath(commandTemplate);
        if (string.IsNullOrWhiteSpace(parsed))
            return null;

        var expanded = Environment.ExpandEnvironmentVariables(parsed).Trim();
        if (string.IsNullOrWhiteSpace(expanded))
            return null;

        var fileName = Path.GetFileName(expanded);
        if (string.Equals(fileName, "explorer.exe", StringComparison.OrdinalIgnoreCase))
            return null;

        return fileExists(expanded) ? expanded : null;
    }

    internal static string? ParseExecutablePath(string? commandTemplate)
    {
        if (string.IsNullOrWhiteSpace(commandTemplate))
            return null;

        var trimmed = commandTemplate.Trim();
        if (trimmed.StartsWith('"'))
        {
            int closing = trimmed.IndexOf('"', 1);
            if (closing > 1)
                return trimmed.Substring(1, closing - 1);
            return null;
        }

        // Unquoted path: handle paths containing spaces that end with ".exe" followed by args or EOL.
        int exeIdx = trimmed.IndexOf(".exe", StringComparison.OrdinalIgnoreCase);
        if (exeIdx > 0)
        {
            int afterExe = exeIdx + 4;
            if (afterExe == trimmed.Length || char.IsWhiteSpace(trimmed[afterExe]))
                return trimmed.Substring(0, afterExe);
        }

        int firstSpace = trimmed.IndexOfAny(new[] { ' ', '\t' });
        return firstSpace > 0 ? trimmed.Substring(0, firstSpace) : trimmed;
    }

    internal static LaunchPlan BuildOpenFolderPlan(string folderPath, string? customFileManagerExe)
    {
        if (!string.IsNullOrWhiteSpace(customFileManagerExe))
        {
            return new LaunchPlan(
                customFileManagerExe,
                new[] { folderPath },
                null,
                UseShellExecute: false);
        }

        return new LaunchPlan(
            folderPath,
            Array.Empty<string>(),
            null,
            UseShellExecute: true);
    }

    internal static LaunchPlan BuildRevealFilePlan(string filePath, string? customFileManagerExe)
    {
        if (!string.IsNullOrWhiteSpace(customFileManagerExe))
        {
            var exeName = Path.GetFileName(customFileManagerExe);
            if (string.Equals(exeName, "rustyfiles.exe", StringComparison.OrdinalIgnoreCase))
            {
                return new LaunchPlan(
                    customFileManagerExe,
                    new[] { "--select", filePath },
                    null,
                    UseShellExecute: false);
            }

            var parentDir = Path.GetDirectoryName(filePath);
            if (!string.IsNullOrWhiteSpace(parentDir))
            {
                return new LaunchPlan(
                    customFileManagerExe,
                    new[] { parentDir },
                    null,
                    UseShellExecute: false);
            }
        }

        return new LaunchPlan(
            "explorer.exe",
            Array.Empty<string>(),
            $"/select,\"{filePath}\"",
            UseShellExecute: true);
    }

    private static bool ExecutePlan(LaunchPlan plan)
    {
        try
        {
            var psi = new ProcessStartInfo
            {
                FileName = plan.FileName,
                UseShellExecute = plan.UseShellExecute,
            };

            if (plan.UseShellExecute)
            {
                if (!string.IsNullOrEmpty(plan.ShellArguments))
                    psi.Arguments = plan.ShellArguments;
            }
            else
            {
                foreach (var arg in plan.Arguments)
                    psi.ArgumentList.Add(arg);
            }

            Process.Start(psi);
            return true;
        }
        catch
        {
            return false;
        }
    }
}
