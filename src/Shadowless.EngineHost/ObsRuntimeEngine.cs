using System.Collections.Concurrent;
using System.ComponentModel;
using System.Runtime.InteropServices;

namespace Shadowless.EngineHost;

internal sealed class ObsRuntimeEngine : IEngine
{
    private const uint ObsLoadFlags = 0x00001100; // LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS
    private const string ExpectedVersion = "32.2.2";
    private readonly Version _os;
    private readonly string _runtimeDirectory;
    private readonly object _gate = new object();
    private readonly BlockingCollection<Action> _work = new BlockingCollection<Action>();
    private readonly Thread _owner;
    private IntPtr _module;
    private ShutdownObs? _shutdown;
    private string? _version;
    private bool _started;
    private bool _searchDirectorySet;
    private bool _disposed;

    public ObsRuntimeEngine(Version os, string runtimeDirectory)
    {
        _os = os;
        _runtimeDirectory = runtimeDirectory;
        // libobs initializes and uninitializes COM. Keep both calls on the same thread.
        _owner = new Thread(Work) { IsBackground = true, Name = "libobs owner" };
        _owner.Start();
    }

    public string Name => "obs";

    public object Capabilities()
    {
        lock (_gate)
        {
            return OsCapabilities.For(_os, processAudioSourcePresent: false,
                obs: new { loaded = _module != IntPtr.Zero, version = _version, started = _started });
        }
    }

    // The gate serializes protocol calls and process-exit cleanup. Native calls run only on the owner.
    public string? SetRunning(bool running)
    {
        lock (_gate)
        {
            if (_disposed || (running && !_started && _module != IntPtr.Zero)) return "bad-state";

            try
            {
                if (running) Invoke(StartCore);
                else Invoke(StopCore);
                return null;
            }
            catch (Exception ex) when (ex is Win32Exception or EntryPointNotFoundException or InvalidOperationException or ArgumentException)
            {
                Console.Error.WriteLine($"engine host: {ex.Message}");
                return running ? "obs-startup-failed" : "obs-stop-failed";
            }
        }
    }

    public void Dispose()
    {
        lock (_gate)
        {
            if (_disposed) return;
            try { Invoke(StopCore); }
            finally
            {
                _disposed = true;
                _work.CompleteAdding();
                _owner.Join();
                _work.Dispose();
            }
        }
    }

    private void Work()
    {
        foreach (Action action in _work.GetConsumingEnumerable()) action();
    }

    private void Invoke(Action action)
    {
        TaskCompletionSource<bool> done = new TaskCompletionSource<bool>();
        _work.Add(() =>
        {
            try
            {
                action();
                done.SetResult(true);
            }
            catch (Exception ex) { done.SetException(ex); }
        });
        done.Task.GetAwaiter().GetResult();
    }

    private void StartCore()
    {
        if (_started) return;
        _version = null;
        try
        {
            string directory = Path.GetFullPath(_runtimeDirectory);
            if (!SetDllDirectoryW(directory)) throw LastWin32Error("SetDllDirectoryW failed");
            _searchDirectorySet = true;
            string libraryPath = Path.Combine(directory, "obs.dll");
            _module = LoadLibraryExW(libraryPath, IntPtr.Zero, ObsLoadFlags);
            if (_module == IntPtr.Zero) throw LastWin32Error($"LoadLibraryExW failed for '{libraryPath}'");

            // Resolve against this handle so each stop can fully release the host's reference.
            GetObsVersion getVersion = GetExport<GetObsVersion>("obs_get_version_string");
            _version = Marshal.PtrToStringUTF8(getVersion());
            if (_version is null || !_version.StartsWith(ExpectedVersion, StringComparison.Ordinal))
                throw new InvalidOperationException($"libobs reports '{_version}', expected {ExpectedVersion}");

            StartupObs startup = GetExport<StartupObs>("obs_startup");
            _shutdown = GetExport<ShutdownObs>("obs_shutdown");
            _started = startup("en-US", IntPtr.Zero, IntPtr.Zero);
            if (!_started) throw new InvalidOperationException("obs_startup returned false");
        }
        catch
        {
            StopCore();
            throw;
        }
    }

    private void StopCore()
    {
        if (_started)
        {
            _shutdown!();
            _started = false;
        }
        _shutdown = null;
        if (_module != IntPtr.Zero)
        {
            if (!FreeLibrary(_module)) throw LastWin32Error("FreeLibrary failed for obs.dll");
            _module = IntPtr.Zero;
        }
        if (_searchDirectorySet)
        {
            if (!SetDllDirectoryW(null)) throw LastWin32Error("resetting the DLL search directory failed");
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
