using System.Runtime.InteropServices;
using System.Threading;
using System.Windows;
using System.Windows.Interop;
using System.Windows.Threading;

namespace GameRecorder.App;

public partial class App : Application
{
    private const string SingleInstanceMutexName = @"Local\Afterimage_DesktopApp_SingleInstance_v1";
    private const string ActivateEventName = @"Local\Afterimage_DesktopApp_ActivateEvent_v1";
    private const string ShutdownEventName = @"Local\Afterimage_DesktopApp_ShutdownEvent_v1";

    private const uint ASFW_ANY = 0xFFFFFFFF;
    private const int SW_SHOW = 5;
    private const int SW_RESTORE = 9;

    private Mutex? _instanceMutex;
    private bool _ownsMutex;
    private EventWaitHandle? _activateEvent;
    private EventWaitHandle? _shutdownEvent;
    private ManualResetEvent? _exitEvent;
    private Thread? _activationThread;

    [DllImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool AllowSetForegroundWindow(uint dwProcessId);

    [DllImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool SetForegroundWindow(IntPtr hWnd);

    [DllImport("user32.dll")]
    private static extern IntPtr GetForegroundWindow();

    [DllImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool ShowWindow(IntPtr hWnd, int nCmdShow);

    [DllImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool IsIconic(IntPtr hWnd);

    [DllImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool BringWindowToTop(IntPtr hWnd);

    [DllImport("user32.dll")]
    private static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint lpdwProcessId);

    [DllImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool AttachThreadInput(uint idAttach, uint idAttachTo, [MarshalAs(UnmanagedType.Bool)] bool fAttach);

    [DllImport("kernel32.dll")]
    private static extern uint GetCurrentThreadId();

    protected override void OnStartup(StartupEventArgs e)
    {
        _instanceMutex = new Mutex(initiallyOwned: true, name: SingleInstanceMutexName, out bool createdNew);
        if (!createdNew)
        {
            SignalExistingInstance();
            _instanceMutex.Dispose();
            _instanceMutex = null;
            Shutdown(0);
            return;
        }

        _ownsMutex = true;
        _activateEvent = new EventWaitHandle(initialState: false, EventResetMode.AutoReset, ActivateEventName);
        _shutdownEvent = new EventWaitHandle(initialState: false, EventResetMode.AutoReset, ShutdownEventName);
        _exitEvent = new ManualResetEvent(initialState: false);

        _activationThread = new Thread(ActivationListenerLoop)
        {
            IsBackground = true,
            Name = "SingleInstanceActivationListener"
        };
        _activationThread.Start();

        base.OnStartup(e);

        var mainWindow = new MainWindow();
        MainWindow = mainWindow;
        mainWindow.Show();
    }

    protected override void OnExit(ExitEventArgs e)
    {
        try
        {
            _exitEvent?.Set();
            _activationThread?.Join(500);
        }
        catch
        {
            // Ignore shutdown synchronization errors on exit.
        }
        finally
        {
            _activateEvent?.Dispose();
            _activateEvent = null;

            _shutdownEvent?.Dispose();
            _shutdownEvent = null;

            _exitEvent?.Dispose();
            _exitEvent = null;

            if (_ownsMutex && _instanceMutex is not null)
            {
                try
                {
                    _instanceMutex.ReleaseMutex();
                }
                catch (ApplicationException)
                {
                }
                _ownsMutex = false;
            }

            _instanceMutex?.Dispose();
            _instanceMutex = null;
        }

        base.OnExit(e);
    }

    private static void SignalExistingInstance()
    {
        _ = AllowSetForegroundWindow(ASFW_ANY);

        for (int attempt = 0; attempt < 10; attempt++)
        {
            if (EventWaitHandle.TryOpenExisting(ActivateEventName, out var activateEvent))
            {
                using (activateEvent)
                {
                    activateEvent.Set();
                }
                return;
            }
            Thread.Sleep(25);
        }
    }

    private void ActivationListenerLoop()
    {
        var activateEvent = _activateEvent;
        var exitEvent = _exitEvent;
        var shutdownEvent = _shutdownEvent;
        if (activateEvent is null || exitEvent is null || shutdownEvent is null)
        {
            return;
        }

        var handles = new WaitHandle[] { activateEvent, exitEvent, shutdownEvent };
        while (true)
        {
            int signaled;
            try
            {
                signaled = WaitHandle.WaitAny(handles);
            }
            catch (ObjectDisposedException)
            {
                break;
            }

            if (signaled == 1)
            {
                break;
            }

            if (signaled == 0)
            {
                Dispatcher.BeginInvoke(DispatcherPriority.Normal, RestoreAndFocusMainWindow);
            }
            else if (signaled == 2)
            {
                Dispatcher.BeginInvoke(DispatcherPriority.Normal, ShutdownFromTraySignal);
                break;
            }
        }
    }

    private void ShutdownFromTraySignal()
    {
        try
        {
            if (MainWindow is MainWindow mw)
            {
                mw.PrepareForAppExit();
                mw.Close();
            }
            else
            {
                MainWindow?.Close();
            }
        }
        catch
        {
            // Best-effort clean window close before process shutdown.
        }
        Shutdown(0);
    }

    private void RestoreAndFocusMainWindow()
    {
        if (MainWindow is not { } window)
        {
            return;
        }

        if (!window.IsVisible)
        {
            window.Show();
        }

        var hwnd = new WindowInteropHelper(window).Handle;
        if (hwnd != IntPtr.Zero)
        {
            if (IsIconic(hwnd) || window.WindowState == WindowState.Minimized)
            {
                ShowWindow(hwnd, SW_RESTORE);
            }
        }

        if (window.WindowState == WindowState.Minimized)
        {
            window.WindowState = WindowState.Normal;
        }

        if (hwnd != IntPtr.Zero)
        {
            _ = SetForegroundWindow(hwnd);
            window.Activate();

            if (GetForegroundWindow() != hwnd)
            {
                IntPtr fgHwnd = GetForegroundWindow();
                uint curThread = GetCurrentThreadId();
                uint fgThread = fgHwnd != IntPtr.Zero ? GetWindowThreadProcessId(fgHwnd, out _) : 0;
                bool attached = fgThread != 0 && fgThread != curThread && AttachThreadInput(curThread, fgThread, true);
                try
                {
                    _ = BringWindowToTop(hwnd);
                    _ = ShowWindow(hwnd, SW_SHOW);
                    _ = SetForegroundWindow(hwnd);
                }
                finally
                {
                    if (attached)
                    {
                        _ = AttachThreadInput(curThread, fgThread, false);
                    }
                }
            }

            if (GetForegroundWindow() != hwnd)
            {
                bool wasTopmost = window.Topmost;
                window.Topmost = true;
                window.Topmost = wasTopmost;
                window.Activate();
                _ = SetForegroundWindow(hwnd);
            }
        }
        else
        {
            window.Activate();
        }

        window.Focus();
    }
}
