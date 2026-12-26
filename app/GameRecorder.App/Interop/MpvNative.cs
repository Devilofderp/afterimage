using System.IO;
using System.Runtime.InteropServices;
using System.Text;

namespace GameRecorder.App.Interop;

/// <summary>
/// Portable native P/Invoke binding for libmpv-2.dll.
/// Resolves libmpv-2.dll from: (1) app directory (portable release dist\), (2) LIBMPV_DIR env var,
/// (3) untracked libmpv.local.path at repo root (dev runs), (4) system PATH.
/// </summary>
public static unsafe class MpvNative
{
    public const int MpvFormatString = 1;
    public const int MpvFormatFlag = 3;
    public const int MpvFormatInt64 = 4;
    public const int MpvFormatDouble = 5;

    private static IntPtr _libHandle;
    private static readonly object _loadLock = new();

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate IntPtr MpvCreateFn();

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate int MpvInitializeFn(IntPtr ctx);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate void MpvTerminateDestroyFn(IntPtr ctx);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate int MpvSetOptionStringFn(IntPtr ctx, byte* name, byte* value);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate int MpvSetPropertyStringFn(IntPtr ctx, byte* name, byte* value);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate int MpvSetPropertyFn(IntPtr ctx, byte* name, int format, void* data);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate int MpvGetPropertyFn(IntPtr ctx, byte* name, int format, void* data);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate int MpvCommandFn(IntPtr ctx, byte** args);

    private static MpvCreateFn? _create;
    private static MpvInitializeFn? _initialize;
    private static MpvTerminateDestroyFn? _terminateDestroy;
    private static MpvSetOptionStringFn? _setOptionString;
    private static MpvSetPropertyStringFn? _setPropertyString;
    private static MpvSetPropertyFn? _setProperty;
    private static MpvGetPropertyFn? _getProperty;
    private static MpvCommandFn? _command;

    public static string? ResolvedDllPath { get; private set; }

    public static bool EnsureLoaded(out string? error)
    {
        lock (_loadLock)
        {
            if (_libHandle != IntPtr.Zero)
            {
                error = null;
                return true;
            }

            foreach (var candidate in CandidateDllPaths())
            {
                if (File.Exists(candidate) && NativeLibrary.TryLoad(candidate, out var h))
                {
                    _libHandle = h;
                    ResolvedDllPath = candidate;
                    break;
                }
            }

            if (_libHandle == IntPtr.Zero && NativeLibrary.TryLoad("libmpv-2.dll", out var fallback))
            {
                _libHandle = fallback;
                ResolvedDllPath = "libmpv-2.dll";
            }

            if (_libHandle == IntPtr.Zero)
            {
                error = "libmpv-2.dll not found. Place libmpv-2.dll next to GameRecorder.exe or set LIBMPV_DIR.";
                return false;
            }

            try
            {
                _create = GetFn<MpvCreateFn>("mpv_create");
                _initialize = GetFn<MpvInitializeFn>("mpv_initialize");
                _terminateDestroy = GetFn<MpvTerminateDestroyFn>("mpv_terminate_destroy");
                _setOptionString = GetFn<MpvSetOptionStringFn>("mpv_set_option_string");
                _setPropertyString = GetFn<MpvSetPropertyStringFn>("mpv_set_property_string");
                _setProperty = GetFn<MpvSetPropertyFn>("mpv_set_property");
                _getProperty = GetFn<MpvGetPropertyFn>("mpv_get_property");
                _command = GetFn<MpvCommandFn>("mpv_command");
                error = null;
                return true;
            }
            catch (Exception ex)
            {
                error = $"Failed to bind libmpv symbols: {ex.Message}";
                return false;
            }
        }
    }

    private static T GetFn<T>(string symbol) where T : Delegate
    {
        var ptr = NativeLibrary.GetExport(_libHandle, symbol);
        return Marshal.GetDelegateForFunctionPointer<T>(ptr);
    }

    private static IEnumerable<string> CandidateDllPaths()
    {
        yield return Path.Combine(AppContext.BaseDirectory, "libmpv-2.dll");

        var envDir = Environment.GetEnvironmentVariable("LIBMPV_DIR");
        if (!string.IsNullOrWhiteSpace(envDir))
            yield return Path.Combine(envDir.Trim(), "libmpv-2.dll");

        // Walk up from executable directory to locate dev-only untracked libmpv.local.path
        var dir = new DirectoryInfo(AppContext.BaseDirectory);
        for (int i = 0; i < 8 && dir != null; i++)
        {
            var localFile = Path.Combine(dir.FullName, "libmpv.local.path");
            if (File.Exists(localFile))
            {
                var p = File.ReadAllText(localFile).Trim();
                if (!string.IsNullOrEmpty(p))
                    yield return Path.Combine(p, "libmpv-2.dll");
            }
            dir = dir.Parent;
        }
    }

    private static byte[] ToUtf8Null(string s)
    {
        var bytes = Encoding.UTF8.GetBytes(s);
        var buf = new byte[bytes.Length + 1];
        Array.Copy(bytes, buf, bytes.Length);
        return buf;
    }

    public static IntPtr Create() => _create?.Invoke() ?? IntPtr.Zero;
    public static int Initialize(IntPtr ctx) => _initialize?.Invoke(ctx) ?? -1;
    public static void TerminateDestroy(IntPtr ctx) => _terminateDestroy?.Invoke(ctx);

    public static int SetOptionString(IntPtr ctx, string name, string value)
    {
        if (_setOptionString == null || ctx == IntPtr.Zero) return -1;
        var n = ToUtf8Null(name);
        var v = ToUtf8Null(value);
        fixed (byte* pn = n)
        fixed (byte* pv = v)
            return _setOptionString(ctx, pn, pv);
    }

    public static int SetPropertyString(IntPtr ctx, string name, string value)
    {
        if (_setPropertyString == null || ctx == IntPtr.Zero) return -1;
        var n = ToUtf8Null(name);
        var v = ToUtf8Null(value);
        fixed (byte* pn = n)
        fixed (byte* pv = v)
            return _setPropertyString(ctx, pn, pv);
    }

    public static int SetPropertyInt64(IntPtr ctx, string name, long value)
    {
        if (_setProperty == null || ctx == IntPtr.Zero) return -1;
        var n = ToUtf8Null(name);
        fixed (byte* pn = n)
            return _setProperty(ctx, pn, MpvFormatInt64, &value);
    }

    public static int SetPropertyFlag(IntPtr ctx, string name, bool value)
    {
        if (_setProperty == null || ctx == IntPtr.Zero) return -1;
        int flag = value ? 1 : 0;
        var n = ToUtf8Null(name);
        fixed (byte* pn = n)
            return _setProperty(ctx, pn, MpvFormatFlag, &flag);
    }

    public static int SetPropertyDouble(IntPtr ctx, string name, double value)
    {
        if (_setProperty == null || ctx == IntPtr.Zero) return -1;
        var n = ToUtf8Null(name);
        fixed (byte* pn = n)
            return _setProperty(ctx, pn, MpvFormatDouble, &value);
    }

    public static bool TryGetDouble(IntPtr ctx, string name, out double value)
    {
        value = 0;
        if (_getProperty == null || ctx == IntPtr.Zero) return false;
        var n = ToUtf8Null(name);
        double tmp = 0;
        fixed (byte* pn = n)
        {
            if (_getProperty(ctx, pn, MpvFormatDouble, &tmp) == 0)
            {
                value = tmp;
                return true;
            }
        }
        return false;
    }

    public static bool TryGetFlag(IntPtr ctx, string name, out bool value)
    {
        value = false;
        if (_getProperty == null || ctx == IntPtr.Zero) return false;
        var n = ToUtf8Null(name);
        int tmp = 0;
        fixed (byte* pn = n)
        {
            if (_getProperty(ctx, pn, MpvFormatFlag, &tmp) == 0)
            {
                value = tmp != 0;
                return true;
            }
        }
        return false;
    }

    public static int Command(IntPtr ctx, params string[] args)
    {
        if (_command == null || ctx == IntPtr.Zero) return -1;
        var utf8Bufs = new byte[args.Length][];
        var handles = new GCHandle[args.Length];
        var ptrs = new byte*[args.Length + 1];
        try
        {
            for (int i = 0; i < args.Length; i++)
            {
                utf8Bufs[i] = ToUtf8Null(args[i]);
                handles[i] = GCHandle.Alloc(utf8Bufs[i], GCHandleType.Pinned);
                ptrs[i] = (byte*)handles[i].AddrOfPinnedObject();
            }
            ptrs[args.Length] = null;
            fixed (byte** pArgs = ptrs)
            {
                return _command(ctx, pArgs);
            }
        }
        finally
        {
            for (int i = 0; i < handles.Length; i++)
            {
                if (handles[i].IsAllocated) handles[i].Free();
            }
        }
    }
}
