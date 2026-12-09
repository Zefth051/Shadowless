using System.Collections.Concurrent;
using System.ComponentModel;
using System.Runtime.InteropServices;

namespace Shadowless.EngineHost;

internal sealed partial class ObsRuntimeEngine : IEngine
{
    private const uint ObsLoadFlags = 0x00001100; // LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS
    private const string ExpectedVersion = "32.2.2";
    private static readonly TimeSpan StopDeadline = TimeSpan.FromSeconds(10);
    private static readonly TimeSpan StartDeadline = TimeSpan.FromSeconds(30);
    private readonly Version _os;
    private readonly string _runtimeDirectory;
    private readonly BlockingCollection<Action> _work = new(boundedCapacity: 1);
    private readonly Thread _owner;
    private IntPtr _module;
    private ShutdownObs? _shutdown;
    private string? _version;
    private bool _probeStarted;
    private bool _searchDirectorySet;
    private bool _disposed;
    private bool _ownerFailed;

    public ObsRuntimeEngine(Version os, string runtimeDirectory)
    {
        _os = os;
        _runtimeDirectory = Path.GetFullPath(runtimeDirectory);
        // libobs initializes and uninitializes COM. Keep both calls on the same thread.
        _owner = new Thread(Work) { IsBackground = true, Name = "libobs owner" };
        _owner.SetApartmentState(ApartmentState.MTA);
        _owner.Start();
    }

    public string Name => "obs";

    public object Capabilities() => Invoke(ReadCapabilities, StopDeadline);

    private object ReadCapabilities()
    {
        EngineAppContext.BaseDirectory = _runtimeDirectory;
        ObsReplayEngine? engine = _session?.Engine;
        var caps = OsCapabilities.For(_os,
            processAudioSourcePresent: engine?.ProcessAudioAvailability == AdvancedProcessAudioAvailability.Available,
            obs: new { loaded = _module != IntPtr.Zero, version = _version, started = _probeStarted || engine is not null });
        IReadOnlyList<CaptureAdapter> adapters = GpuPreference.Enumerate();
        var identities = adapters.ToLookup(adapter => adapter.Identity);
        caps["gpus"] = adapters.Select(adapter => new
        {
            id = adapter.Identity,
            identity = adapter.Identity,
            name = adapter.Name,
            vendorId = adapter.VendorId,
            deviceId = adapter.DeviceId,
            subsystemId = adapter.SubsystemId,
            luid = adapter.Luid.ToString("x16"),
            kind = adapter.Kind,
            ownsDisplays = adapter.Displays.Select(display => display.Name).ToArray(),
            selectable = identities[adapter.Identity].Count() == 1,
        }).ToArray();
        caps["captureMethods"] = engine?.AvailableMonitorMethods ?? PackagedMonitorMethods();
        caps["captureMethodsVerified"] = engine is not null;
        caps["restartRequired"] = new { gpu = true, captureMethod = true };
        caps["renderAdapter"] = engine?.RenderAdapter is { } render
            ? new { id = render.Identity, luid = render.Luid.ToString("x16") } : null;
        caps["activeCaptureMethod"] = engine?.ActiveMonitorMethod;
        caps["encoderDevice"] = "obs-managed";
        caps["activeEncoder"] = engine?.ActiveEncoder;
        caps["encoders"] = engine?.Capabilities.Encoders.Select(encoder => new
        {
            id = encoder.EncoderId,
            codec = encoder.Codec,
            family = encoder.Family,
        }).ToArray();
        return caps;
    }

    private IReadOnlyList<string> PackagedMonitorMethods()
    {
        // This runtime is pinned to OBS 32.2.2. The loaded source's method
        // list, WinRT imports and display compatibility are checked at start.
        if (!File.Exists(Path.Combine(_runtimeDirectory, "obs-plugins", "64bit", "win-capture.dll")))
            return [];
        bool wgc = _os.Build >= OsCapabilities.WindowsGraphicsCaptureMinimumBuild &&
            File.Exists(Path.Combine(_runtimeDirectory, "libobs-winrt.dll"));
        return wgc ? ["auto", "dxgi", "wgc"] : ["auto", "dxgi"];
    }

    // Preserve the standalone load/startup smoke commands. A replay session
    // exclusively owns libobs until replay-stop or host shutdown.
    public string? SetRunning(bool running) => Invoke<string?>(() =>
    {
        if (_session is not null) return "bad-state";
        try
        {
            if (running) StartCore();
            else StopProbeAndUnload();
            return null;
        }
        catch (Exception ex) when (ex is Win32Exception or EntryPointNotFoundException or InvalidOperationException or ArgumentException)
        {
            Log.Write(ex.Message);
            return running ? "obs-startup-failed" : "obs-stop-failed";
        }
    }, running ? StartDeadline : StopDeadline);

    public void ClientDisconnected()
    {
        // The legacy smoke fixture stops on disconnect. Replay belongs to the
        // host session and continues while the next client reconnects.
        Invoke(() =>
        {
            if (_probeStarted) StopProbeAndUnload();
            return true;
        }, StopDeadline);
    }

    public void Dispose()
    {
        if (_disposed) return;
        try
        {
            if (!_ownerFailed)
            {
                EngineError? error = Invoke(() =>
                {
                    EngineError? stopped = ReplayStopCore();
                    StopProbeAndUnload();
                    return stopped;
                }, StopDeadline);
                if (error is not null)
                    throw new HostTerminationException(error.Detail ?? error.Code);
            }
        }
        finally
        {
            _disposed = true;
            _work.CompleteAdding();
            if (!_ownerFailed)
            {
                if (!_owner.Join(TimeSpan.FromSeconds(1)))
                    throw new HostTerminationException("The OBS owner did not exit.");
                _work.Dispose();
            }
        }
    }

    private void Work()
    {
        while (!_work.IsCompleted)
        {
            int interval = _session?.Pending is { TimedOut: false } ? 20 : 500;
            if (_work.TryTake(out Action? action, interval)) action();
            if (!_work.IsCompleted) MaintainReplay();
        }
    }

    private T Invoke<T>(Func<T> action, TimeSpan deadline)
    {
        ObjectDisposedException.ThrowIf(_disposed, this);
        var done = new TaskCompletionSource<T>(TaskCreationOptions.RunContinuationsAsynchronously);
        _work.Add(() =>
        {
            try { done.SetResult(action()); }
            catch (Exception ex) { done.SetException(ex); }
        });
        try { return done.Task.WaitAsync(deadline).GetAwaiter().GetResult(); }
        catch (TimeoutException)
        {
            _ownerFailed = true;
            throw new HostTerminationException("The OBS owner exceeded its deadline. The operation result is unknown.");
        }
        catch (HostTerminationException)
        {
            _ownerFailed = true;
            throw;
        }
    }

    private void StartCore()
    {
        if (_probeStarted) return;
        try
        {
            LoadRuntime();
            StartupObs startup = GetExport<StartupObs>("obs_startup");
            _shutdown = GetExport<ShutdownObs>("obs_shutdown");
            _probeStarted = startup("en-US", IntPtr.Zero, IntPtr.Zero);
            if (!_probeStarted) throw new InvalidOperationException("obs_startup returned false");
        }
        catch
        {
            StopProbeAndUnload();
            throw;
        }
    }

    private void LoadRuntime()
    {
        _version = null;
        if (!SetDllDirectoryW(_runtimeDirectory)) throw LastWin32Error("SetDllDirectoryW failed");
        _searchDirectorySet = true;
        string libraryPath = Path.Combine(_runtimeDirectory, "obs.dll");
        _module = LoadLibraryExW(libraryPath, IntPtr.Zero, ObsLoadFlags);
        if (_module == IntPtr.Zero) throw LastWin32Error($"LoadLibraryExW failed for '{libraryPath}'");

        GetObsVersion getVersion = GetExport<GetObsVersion>("obs_get_version_string");
        _version = Marshal.PtrToStringUTF8(getVersion());
        if (_version is null || !_version.StartsWith(ExpectedVersion, StringComparison.Ordinal))
            throw new InvalidOperationException($"libobs reports '{_version}', expected {ExpectedVersion}");
    }

    private void StopProbeAndUnload()
    {
        if (_probeStarted)
        {
            _shutdown!();
            _probeStarted = false;
        }
        _shutdown = null;
        if (_module != IntPtr.Zero)
        {
            if (!FreeLibrary(_module))
                throw new HostTerminationException("FreeLibrary failed for obs.dll.", LastWin32Error("FreeLibrary"));
            _module = IntPtr.Zero;
        }
        if (_searchDirectorySet)
        {
            if (!SetDllDirectoryW(null))
                throw new HostTerminationException("Resetting the DLL search directory failed.", LastWin32Error("SetDllDirectoryW"));
            _searchDirectorySet = false;
        }
    }

    private T GetExport<T>(string name) where T : Delegate =>
        Marshal.GetDelegateForFunctionPointer<T>(NativeLibrary.GetExport(_module, name));

    private static Win32Exception LastWin32Error(string message)
    {
        int code = Marshal.GetLastWin32Error();
        return new Win32Exception(code, $"{message} (Win32 error {code})");
    }

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate IntPtr GetObsVersion();

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    [return: MarshalAs(UnmanagedType.I1)]
    private delegate bool StartupObs([MarshalAs(UnmanagedType.LPUTF8Str)] string locale, IntPtr configPath, IntPtr store);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate void ShutdownObs();

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool SetDllDirectoryW(string? directory);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
    private static extern IntPtr LoadLibraryExW(string path, IntPtr file, uint flags);

    [DllImport("kernel32.dll", ExactSpelling = true, SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool FreeLibrary(IntPtr module);
}

internal sealed class HostTerminationException(string message, Exception? inner = null) : Exception(message, inner)
{
}
