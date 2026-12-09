using System.IO;
using System.Diagnostics.CodeAnalysis;
using System.Runtime.InteropServices;
using Shadowless.Interop;

namespace Shadowless;

internal enum AdvancedProcessAudioAvailability
{
    Available,
    UnsupportedWindowsVersion,
    SourceUnavailable,
}

internal sealed class AdvancedProcessAudioUnavailableException(
    AdvancedProcessAudioAvailability availability)
    : InvalidOperationException(GetMessage(availability))
{
    internal AdvancedProcessAudioAvailability Availability { get; } = availability;

    private static string GetMessage(AdvancedProcessAudioAvailability availability) =>
        availability switch
        {
            AdvancedProcessAudioAvailability.UnsupportedWindowsVersion =>
                Localization.Text("L.Engine.ProcessAudioUnsupportedWindows"),
            AdvancedProcessAudioAvailability.SourceUnavailable =>
                Localization.Text("L.Engine.ProcessAudioSourceUnavailable"),
            _ => Localization.Text("L.Engine.AudioFailed"),
        };
}

[SuppressMessage(
    "Usage",
    "CA2216:Disposable types should declare finalizer",
    Justification = "libobs is thread-affine; finalizer-thread native shutdown is unsafe.")]
public sealed partial class ObsReplayEngine : IDisposable
{
    private const string RequiredObsVersion = "32.2.2";
    private const float ObsSdrWhiteLevel = 300.0f;
    private const float ObsHdrNominalPeakLevel = 1000.0f;
    private const int AutomaticHookStableChecks = 2;
    private const int AutomaticFallbackStableChecks = 3;
    // Game Capture still needs occasional video ticks to discover a newly launched game.
    // Two ticks per second are the minimum verified rate for a reliable hook handshake.
    private const int GameCaptureIdleFrameRate = 2;
    private const int GameCaptureIdleReleaseSeconds = 10;
    private const int GameCaptureDetectorStartupSeconds = 8;
    private const int ProcessLoopbackMinimumBuild = 20348;
    private const int WindowsGraphicsCaptureMinimumBuild = 18362;
    private const long MonitorCaptureMethodAuto = 0;
    private const long MonitorCaptureMethodDxgi = 1;
    private const long MonitorCaptureMethodWgc = 2;
    private static readonly string[] CapabilityCodecNames = ["h264", "hevc", "av1"];
    private static readonly HashSet<string> AutomaticCaptureRejectedProcesses = new(
        [
            "applicationframehost", "brave", "shadowless", "chrome", "discord",
            "discordcanary", "discordptb", "dwm", "eadesktop", "epicgameslauncher",
            "explorer", "firefox", "galaxyclient", "lockapp", "livelywpf",
            "mediaplayer", "mpv", "ms-teams", "msedge", "nvcontainer", "obs32",
            "obs64", "opera", "opera_gx", "screenclippinghost", "searchapp",
            "searchhost", "shellexperiencehost", "signal", "slack", "snippingtool",
            "spotify", "startmenuexperiencehost",
            "steam", "steamwebhelper", "systemsettings", "telegram", "textinputhost",
            "ubisoftconnect", "vivaldi", "vlc", "wallpaper32", "wallpaper64",
            "wallpaper_engine", "webviewhost", "whatsapp", "wmplayer", "zoom",
        ],
        StringComparer.OrdinalIgnoreCase);
    private static readonly string[] AutomaticGamePathMarkers =
    [
        @"\steamapps\common\",
        @"\xboxgames\",
        @"\epic games\",
        @"\gog galaxy\games\",
        @"\riot games\",
    ];
    private static readonly string[] DiagnosticEffectNames =
    [
        "default.effect", "opaque.effect", "solid.effect",
        "format_conversion.effect", "premultiplied_alpha.effect",
    ];
    private static readonly object ContextGate = new();
    private static nint _obsLibrary;
    private static bool _contextOwned;

    private readonly Config _config;
    private readonly bool _windowsGraphicsCaptureReady;
    private readonly object _saveGate = new();
    private readonly ObsNative.SignalCallback _savedCallback;
    private readonly ObsNative.SignalCallback _stoppedCallback;
    private readonly ObsNative.SignalCallback _recordingStoppedCallback;
    private readonly List<nint> _audioSources = [];
    private nint _systemAudioSource;
    private nint _microphoneSource;
    private string _systemAudioDeviceId = "";
    private string _microphoneDeviceId = "";
    private readonly List<nint> _audioEncoders = [];
    private readonly Dictionary<nint, nint> _processAudioSceneItems = [];
    private ProcessAudioReconciler? _processAudioReconciler;
    private int _processAudioSourceNumber;
    private nint _separateSystemSource;
    private ProcessAudioReconciler? _advancedSystemReconciler;
    private readonly HashSet<nint> _advancedSystemSources = [];
    private bool _advancedSystemReady;
    private ProcessIdentity? _separateSystemIdentity;

    private nint _videoSource;
    private nint _desktopVideoSource;
    private nint _gameVideoSource;
    private nint _gameVideoScene;
    private nint _gameVideoOutputSource;
    private nint _videoEncoder;
    private nint _output;
    private nint _outputSignals;
    private nint _recordingOutput;
    private nint _recordingOutputSignals;
    private DateTime _recordingPauseStartedUtc;
    private volatile bool _recordingPaused;
    private nint _processAudioScene;
    private TaskCompletionSource<string>? _pendingSave;
    private bool _started;
    private bool _obsStarted;
    private bool _logBridgeInstalled;
    private bool _disposing;
    private bool _resettingReplayWindow;
    private uint _previousFrameCount;
    private DateTime _previousFrameCheckUtc;
    private DateTime _replayWindowStartedUtc;
    private uint _outputWidth;
    private uint _outputHeight;
    private uint _baseWidth;
    private uint _baseHeight;
    private uint _adapterIndex;
    internal bool UseStableCaptureSelection { get; init; }
    internal CaptureAdapter? RenderAdapter { get; private set; }
    internal IReadOnlyList<string> AvailableMonitorMethods { get; private set; } = [];
    internal string? ActiveMonitorMethod { get; private set; }
    private CaptureInterop.MonitorInfo? _captureMonitor;
    private int _videoFrameRate;
    private long _preferredMonitorCaptureMethod = MonitorCaptureMethodAuto;
    private bool _automaticGameActive;
    private bool _automaticDesktopFallbackActive;
    private bool _automaticGameSourceShowing;
    private bool _gameCaptureDetectorShowing;
    private DateTime _gameCaptureDetectorActivatedUtc;
    private bool _idleOutputTransition;
    private bool _gameOutputPaused;
    private DateTime _gameHookLostUtc;
    private string _activeGameExecutable = "";
    private string _recordingGameExecutable = "";
    private string _pendingAutomaticGameExecutable = "";
    private int _automaticHookStableChecks;
    private string _lastRejectedAutomaticExecutable = "";

    public event Action<string>? Faulted;

    public string ActiveCodec { get; private set; } = "";
    public string ActiveEncoder { get; private set; } = "";
    public string ActiveEncoderDisplayName { get; private set; } = "";
    public int ActiveBitrateMbps { get; private set; }
    public EncoderCapabilities Capabilities { get; private set; } =
        EncoderCapabilities.Failed(
            Localization.Text("L.Engine.CapabilitiesPending"));
    internal AdvancedProcessAudioAvailability ProcessAudioAvailability
    {
        get;
        private set;
    } = AdvancedProcessAudioAvailability.SourceUnavailable;
    internal bool RequiresProcessAudioMonitoring =>
        ShouldMonitorProcessAudio(
            RoutingConfig,
            ProcessAudioAvailability);
    // Set when saved advanced/separate audio cannot run on this system and the
    // engine captures mixed audio instead. The user's saved config is untouched.
    internal AdvancedProcessAudioAvailability? AudioRoutingFallback
    {
        get;
        private set;
    }
    internal bool SystemAudioDropped { get; private set; }
    private Config? _routingConfig;
    private Config RoutingConfig => _routingConfig ?? _config;
    public bool IsGameCapture { get; }
    public bool IsAutomaticCapture { get; }
    public bool IsContinuousRecording { get; private set; }
    public bool IsReplayBufferEnabled { get; private set; } = true;
    public string RecordingPath { get; private set; } = "";
    public bool IsRecordingPaused => _recordingPaused;
    public string RecordingStopError { get; private set; } = "";
    internal bool IsGameCaptureDetectorActive => _gameCaptureDetectorShowing;
    public bool IsActive =>
        _started &&
        (IsReplayBufferEnabled || IsContinuousRecording) &&
        (!IsReplayBufferEnabled || (_output != 0 && ObsNative.obs_output_active(_output))) &&
        (!IsContinuousRecording || (_recordingOutput != 0 && ObsNative.obs_output_active(_recordingOutput))) &&
        _videoEncoder != 0 &&
        ObsNative.obs_encoder_active(_videoEncoder);

    public string Description
    {
        get
        {
            if (IsAutomaticCapture)
            {
                string gameName = Path.GetFileNameWithoutExtension(
                    _activeGameExecutable);
                return _automaticGameActive
                    ? Localization.Format(
                        "L.Engine.AutoGameCaptured",
                        string.IsNullOrWhiteSpace(gameName)
                            ? Localization.Text("L.Video.Game")
                            : gameName)
                    : _automaticDesktopFallbackActive
                        ? Localization.Format(
                            "L.Engine.AutoGameFallback",
                            string.IsNullOrWhiteSpace(gameName)
                                ? Localization.Text("L.Video.Game")
                                : gameName)
                    : Localization.Text("L.Engine.AutoDesktop");
            }
            if (!IsGameCapture)
                return Localization.Text("L.Video.Desktop");
            return IsGameHooked
                ? Localization.Text("L.Engine.GameCaptured")
                : Localization.Text("L.Engine.GameWaiting");
        }
    }

    public bool IsGameHooked
    {
        get
        {
            if (!IsRawGameHooked)
                return false;
            string executable = ReadStringProcedure(
                ObsNative.obs_source_get_proc_handler(_gameVideoSource),
                "get_hooked",
                "executable");
            return IsAutomaticCaptureCandidate(executable);
        }
    }

    private bool IsRawGameHooked =>
        _gameVideoSource != 0 &&
        ReadBoolProcedure(
            ObsNative.obs_source_get_proc_handler(_gameVideoSource),
            "get_hooked",
            "hooked");

    public string ActiveGameExecutable => _activeGameExecutable;
    public string RecordingGameExecutable =>
        IsContinuousRecording && IsAutomaticCapture
            ? _recordingGameExecutable
            : _activeGameExecutable;

    internal static bool IsAutomaticCaptureCandidate(string executable)
    {
        string processName = Path.GetFileNameWithoutExtension(executable.Trim());
        return processName.Length > 0 &&
               !AutomaticCaptureRejectedProcesses.Contains(processName);
    }

    internal static long RecommendedMonitorCaptureMethod(
        Version osVersion,
        bool windowsGraphicsCaptureReady = true,
        string desktopCaptureMethod = "auto")
    {
        if (desktopCaptureMethod == "dxgi")
            return MonitorCaptureMethodDxgi;

        // Borderless access only controls the capture border; OBS Auto handles cross-GPU displays.
        return windowsGraphicsCaptureReady &&
               (osVersion.Major > 10 ||
                (osVersion.Major == 10 &&
                 osVersion.Build >= WindowsGraphicsCaptureMinimumBuild))
            ? MonitorCaptureMethodWgc
            : MonitorCaptureMethodAuto;
    }

    internal static bool ShouldUseAutomaticGameCapture(
        string hookedExecutable,
        string foregroundExecutable,
        bool hasVideo) =>
        hasVideo &&
        IsAutomaticCaptureCandidate(hookedExecutable) &&
        string.Equals(
            Path.GetFileNameWithoutExtension(hookedExecutable),
            Path.GetFileNameWithoutExtension(foregroundExecutable),
            StringComparison.OrdinalIgnoreCase);

    internal static bool ShouldUseAutomaticDesktopFallback(
        string foregroundExecutable,
        string foregroundPath,
        bool isFullscreen)
    {
        if (!isFullscreen ||
            !IsAutomaticCaptureCandidate(foregroundExecutable) ||
            string.IsNullOrWhiteSpace(foregroundPath))
        {
            return false;
        }

        string normalizedPath = foregroundPath.Replace('/', '\\');
        return AutomaticGamePathMarkers.Any(marker =>
            normalizedPath.Contains(marker, StringComparison.OrdinalIgnoreCase));
    }

    internal static bool ShouldWakeGameCapture(
        CaptureInterop.ForegroundAppInfo foreground)
    {
        if (!IsAutomaticCaptureCandidate(foreground.Executable))
            return false;

        string normalizedPath = foreground.FullPath.Replace('/', '\\');
        return foreground.IsFullscreen ||
               AutomaticGamePathMarkers.Any(marker =>
                   normalizedPath.Contains(marker, StringComparison.OrdinalIgnoreCase));
    }

    internal static string? ResolveReplayGameExecutable(
        bool isAutomaticCapture,
        bool automaticGameIdentified,
        string activeGameExecutable,
        bool isGameHooked,
        string hookedExecutable)
    {
        if (isAutomaticCapture)
        {
            return automaticGameIdentified &&
                   !string.IsNullOrWhiteSpace(activeGameExecutable)
                ? activeGameExecutable
                : null;
        }

        return isGameHooked && !string.IsNullOrWhiteSpace(hookedExecutable)
            ? hookedExecutable
            : null;
    }

    public bool IsHealthy
    {
        get
        {
            if (_started && IsGameCapture && !IsGameHooked && !IsContinuousRecording)
                return true;
            if (!IsActive)
                return false;

            if (_gameOutputPaused || IsRecordingPaused)
                return true;

            uint frames = ObsNative.obs_get_total_frames();
            DateTime now = DateTime.UtcNow;
            if (_previousFrameCheckUtc == default ||
                now - _previousFrameCheckUtc >= TimeSpan.FromSeconds(3))
            {
                bool progressing = _previousFrameCheckUtc == default ||
                                   frames != _previousFrameCount;
                _previousFrameCount = frames;
                _previousFrameCheckUtc = now;
                return progressing;
            }

            return true;
        }
    }

    public int EncodedFrameCount =>
        _output == 0 ? 0 : ObsNative.obs_output_get_total_frames(_output);

    public ulong BufferedBytes =>
        _output == 0 ? 0 : ObsNative.obs_output_get_total_bytes(_output);
    public int AvailableReplaySeconds
    {
        get
        {
            if (!IsReplayBufferEnabled || !IsActive || _replayWindowStartedUtc == default)
                return 0;

            int elapsed = (int)Math.Floor(
                ((_recordingPauseStartedUtc == default ? DateTime.UtcNow : _recordingPauseStartedUtc) -
                 _replayWindowStartedUtc).TotalSeconds);
            return Math.Clamp(elapsed, 0, _config.BufferSeconds);
        }
    }
    public uint TotalRenderedFrames => ObsNative.obs_get_total_frames();
    public uint LaggedRenderedFrames => ObsNative.obs_get_lagged_frames();

    /// <summary>
    /// Updates game-hook metadata and Desktop fallback without restarting
    /// encoder or replay buffer.
    /// Must be called on Shadowless's serialized OBS thread.
    /// </summary>
    public bool RefreshCaptureState()
    {
        if (_gameVideoSource == 0)
            return false;

        if (IsGameCapture && !_gameCaptureDetectorShowing)
        {
            if (!ShouldWakeGameCapture(CaptureInterop.ForegroundApplication()))
                return false;

            SetGameCaptureDetectorShowing(true);
            Log.Write("Game candidate found; Game Capture detector activated.");
            return true;
        }

        bool hooked = IsRawGameHooked;
        string executable = hooked
            ? ReadStringProcedure(
                ObsNative.obs_source_get_proc_handler(_gameVideoSource),
                "get_hooked",
                "executable")
            : "";

        if (IsGameCapture)
        {
            bool validHook = hooked && IsAutomaticCaptureCandidate(executable);
            string previousExecutable = _activeGameExecutable;
            bool outputWasActive = IsActive;
            bool pausedBefore = _gameOutputPaused;

            if (validHook)
            {
                _activeGameExecutable = executable;
                RememberContinuousRecordingGame(executable);
                _lastRejectedAutomaticExecutable = "";
                _gameHookLostUtc = default;
                ResumeOrStartGameReplayBuffer();
            }
            else
            {
                _activeGameExecutable = "";
                if (hooked)
                {
                    if (!string.Equals(
                            _lastRejectedAutomaticExecutable,
                            executable,
                            StringComparison.OrdinalIgnoreCase))
                    {
                        _lastRejectedAutomaticExecutable = executable;
                        Log.Write(
                            "Game Capture ignored non-game process: " +
                            Path.GetFileName(executable));
                    }
                    SetGameCaptureDetectorShowing(false);
                }
                else
                {
                    _lastRejectedAutomaticExecutable = "";
                }

                SuspendOrReleaseGameReplayBuffer();

                if (!hooked && !IsActive &&
                    DateTime.UtcNow - _gameCaptureDetectorActivatedUtc >=
                    TimeSpan.FromSeconds(GameCaptureDetectorStartupSeconds) &&
                    !ShouldWakeGameCapture(CaptureInterop.ForegroundApplication()))
                {
                    SetGameCaptureDetectorShowing(false);
                }
            }

            return outputWasActive != IsActive ||
                   pausedBefore != _gameOutputPaused ||
                   !string.Equals(
                       previousExecutable,
                       _activeGameExecutable,
                       StringComparison.OrdinalIgnoreCase);
        }

        if (_desktopVideoSource == 0)
            return false;

        bool processCandidate = hooked &&
                                IsAutomaticCaptureCandidate(executable);
        bool hasVideo = hooked &&
                        ObsNative.obs_source_get_width(_gameVideoSource) > 0 &&
                        ObsNative.obs_source_get_height(_gameVideoSource) > 0;
        CaptureInterop.ForegroundAppInfo foreground =
            CaptureInterop.ForegroundApplication();
        bool hookCandidate = ShouldUseAutomaticGameCapture(
            executable,
            foreground.Executable,
            hasVideo);
        if (hookCandidate)
        {
            _lastRejectedAutomaticExecutable = "";
            bool changed = SetAutomaticDesktopFallback(false, "");
            if (_automaticGameActive)
            {
                _activeGameExecutable = executable;
                RememberContinuousRecordingGame(executable);
                return changed;
            }

            if (!AdvanceAutomaticCandidate(
                    executable,
                    AutomaticHookStableChecks))
            {
                return changed;
            }

            return SwitchAutomaticCapture(useGame: true, executable) || changed;
        }

        bool stateChanged = false;
        if (!hooked)
            _lastRejectedAutomaticExecutable = "";
        if (hooked && !processCandidate &&
            !string.Equals(
                _lastRejectedAutomaticExecutable,
                executable,
                StringComparison.OrdinalIgnoreCase))
        {
            _lastRejectedAutomaticExecutable = executable;
            Log.Write(
                $"Automatic Game Capture ignored non-game process: " +
                $"{Path.GetFileName(executable)}");
        }
        if (_automaticGameActive)
            stateChanged = SwitchAutomaticCapture(false, "");

        bool fallbackCandidate = ShouldUseAutomaticDesktopFallback(
            foreground.Executable,
            foreground.FullPath,
            foreground.IsFullscreen);
        if (!fallbackCandidate)
        {
            ResetPendingAutomaticHook();
            return SetAutomaticDesktopFallback(false, "") || stateChanged;
        }

        if (_automaticDesktopFallbackActive &&
            string.Equals(
                _activeGameExecutable,
                foreground.Executable,
                StringComparison.OrdinalIgnoreCase))
        {
            ResetPendingAutomaticHook();
            return stateChanged;
        }

        stateChanged |= SetAutomaticDesktopFallback(false, "");
        if (!AdvanceAutomaticCandidate(
                foreground.Executable,
                AutomaticFallbackStableChecks))
        {
            return stateChanged;
        }

        return SetAutomaticDesktopFallback(
                   true,
                   foreground.Executable) || stateChanged;
    }

    private bool SwitchAutomaticCapture(bool useGame, string executable)
    {
        if (useGame == _automaticGameActive)
            return false;

        nint target = useGame
            ? _gameVideoOutputSource
            : _desktopVideoSource;
        _videoSource = target;
        UpdateOverlayBaseSource();
        _automaticGameActive = useGame;
        _activeGameExecutable = useGame
            ? executable
            : _automaticDesktopFallbackActive
                ? _activeGameExecutable
                : "";
        if (useGame)
            RememberContinuousRecordingGame(executable);
        Log.Write(
            useGame
                ? $"Automatic capture switched to Game Capture: " +
                  $"{Path.GetFileName(_activeGameExecutable)}"
                : "Automatic capture returned to Desktop Capture.");
        return true;
    }

    private bool SetAutomaticDesktopFallback(bool active, string executable)
    {
        if (active == _automaticDesktopFallbackActive &&
            (!active || string.Equals(
                _activeGameExecutable,
                executable,
                StringComparison.OrdinalIgnoreCase)))
        {
            return false;
        }

        _automaticDesktopFallbackActive = active;
        _activeGameExecutable = active ? executable : "";
        if (active)
            RememberContinuousRecordingGame(executable);
        Log.Write(
            active
                ? $"Automatic capture identified game but kept Desktop Capture: " +
                  $"{Path.GetFileName(executable)}"
                : "Automatic Desktop fallback returned to normal Desktop Capture.");
        return true;
    }

    private void RememberContinuousRecordingGame(string executable)
    {
        if (!IsContinuousRecording || string.IsNullOrWhiteSpace(executable))
            return;

        _recordingGameExecutable = executable;
    }

    private bool AdvanceAutomaticCandidate(string executable, int requiredChecks)
    {
        if (!string.Equals(
                _pendingAutomaticGameExecutable,
                executable,
                StringComparison.OrdinalIgnoreCase))
        {
            _pendingAutomaticGameExecutable = executable;
            _automaticHookStableChecks = 1;
            return false;
        }

        _automaticHookStableChecks++;
        if (_automaticHookStableChecks < requiredChecks)
            return false;

        ResetPendingAutomaticHook();
        return true;
    }

    private void ResetPendingAutomaticHook()
    {
        _pendingAutomaticGameExecutable = "";
        _automaticHookStableChecks = 0;
    }

    public ObsReplayEngine(
        Config config,
        bool windowsGraphicsCaptureReady = true)
    {
        _config = config;
        _windowsGraphicsCaptureReady = windowsGraphicsCaptureReady;
        IsGameCapture = string.Equals(
            config.CaptureSource,
            "game",
            StringComparison.OrdinalIgnoreCase);
        IsAutomaticCapture = !IsGameCapture;
        IsReplayBufferEnabled = config.InstantClipEnabled;
        IsContinuousRecording = string.Equals(
            config.CaptureMode,
            "recording",
            StringComparison.OrdinalIgnoreCase);
        _savedCallback = OnReplaySaved;
        _stoppedCallback = OnOutputStopped;
        _recordingStoppedCallback = OnRecordingOutputStopped;
    }

    public void Start()
    {
        if (_started)
            return;

        lock (ContextGate)
        {
            if (_contextOwned)
                throw new InvalidOperationException(
                    Localization.Text("L.Engine.InUse"));
            _contextOwned = true;
        }

        try
        {
            InitializeObs();
            Capabilities = DetectCapabilities();
            ProcessAudioAvailability = DetectProcessAudioAvailability(
                Environment.OSVersion.Version,
                HasInputType("shadowless_process_audio_capture"));
            Config routing = ResolveAudioRoutingConfig(
                _config,
                ProcessAudioAvailability,
                out bool audioRoutingFallback);
            if (audioRoutingFallback)
            {
                _routingConfig = routing;
                AudioRoutingFallback = ProcessAudioAvailability;
                Log.Write(
                    "Audio routing unavailable (" + ProcessAudioAvailability +
                    ", Windows build " + Environment.OSVersion.Version.Build +
                    "); capturing mixed audio. Saved audio settings are kept.");
            }
            EnsureConfiguredCodecIsSupported();
            Config withSystemTrack = ResolveSystemTrack(RoutingConfig, out bool systemDropped);
            if (systemDropped)
            {
                // All six tracks are taken by apps and the microphone. Keep the user's app routing and
                // skip only the System track instead of refusing to capture (saved settings stay as they are).
                _routingConfig = withSystemTrack;
                SystemAudioDropped = true;
                Log.Write("Advanced audio: all six tracks are in use; recording without the System track. Saved audio settings are kept.");
            }
            CreateSources();
            CreateEncoders();
            CreateOutput();
            ApplyPreferredMonitorCaptureMethod();
            _started = true;

            Log.Write(
                $"OBS pipeline: version={ObsVersion()}, source={Description}, " +
                $"gpu={Capabilities.AdapterName}, encoder={ActiveEncoder}, " +
                $"codec={ActiveCodec}, bitrate={ActiveBitrateMbps} Mbps, " +
                $"fps={_config.FrameRate}, maxSize={_config.MaxReplaySizeMb} MB, " +
                $"mic={_config.MicrophoneVolume}%+{_config.MicrophoneBoostDb}dB, " +
                $"windowsBuild={Environment.OSVersion.Version.Build}, " +
                $"audioRouting={RoutingConfig.AudioRoutingMode}" +
                $"{(RoutingConfig.SeparateAudioTracks ? "+separate" : "")}, " +
                $"audioFallback={AudioRoutingFallback?.ToString() ?? (SystemAudioDropped ? "NoFreeSystemTrack" : "none")}");
        }
        catch
        {
            Dispose();
            throw;
        }
    }

    public static EncoderCapabilities ProbeCapabilities(Config config)
    {
        lock (ContextGate)
        {
            if (_contextOwned)
                return EncoderCapabilities.Failed(
                    Localization.Text("L.Engine.InUse"));
            _contextOwned = true;
        }

        ObsReplayEngine probe;
        try
        {
            probe = new ObsReplayEngine(config);
        }
        catch
        {
            lock (ContextGate)
                _contextOwned = false;
            throw;
        }

        using (probe)
            try
            {
                probe.InitializeObs();
                return probe.DetectCapabilities();
            }
            catch (Exception exception)
            {
                Log.Write($"GPU capability detection failed: {exception}");
                return EncoderCapabilities.Failed(exception.Message);
            }
    }

    public ReplaySaveOperation BeginSaveReplay(
        CancellationToken cancellationToken = default)
    {
        if (!IsReplayBufferEnabled)
            throw new InvalidOperationException(Localization.Text("L.Engine.BufferStopped"));
        if (IsRecordingPaused)
            throw new InvalidOperationException(
                Localization.Text("L.Capture.PausedHint"));
        if (IsAutomaticCapture)
            RefreshCaptureState();
        if (IsGameCapture && _gameOutputPaused)
        {
            if (!ObsNative.obs_output_pause(_output, false))
                throw new InvalidOperationException(
                    Localization.Text("L.Engine.BufferStartFailed"));
            _gameOutputPaused = false;
            _gameHookLostUtc = DateTime.UtcNow;
            Log.Write("Paused Game Capture buffer resumed for replay save.");
        }

        Task<string> completion;
        ulong initialMuxBytes;
        lock (_saveGate)
        {
            if (!IsActive)
                throw new InvalidOperationException(
                    Localization.Text("L.Engine.BufferStopped"));
            if (_pendingSave is not null)
                throw new InvalidOperationException(
                    Localization.Text("L.Engine.SavePending"));

            _pendingSave = new TaskCompletionSource<string>(
                TaskCreationOptions.RunContinuationsAsynchronously);
            completion = _pendingSave.Task;
            initialMuxBytes = BufferedBytes;
            nint procedures = ObsNative.obs_output_get_proc_handler(_output);
            if (procedures == 0 ||
                !ObsNative.proc_handler_call(procedures, "save", 0))
            {
                _pendingSave = null;
                throw new InvalidOperationException(
                    Localization.Text("L.Engine.SaveRejected"));
            }
        }

        bool isGameHooked = IsGameHooked;
        string hookedExecutable = isGameHooked
            ? ReadStringProcedure(
                ObsNative.obs_source_get_proc_handler(_gameVideoSource),
                "get_hooked",
                "executable")
            : "";
        string? replayGameExecutable = ResolveReplayGameExecutable(
            IsAutomaticCapture,
            _automaticGameActive || _automaticDesktopFallbackActive,
            _activeGameExecutable,
            isGameHooked,
            hookedExecutable);
        if (IsAutomaticCapture && isGameHooked &&
            !string.Equals(
                replayGameExecutable,
                hookedExecutable,
                StringComparison.OrdinalIgnoreCase))
        {
            Log.Write(
                "Replay routing ignored inactive Game Capture hook: " +
                Path.GetFileName(hookedExecutable));
        }

        return new ReplaySaveOperation(
            WaitForSaveCompletionAsync(completion, cancellationToken),
            initialMuxBytes,
            replayGameExecutable);
    }

    public Task<string> SaveReplayAsync(
        CancellationToken cancellationToken = default) =>
        BeginSaveReplay(cancellationToken).Completion;

    public bool HasSaveSnapshotStarted(ReplaySaveOperation operation) =>
        BufferedBytes != operation.InitialMuxBytes;

    public void ResetReplayWindow()
    {
        if (!IsReplayBufferEnabled)
            throw new InvalidOperationException(Localization.Text("L.Engine.BufferStopped"));
        if (IsRecordingPaused)
            throw new InvalidOperationException(
                Localization.Text("L.Capture.PausedHint"));
        if (!IsActive)
            throw new InvalidOperationException(
                Localization.Text("L.Engine.BufferStopped"));

        _resettingReplayWindow = true;
        try
        {
            ObsNative.obs_output_stop(_output);
            for (int attempt = 0;
                 attempt < 80 && ObsNative.obs_output_active(_output);
                 attempt++)
            {
                Thread.Sleep(25);
            }
            if (ObsNative.obs_output_active(_output))
            {
                ObsNative.obs_output_force_stop(_output);
                for (int attempt = 0;
                     attempt < 40 && ObsNative.obs_output_active(_output);
                     attempt++)
                {
                    Thread.Sleep(25);
                }
            }
            if (ObsNative.obs_output_active(_output) ||
                !ObsNative.obs_output_start(_output))
            {
                string error = PtrToString(
                    ObsNative.obs_output_get_last_error(_output));
                throw new InvalidOperationException(
                    string.IsNullOrWhiteSpace(error)
                        ? Localization.Text("L.Engine.BufferStartFailed")
                        : error);
            }

            _replayWindowStartedUtc = DateTime.UtcNow;
            Log.Write("Replay window advanced after save.");
        }
        finally
        {
            _resettingReplayWindow = false;
        }
    }

    private async Task<string> WaitForSaveCompletionAsync(
        Task<string> completion,
        CancellationToken cancellationToken)
    {
        using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
        timeout.CancelAfter(TimeSpan.FromSeconds(45));
        try
        {
            return await completion.WaitAsync(timeout.Token);
        }
        catch (OperationCanceledException) when (
            timeout.IsCancellationRequested && !cancellationToken.IsCancellationRequested)
        {
            // OBS may still emit saved; keep its request until the callback or disposal.
            throw new TimeoutException(
                Localization.Text("L.Engine.SaveTimeout"));
        }
    }

    private void InitializeObs()
    {
        string baseDirectory = AppContext.BaseDirectory;
        string obsPath = Path.Combine(baseDirectory, ObsNative.Library);
        if (!File.Exists(obsPath))
        {
            throw new FileNotFoundException(
                Localization.Text("L.Engine.ModuleMissing"),
                obsPath);
        }

        if (_obsLibrary == 0)
            _obsLibrary = NativeLibrary.Load(obsPath);
        _logBridgeInstalled = ObsLogBridge.Install();

        string configDirectory = AppDataPaths.ObsConfigDirectory;
        Directory.CreateDirectory(configDirectory);
        _obsStarted = ObsNative.obs_startup(
            Localization.CultureName,
            configDirectory,
            0);
        if (!_obsStarted)
            throw new InvalidOperationException(
                Localization.Text("L.Engine.InitFailed"));

        string version = ObsVersion();
        if (!string.Equals(version, RequiredObsVersion, StringComparison.Ordinal))
        {
            throw new InvalidOperationException(
                Localization.Text("L.Engine.VersionMismatch"));
        }

        string dataRoot = Path.Combine(baseDirectory, "data");
        ObsNative.obs_add_data_path(
            ToObsPath(Path.Combine(dataRoot, "libobs")) + "/");

        // OBS injects graphics-hook*.dll into captured games. Windows can keep
        // that image mapped until the game exits, even after OBS shuts down.
        // Serve plugin data from a user cache so games never lock Shadowless's
        // installation or portable directory.
        string pluginDataRoot = ObsPluginDataCache.Prepare(dataRoot);
        Log.Write($"OBS plugin data cache ready: {pluginDataRoot}");

        List<CaptureInterop.MonitorInfo> monitors = CaptureInterop.EnumerateMonitors();
        CaptureInterop.MonitorInfo monitor =
            _config.MonitorIndex >= 0 && _config.MonitorIndex < monitors.Count
                ? monitors[_config.MonitorIndex]
                : monitors.FirstOrDefault()
                  ?? throw new InvalidOperationException(
                      Localization.Text("L.Engine.MonitorMissing"));
        // Both automatic modes can hook different games over pipeline lifetime,
        // so fixed OBS canvas follows selected monitor rather than one process.
        (int captureWidth, int captureHeight) = (monitor.Width, monitor.Height);
        _captureMonitor = monitor;
        if (_config.MonitorIndex != monitor.Index)
            Log.Write($"Requested monitor {_config.MonitorIndex} is unavailable; using monitor {monitor.Index}.");
        _baseWidth = (uint)captureWidth;
        _baseHeight = (uint)captureHeight;
        (uint outputWidth, uint outputHeight) = ResolveOutputSize(
            _baseWidth,
            _baseHeight,
            _config.RecordingResolution);
        _outputWidth = outputWidth;
        _outputHeight = outputHeight;
        if (UseStableCaptureSelection && !GpuPreference.IsLegacy(_config.GpuPreference))
        {
            RenderAdapter = GpuPreference.Resolve(GpuPreference.Enumerate(), _config.GpuPreference, monitor.Handle);
            _adapterIndex = RenderAdapter?.Index ?? 0;
            Log.Write($"OBS render GPU: {RenderAdapter?.Name ?? "OBS default"} (adapter {_adapterIndex}).");
        }
        else
            _adapterIndex = GpuPreference.AdapterIndex(_config.GpuPreference);

        try
        {
            ResetObsVideo(
                IsGameCapture && !IsContinuousRecording ? GameCaptureIdleFrameRate : _config.FrameRate,
                diagnoseOnFailure: true);
        }
        catch (InvalidOperationException exception) when (UseStableCaptureSelection && RenderAdapter is not null)
        {
            throw new CaptureSelectionException("gpu-video-init-failed",
                $"OBS could not initialize video on {RenderAdapter.Name}. {exception.Message}");
        }
        if (RenderAdapter is { } selected && ObsCaptureProbe.RendererLuid() != selected.Luid)
            throw new CaptureSelectionException("gpu-changed",
                "The capture GPU changed during initialization. Start capture again.");

        var audio = new ObsNative.AudioInfo
        {
            SamplesPerSecond = 48_000,
            Speakers = ObsNative.SpeakerLayout.Stereo,
        };
        if (!ObsNative.obs_reset_audio(ref audio))
            throw new InvalidOperationException(
                Localization.Text("L.Engine.AudioFailed"));

        ObsNative.obs_add_module_path(
            ToObsPath(Path.Combine(baseDirectory, "obs-plugins", "64bit")),
            ToObsPath(Path.Combine(pluginDataRoot, "obs-plugins", "%module%")));
        ObsNative.obs_load_all_modules();
        ObsNative.obs_post_load_modules();
        if (UseStableCaptureSelection)
            AvailableMonitorMethods = ObsCaptureProbe.ReadMethods();
    }

    private void ResetObsVideo(int frameRate, bool diagnoseOnFailure = false)
    {
        if (_videoFrameRate == frameRate)
            return;

        string baseDirectory = AppContext.BaseDirectory;
        nint graphicsModule = Marshal.StringToCoTaskMemUTF8(
            Path.Combine(baseDirectory, "libobs-d3d11.dll"));
        try
        {
            var video = new ObsNative.VideoInfo
            {
                GraphicsModule = graphicsModule,
                FpsNum = (uint)frameRate,
                FpsDen = 1,
                BaseWidth = _baseWidth,
                BaseHeight = _baseHeight,
                OutputWidth = _outputWidth,
                OutputHeight = _outputHeight,
                OutputFormat = ObsNative.VideoFormat.Nv12,
                Adapter = _adapterIndex,
                GpuConversion = true,
                ColorSpace = ObsNative.VideoColorSpace.Cs709,
                Range = ObsNative.VideoRange.Partial,
                ScaleType = _config.FrameRate >= 120
                    ? ObsNative.ScaleType.Bilinear
                    : ObsNative.ScaleType.Bicubic,
            };
            int result = ObsNative.obs_reset_video(ref video);
            if (result != 0)
            {
                if (diagnoseOnFailure)
                {
                    DiagnoseEffects(
                        baseDirectory,
                        Path.Combine(baseDirectory, "data"));
                }
                throw new InvalidOperationException(
                    Localization.Format("L.Engine.VideoFailed", result));
            }
            ObsNative.obs_set_video_levels(
                ObsSdrWhiteLevel,
                ObsHdrNominalPeakLevel);
            _videoFrameRate = frameRate;
            if (_videoEncoder != 0)
            {
                ObsNative.obs_encoder_set_video(
                    _videoEncoder,
                    ObsNative.obs_get_video());
            }
            Log.Write($"OBS video clock: {frameRate} FPS.");
        }
        finally
        {
            Marshal.FreeCoTaskMem(graphicsModule);
        }
    }

    private EncoderCapabilities DetectCapabilities()
    {
        string adapterName = Localization.Text("L.Gpu.Generic");
        ObsNative.AdapterCallback callback = (_, name, id) =>
        {
            if (id == _adapterIndex)
                adapterName = PtrToString(name);
            return true;
        };

        ObsNative.obs_enter_graphics();
        try
        {
            ObsNative.gs_enum_adapters(callback, 0);
        }
        finally
        {
            ObsNative.obs_leave_graphics();
        }

        var registered = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        for (nuint index = 0;
             ObsNative.obs_enum_encoder_types(index, out nint encoderId);
             index++)
        {
            string id = PtrToString(encoderId);
            if (!string.IsNullOrWhiteSpace(id))
                registered.Add(id);
        }

        var capabilities = new EncoderCapabilities(
            adapterName,
            EncoderCatalog.Available(registered, adapterName));
        string available = string.Join(
            ", ",
            CapabilityCodecNames
                .Where(capabilities.Supports)
                .Select(codec =>
                    $"{codec}:{capabilities.Preferred(codec)!.FamilyDisplayName}"));
        Log.Write(
            $"GPU capability: adapter={capabilities.AdapterName}; " +
            $"hardware encoders={available}");
        return capabilities;
    }

    private void EnsureConfiguredCodecIsSupported()
    {
        if (Capabilities.Supports(_config.Codec))
            return;

        string? fallback = Capabilities.FallbackCodec();
        if (fallback is null)
        {
            if (UseStableCaptureSelection)
                throw new CaptureSelectionException("encoder-unavailable",
                    $"OBS reports no supported hardware encoder with {Capabilities.AdapterName} as the render GPU.");
            throw new InvalidOperationException(
                Localization.Text("L.Engine.NoEncoder"));
        }

        Log.Write(Localization.Format(
            "L.Engine.CodecFallback",
            _config.Codec,
            Capabilities.AdapterName,
            fallback));
        _config.Codec = fallback;
    }

    private static string ToObsPath(string path) => path.Replace('\\', '/');

    private static (uint Width, uint Height) ResolveOutputSize(
        uint sourceWidth,
        uint sourceHeight,
        string setting) =>
        setting.ToLowerInvariant() switch
        {
            "720p" => (1280, 720),
            "1080p" => (1920, 1080),
            "1440p" => (2560, 1440),
            "2160p" => (3840, 2160),
            _ => (sourceWidth, sourceHeight),
        };

    private static void DiagnoseEffects(string baseDirectory, string dataRoot)
    {
        nint graphics = 0;
        bool entered = false;
        try
        {
            int result = ObsNative.gs_create(
                out graphics,
                Path.Combine(baseDirectory, "libobs-d3d11.dll"),
                0);
            if (result != 0 || graphics == 0)
            {
                Log.Write($"OBS effect diagnostic: gs_create={result}");
                return;
            }

            ObsNative.gs_enter_context(graphics);
            entered = true;
            foreach (string name in DiagnosticEffectNames)
            {
                nint error = 0;
                nint effect = ObsNative.gs_effect_create_from_file(
                    ToObsPath(Path.Combine(dataRoot, "libobs", name)),
                    out error);
                string details = error == 0
                    ? ""
                    : Marshal.PtrToStringUTF8(error) ?? "";
                Log.Write(
                    $"OBS effect diagnostic: {name}={(effect == 0 ? "FAIL" : "OK")}" +
                    (details.Length == 0 ? "" : $"; {details}"));
                if (effect != 0)
                    ObsNative.gs_effect_destroy(effect);
                if (error != 0)
                    ObsNative.bfree(error);
            }
        }
        catch (Exception ex)
        {
            Log.Write($"OBS effect diagnostic failed: {ex.Message}");
        }
        finally
        {
            if (entered)
                ObsNative.gs_leave_context();
            if (graphics != 0)
                ObsNative.gs_destroy(graphics);
        }
    }

    private void CreateSources()
    {
        // Keep source selection and canvas dimensions on the same startup snapshot.
        CaptureInterop.MonitorInfo monitor = _captureMonitor ??
            throw new InvalidOperationException(Localization.Text("L.Engine.MonitorMissing"));

        if (IsAutomaticCapture)
        {
            _desktopVideoSource = CreateMonitorSource(monitor);
            _gameVideoSource = CreateGameSource(desktopFallback: true);
            _gameVideoOutputSource = CreateStretchedGameOutput(
                _gameVideoSource);
            _videoSource = _desktopVideoSource;

            // Game Capture stops looking for a target when it is not visible.
            // Keep only its lightweight hook detector visible while Desktop is
            // rendered. Output still contains one video source at a time.
            ObsNative.obs_source_inc_showing(_gameVideoSource);
            _automaticGameSourceShowing = true;
        }
        else
        {
            _gameVideoSource = CreateGameSource(desktopFallback: false);
            _gameVideoOutputSource = CreateStretchedGameOutput(
                _gameVideoSource);
            _videoSource = _gameVideoOutputSource;
            // Detector stays dormant until a plausible foreground game appears.
            // This prevents hooks into unrelated fullscreen applications and
            // leaves GPU nearly idle while no game is running.
        }

        if (_videoSource == 0)
            throw new InvalidOperationException(
                Localization.Text("L.Engine.VideoSourceFailed"));

        // Desktop Capture already matches the selected monitor. Game Capture
        // can expose a different in-game resolution (for example stretched
        // 1280x1024 on a 2560x1440 display), so its scene expands the native
        // game frame to the full recording canvas.
        ObsNative.obs_set_output_source(0, _videoSource);
        ApplyCaptureOverlays(_config.CaptureOverlaysEnabled, _config.CaptureOverlays);

        bool usesDetectedGameAudio = UsesDetectedGameAudio(
            RoutingConfig,
            ProcessAudioAvailability);
        if (UsesSeparateGameAudio(RoutingConfig) &&
            ProcessAudioAvailability != AdvancedProcessAudioAvailability.Available)
            throw new AdvancedProcessAudioUnavailableException(ProcessAudioAvailability);
        if (IsAdvancedAudioRouting || usesDetectedGameAudio)
        {
            _processAudioScene = ObsNative.obs_scene_create_private(
                "Shadowless Process Audio Mixer");
            if (_processAudioScene == 0)
            {
                throw new InvalidOperationException(
                    "Could not create the process audio mixer.");
            }
            nint sceneSource = ObsNative.obs_scene_get_source(_processAudioScene);
            ObsNative.obs_source_set_audio_mixers(sceneSource, 0x3Fu);
            ObsNative.obs_set_output_source(1, sceneSource);
            if (usesDetectedGameAudio)
                Log.Write("Detected game audio routing enabled.");
            if (UsesSeparateGameAudio(RoutingConfig))
            {
                ReconcileSeparateSystemAudio(null);
            }
            if (IsAdvancedAudioRouting && RoutingConfig.CaptureSystemAudio)
                ReconcileSeparateSystemAudio(null);
        }

        if (!IsAdvancedAudioRouting &&
            !usesDetectedGameAudio &&
            _config.CaptureSystemAudio)
        {
            nint system = CreateAudioSource(
                "wasapi_output_capture",
                IsGameCapture ? "Shadowless Game Audio" : "Shadowless System Audio",
                _config.SystemAudioDeviceId,
                _config.SeparateAudioTracks ? 1u : 1u,
                SystemAudioGain);
            _audioSources.Add(system);
            _systemAudioSource = system;
            _systemAudioDeviceId = _config.SystemAudioDeviceId;
            ObsNative.obs_set_output_source(1, system);
        }

        if (_config.CaptureMicrophone)
        {
            uint micMix = IsAdvancedAudioRouting
                ? MixerBit(_config.AdvancedMicrophoneTrack)
                : RoutingConfig.SeparateAudioTracks && _config.CaptureSystemAudio
                    ? MixerBit(3)
                    : 1u;
            string deviceId = AudioDevices.ResolveMicrophone(_config.MicrophoneDeviceId);
            if (!string.IsNullOrWhiteSpace(_config.MicrophoneDeviceId) && deviceId != _config.MicrophoneDeviceId)
                Log.Write("Preferred microphone unavailable; using the current default input.");
            nint microphone = CreateAudioSource(
                "wasapi_input_capture",
                "Shadowless Microphone",
                deviceId,
                micMix,
                MicrophoneGain);
            _audioSources.Add(microphone);
            _microphoneSource = microphone;
            _microphoneDeviceId = deviceId;
            ObsNative.obs_set_output_source(2, microphone);
        }

    }

    private nint CreateGameSource(bool desktopFallback)
    {
        nint settings = ObsNative.obs_data_create();
        try
        {
            ObsNative.obs_data_set_string(
                settings,
                "capture_mode",
                "any_fullscreen");
            ObsNative.obs_data_set_bool(settings, "capture_cursor", true);
            // Avoid copying game frames at twice the recording frame rate.
            ObsNative.obs_data_set_bool(settings, "limit_framerate", true);
            ObsNative.obs_data_set_bool(settings, "anti_cheat_hook", true);
            ObsNative.obs_data_set_int(settings, "hook_rate", 1);
            // Automatic mode keeps WASAPI active across source changes. This
            // prevents an audio gap and duplicate system/game audio at switch.
            ObsNative.obs_data_set_bool(
                settings,
                "capture_audio",
                false);
            nint source = ObsNative.obs_source_create(
                "game_capture",
                desktopFallback
                    ? "Shadowless Automatic Game Capture"
                    : "Shadowless Game Capture",
                settings,
                0);
            if (source == 0)
            {
                throw new InvalidOperationException(
                    Localization.Text("L.Engine.VideoSourceFailed"));
            }
            return source;
        }
        finally
        {
            ObsNative.obs_data_release(settings);
        }
    }

    private nint CreateMonitorSource(CaptureInterop.MonitorInfo monitor)
    {
        if (UseStableCaptureSelection)
        {
            if (!CaptureInterop.EnumerateMonitors().Any(current => current.Handle == monitor.Handle &&
                string.Equals(current.DeviceId, monitor.DeviceId, StringComparison.OrdinalIgnoreCase)))
                throw new CaptureSelectionException("capture-display-unavailable",
                    "The selected display changed during initialization. Start capture again.");
            IReadOnlyList<long> methods = MonitorCapturePolicy.Resolve(_config.DesktopCaptureMethod,
                AvailableMonitorMethods.Contains("dxgi") && ObsCaptureProbe.CanDuplicate(monitor.Handle),
                AvailableMonitorMethods.Contains("wgc") && monitor.Handle != 0,
                _windowsGraphicsCaptureReady);
            foreach (long method in methods)
            {
                nint source = CreateMonitorSourceWithMethod(monitor, method);
                Log.Write($"Display capture initialization: method={MonitorCapturePolicy.Name(method)}, " +
                    $"requested={_config.DesktopCaptureMethod}, display={monitor.Index}, created={source != 0}.");
                if (source == 0) continue;
                ActiveMonitorMethod = MonitorCapturePolicy.Name(method);
                return source;
            }
            throw new CaptureSelectionException("capture-method-init-failed",
                "OBS could not create Display Capture with the available requested methods.");
        }

        return CreateLegacyMonitorSource(monitor);
    }

    private nint CreateLegacyMonitorSource(CaptureInterop.MonitorInfo monitor)
    {
        // WGC excludes protected video from captured frames instead of
        // competing with DRM presentation through Desktop Duplication.
        // Explicit DXGI avoids WGC cursor suppression in exclusive fullscreen.
        _preferredMonitorCaptureMethod =
            RecommendedMonitorCaptureMethod(
                Environment.OSVersion.Version,
                _windowsGraphicsCaptureReady,
                _config.DesktopCaptureMethod);
        int monitorAdapter = GpuPreference.MonitorAdapterIndex(monitor.Handle);
        long requestedMethod = _preferredMonitorCaptureMethod;
        _preferredMonitorCaptureMethod = CaptureAdapterPolicy.ResolveMonitorMethod(
            requestedMethod, _adapterIndex, monitorAdapter,
            RecommendedMonitorCaptureMethod(Environment.OSVersion.Version,
                _windowsGraphicsCaptureReady, "auto") == MonitorCaptureMethodWgc);
        Log.Write(
            $"Desktop capture selection: monitor={monitor.Index}, device={monitor.DeviceId}, " +
            $"size={monitor.Width}x{monitor.Height}, OBS adapter={_adapterIndex}, " +
            $"display adapter={monitorAdapter}, preference={_config.GpuPreference}, " +
            $"requested method={requestedMethod}, selected method={_preferredMonitorCaptureMethod}.");
        if (requestedMethod != _preferredMonitorCaptureMethod)
            Log.Write("Cross-adapter DXGI capture detected; requesting a cross-GPU backend. " +
                "The saved compatibility setting is unchanged; verify capture on this device.");
        else if (monitorAdapter < 0)
            Log.Write("Display adapter ownership is unknown; cross-adapter capture cannot be assessed.");
        // Avoid starting an incompatible DXGI session on a confirmed cross-GPU display.
        // Otherwise retain DXGI startup until the output is ready for the switch.
        long captureMethod = MonitorCaptureMethodDxgi;
        if (requestedMethod != _preferredMonitorCaptureMethod)
            captureMethod = _preferredMonitorCaptureMethod;
        string preferredMethodName = _preferredMonitorCaptureMethod switch
        {
            MonitorCaptureMethodWgc => "WGC",
            MonitorCaptureMethodDxgi => "DXGI",
            _ => "Auto",
        };
        Log.Write(
            $"Desktop capture startup backend: {captureMethod} (0=Auto, 1=DXGI, 2=WGC); " +
            $"preferred={preferredMethodName}; " +
            $"Windows {Environment.OSVersion.Version}");
        nint source = CreateMonitorSourceWithMethod(monitor, captureMethod);
        if (source == 0)
            throw new InvalidOperationException(Localization.Text("L.Engine.VideoSourceFailed"));
        return source;
    }

    private static nint CreateMonitorSourceWithMethod(CaptureInterop.MonitorInfo monitor, long method)
    {
        nint settings = ObsNative.obs_data_create();
        if (settings == 0) return 0;
        try
        {
            ObsNative.obs_data_set_int(settings, "method", method);
            ObsNative.obs_data_set_string(settings, "monitor_id", monitor.DeviceId);
            ObsNative.obs_data_set_bool(settings, "capture_cursor", true);
            // Shadowless currently records SDR (NV12/Rec. 709). Request an SDR
            // capture surface so HDR desktops remain visible in SDR output.
            ObsNative.obs_data_set_bool(settings, "force_sdr", true);
            return ObsNative.obs_source_create(
                ObsCaptureProbe.SourceId, "Shadowless Display Capture", settings, 0);
        }
        finally
        {
            ObsNative.obs_data_release(settings);
        }
    }

    private void ApplyPreferredMonitorCaptureMethod()
    {
        if (UseStableCaptureSelection || _desktopVideoSource == 0 ||
            _preferredMonitorCaptureMethod == MonitorCaptureMethodDxgi)
        {
            return;
        }

        nint settings = ObsNative.obs_data_create();
        try
        {
            ObsNative.obs_data_set_int(
                settings,
                "method",
                _preferredMonitorCaptureMethod);
            ObsNative.obs_source_update(_desktopVideoSource, settings);
            string methodName = _preferredMonitorCaptureMethod == MonitorCaptureMethodWgc
                ? "WGC" : "Auto";
            Log.Write($"Desktop capture backend switch requested: {methodName}.");
        }
        finally
        {
            ObsNative.obs_data_release(settings);
        }
    }

    private static nint CreateAudioSource(
        string sourceId,
        string name,
        string deviceId,
        uint mixers,
        float volume)
    {
        nint settings = ObsNative.obs_data_create();
        try
        {
            ObsNative.obs_data_set_string(
                settings,
                "device_id",
                string.IsNullOrWhiteSpace(deviceId) ? "default" : deviceId);
            ObsNative.obs_data_set_bool(
                settings,
                "use_device_timing",
                sourceId == "wasapi_output_capture");
            nint source = ObsNative.obs_source_create(sourceId, name, settings, 0);
            if (source == 0)
                throw new InvalidOperationException(
                    Localization.Format("L.Engine.AudioSourceFailed", name));
            ObsNative.obs_source_set_audio_mixers(source, mixers);
            ObsNative.obs_source_set_volume(source, volume);
            Log.Write(
                $"Audio gain: source={name}, requested={volume:0.000}, " +
                $"applied={ObsNative.obs_source_get_volume(source):0.000}");
            return source;
        }
        finally
        {
            ObsNative.obs_data_release(settings);
        }
    }

    // Mixed desktop audio always has one encoder, even with both inputs disabled.
    public void ApplyAudioSources()
    {
        if (_disposing || !_obsStarted)
            return;
        if (_config.SupportsLiveDeviceAudio)
        {
            ReconcileDeviceAudioSource(ref _systemAudioSource, ref _systemAudioDeviceId,
                _config.CaptureSystemAudio, _config.SystemAudioDeviceId,
                "wasapi_output_capture", "Shadowless System Audio", 1, SystemAudioGain);
            ReconcileDeviceAudioSource(ref _microphoneSource, ref _microphoneDeviceId,
                _config.CaptureMicrophone, AudioDevices.ResolveMicrophone(_config.MicrophoneDeviceId),
                "wasapi_input_capture", "Shadowless Microphone", 2, MicrophoneGain);
            if (_audioEncoders.Count > 0)
                ObsNative.obs_encoder_set_name(_audioEncoders[0], BuildAudioTrackName(RoutingConfig, 1));
        }
        ApplyAudioLevels();
    }

    // Called on the OBS scheduler in every audio mode; outputs and mixer assignments stay intact.
    internal void RefreshMicrophoneDevice()
    {
        if (_disposing || !_obsStarted || !_config.CaptureMicrophone || _microphoneSource == 0)
            return;
        string deviceId = AudioDevices.ResolveMicrophone(_config.MicrophoneDeviceId);
        if (deviceId == _microphoneDeviceId)
            return;
        nint settings = ObsNative.obs_data_create();
        try
        {
            ObsNative.obs_data_set_string(settings, "device_id", deviceId.Length == 0 ? "default" : deviceId);
            ObsNative.obs_source_update(_microphoneSource, settings);
            _microphoneDeviceId = deviceId;
            Log.Write(deviceId == _config.MicrophoneDeviceId
                ? "Microphone switched to the preferred input."
                : "Microphone switched to the current default input.");
        }
        finally
        {
            ObsNative.obs_data_release(settings);
        }
    }

    private void ReconcileDeviceAudioSource(
        ref nint source, ref string appliedDeviceId, bool enabled, string deviceId,
        string sourceId, string name, uint channel, float volume)
    {
        if (enabled && source != 0 && appliedDeviceId == deviceId)
            return;
        if (!enabled && source == 0)
            return;

        // Create first so a failed device change keeps the previous source alive.
        nint replacement = enabled ? CreateAudioSource(sourceId, name, deviceId, 1u, volume) : 0;
        ObsNative.obs_set_output_source(channel, replacement);
        if (source != 0)
        {
            _audioSources.Remove(source);
            ObsNative.obs_source_remove(source);
            ObsNative.obs_source_release(source);
        }
        source = replacement;
        appliedDeviceId = deviceId;
        if (source != 0)
            _audioSources.Add(source);
        Log.Write($"Audio source updated without pipeline restart: channel={channel}, enabled={enabled}.");
    }

    // Called through the OBS scheduler so source reconciliation and disposal cannot overlap.
    public void ApplyAudioLevels()
    {
        if (_disposing || !_obsStarted)
            return;

        float systemVolume = SystemAudioGain;
        if (_systemAudioSource != 0)
            ObsNative.obs_source_set_volume(_systemAudioSource, systemVolume);
        if (IsAdvancedAudioRouting)
        {
            systemVolume = _advancedSystemReady ? systemVolume : 0;
            if (_separateSystemSource != 0)
                ObsNative.obs_source_set_volume(_separateSystemSource, systemVolume);
            foreach (nint source in _advancedSystemSources)
                ObsNative.obs_source_set_volume(source, systemVolume);
        }
        if (UsesDetectedGameAudio(RoutingConfig, ProcessAudioAvailability))
        {
            foreach (nint source in _processAudioSceneItems.Keys)
                ObsNative.obs_source_set_volume(source, systemVolume);
        }
        if (_microphoneSource != 0)
        {
            ObsNative.obs_source_set_volume(
                _microphoneSource,
                MicrophoneGain);
        }
    }

    private static float NormalizeVolume(int percent) =>
        Math.Clamp(percent, 0, 100) / 100f;

    private float SystemAudioGain => _config.SystemAudioMuted
        ? 0 : NormalizeVolume(_config.SystemAudioVolume);

    private float MicrophoneGain => _config.MicrophoneMuted
        ? 0 : NormalizeVolume(_config.MicrophoneVolume) *
              DecibelsToLinear(_config.MicrophoneBoostDb);

    private static float DecibelsToLinear(int decibels) =>
        MathF.Pow(10f, Math.Clamp(decibels, 0, 20) / 20f);

    internal ProcessAudioReconcileResult ReconcileProcessAudio(
        ProcessSnapshot snapshot)
    {
        ObjectDisposedException.ThrowIf(_disposing, this);
        if (!_obsStarted)
            throw new InvalidOperationException("The OBS pipeline is not initialized.");

        _processAudioReconciler ??= new ProcessAudioReconciler(
            CreateProcessAudioSource,
            DestroyProcessAudioSource,
            Log.Write,
            ReadProcessAudioStatus);
        IReadOnlyList<ProcessAudioTarget> targets = BuildProcessAudioTargets(
            RoutingConfig, _activeGameExecutable, ProcessAudioAvailability);
        if (UsesSeparateGameAudio(RoutingConfig))
        {
            // Use the same independent root for inclusion and exclusion. Multiple
            // same-name instances must never duplicate audio between tracks.
            ProcessIdentity? identity = snapshot.SelectIndependentRoots(
                    targets.Select(target => target.Executable))
                .OrderBy(node => node.Identity.CreationTime)
                .ThenBy(node => node.Identity.ProcessId)
                .Select(node => (ProcessIdentity?)node.Identity)
                .FirstOrDefault();
            ReconcileSeparateSystemAudio(identity);
            targets = identity is null ? [] : targets.Select(target => target with { Identity = identity }).ToArray();
        }
        ProcessAudioReconcileResult result = _processAudioReconciler.Reconcile(snapshot, targets);
        if (IsAdvancedAudioRouting && RoutingConfig.CaptureSystemAudio)
        {
            ProcessNode[] roots = snapshot.SelectIndependentRoots(targets.Select(target => target.Executable))
                .OrderBy(node => node.Identity.CreationTime).ThenBy(node => node.Identity.ProcessId).ToArray();
            ReconcileSeparateSystemAudio(roots.FirstOrDefault()?.Identity);
            // Windows excludes one tree per client. Subtract independent selected trees
            // beyond the first from the timestamped OBS mixer, before encoding.
            _advancedSystemReconciler ??= new ProcessAudioReconciler(
                (identity, track) => CreateProcessAudioSource(identity, track, false, invert: true),
                DestroyProcessAudioSource, Log.Write, ReadProcessAudioStatus);
            ProcessAudioReconcileResult system = _advancedSystemReconciler.Reconcile(snapshot,
                roots.Skip(1).Select(root => new ProcessAudioTarget(
                    root.Executable, _config.AdvancedSystemAudioTrack) { Identity = root.Identity }));
            _advancedSystemReady = system.FailedSources == 0 &&
                system.DesiredSources == system.ActiveSources &&
                ReadProcessAudioStatus(_separateSystemSource).State == ProcessAudioSourceState.Capturing &&
                _advancedSystemSources.All(source =>
                    ReadProcessAudioStatus(source).State == ProcessAudioSourceState.Capturing);
            ApplyAudioLevels();
            result = result with
            {
                DesiredSources = result.DesiredSources + system.DesiredSources,
                ActiveSources = result.ActiveSources + system.ActiveSources,
                CreatedSources = result.CreatedSources + system.CreatedSources,
                DestroyedSources = result.DestroyedSources + system.DestroyedSources,
                FailedSources = result.FailedSources + system.FailedSources,
                RuntimeFailedSources = result.RuntimeFailedSources + system.RuntimeFailedSources,
                RecoveredSources = result.RecoveredSources + system.RecoveredSources,
                LastErrorCode = system.LastErrorCode != 0 ? system.LastErrorCode : result.LastErrorCode,
            };
        }
        if (_separateSystemSource != 0)
        {
            ProcessAudioSourceStatus status = ReadProcessAudioStatus(_separateSystemSource);
            bool failed = status.State is ProcessAudioSourceState.ActivationFailed or ProcessAudioSourceState.CaptureFailed;
            result = result with
            {
                DesiredSources = result.DesiredSources + 1,
                ActiveSources = result.ActiveSources + 1,
                RuntimeFailedSources = result.RuntimeFailedSources + (failed ? 1 : 0),
                LastErrorCode = failed ? status.ErrorCode : result.LastErrorCode,
            };
        }
        return result;
    }

    private void ReconcileSeparateSystemAudio(ProcessIdentity? gameIdentity)
    {
        using var current = System.Diagnostics.Process.GetCurrentProcess();
        ProcessIdentity identity = gameIdentity ?? new ProcessIdentity(
            checked((uint)current.Id), current.StartTime.ToFileTimeUtc());
        if (_separateSystemSource != 0 && _separateSystemIdentity == identity &&
            ReadProcessAudioStatus(_separateSystemSource).State is not
                (ProcessAudioSourceState.TargetExited or ProcessAudioSourceState.Stopped))
            return;
        if (_separateSystemSource != 0)
        {
            DestroyProcessAudioSource(_separateSystemSource);
            _separateSystemSource = 0;
        }
        _separateSystemIdentity = null;
        if (IsAdvancedAudioRouting)
            _advancedSystemReady = false;
        _separateSystemSource = CreateProcessAudioSource(identity,
            IsAdvancedAudioRouting ? _config.AdvancedSystemAudioTrack : 1, excludeTarget: true);
        if (_separateSystemSource == 0)
            throw new InvalidOperationException("Could not create separate system audio capture.");
        _separateSystemIdentity = identity;
    }

    private nint CreateProcessAudioSource(ProcessIdentity identity, int track) =>
        CreateProcessAudioSource(identity, track, excludeTarget: false);

    private nint CreateProcessAudioSource(ProcessIdentity identity, int track, bool excludeTarget, bool invert = false)
    {
        nint settings = ObsNative.obs_data_create();
        try
        {
            ObsNative.obs_data_set_int(settings, "target_pid", identity.ProcessId);
            ObsNative.obs_data_set_bool(settings, "exclude_target", excludeTarget);
            ObsNative.obs_data_set_bool(settings, "invert_samples", invert);
            ObsNative.obs_data_set_int(
                settings,
                "target_creation_time",
                identity.CreationTime);
            nint source = ObsNative.obs_source_create(
                "shadowless_process_audio_capture",
                $"Shadowless Process Audio {++_processAudioSourceNumber}",
                settings,
                0);
            if (source == 0)
                return 0;
            if (!TryReadProcessAudioStatus(source, out _))
            {
                ObsNative.obs_source_remove(source);
                ObsNative.obs_source_release(source);
                return 0;
            }

            ObsNative.obs_source_set_audio_mixers(source, MixerBit(track));
            if (UsesDetectedGameAudio(RoutingConfig, ProcessAudioAvailability) || excludeTarget || invert)
            {
                ObsNative.obs_source_set_volume(
                    source,
                    IsAdvancedAudioRouting && !_advancedSystemReady ? 0 : SystemAudioGain);
            }
            nint sceneItem = ObsNative.obs_scene_add(_processAudioScene, source);
            if (sceneItem == 0)
            {
                ObsNative.obs_source_remove(source);
                ObsNative.obs_source_release(source);
                return 0;
            }
            _processAudioSceneItems.Add(source, sceneItem);
            if (invert)
                _advancedSystemSources.Add(source);
            return source;
        }
        finally
        {
            ObsNative.obs_data_release(settings);
        }
    }

    private void DestroyProcessAudioSource(nint source)
    {
        _advancedSystemSources.Remove(source);
        if (_processAudioSceneItems.Remove(source, out nint sceneItem))
            ObsNative.obs_sceneitem_remove(sceneItem);
        ObsNative.obs_source_remove(source);
        ObsNative.obs_source_release(source);
    }

    private static ProcessAudioSourceStatus ReadProcessAudioStatus(nint source)
    {
        if (!TryReadProcessAudioStatus(source, out ProcessAudioSourceStatus status))
        {
            throw new InvalidOperationException(
                "Could not read process audio source status.");
        }
        return status;
    }

    private nint CreateStretchedGameOutput(nint gameSource)
    {
        // Internal scenes must not be retained by the main OBS canvas during shutdown.
        _gameVideoScene = ObsNative.obs_scene_create_private(
            "Shadowless Stretched Game Capture");
        if (_gameVideoScene == 0)
        {
            throw new InvalidOperationException(
                Localization.Text("L.Engine.VideoSourceFailed"));
        }

        nint sceneItem = ObsNative.obs_scene_add(
            _gameVideoScene,
            gameSource);
        if (sceneItem == 0)
        {
            throw new InvalidOperationException(
                Localization.Text("L.Engine.VideoSourceFailed"));
        }

        ObsNative.obs_sceneitem_set_bounds_type(
            sceneItem,
            ObsNative.BoundsType.Stretch);
        var bounds = new ObsNative.Vec2
        {
            X = _baseWidth,
            Y = _baseHeight,
        };
        ObsNative.obs_sceneitem_set_bounds(sceneItem, ref bounds);
        return ObsNative.obs_scene_get_source(_gameVideoScene);
    }

    private static bool TryReadProcessAudioStatus(
        nint source,
        out ProcessAudioSourceStatus status)
    {
        status = default;
        nint handler = ObsNative.obs_source_get_proc_handler(source);
        if (handler == 0)
            return false;

        const int stackSize = 256;
        nint stack = Marshal.AllocHGlobal(stackSize);
        try
        {
            for (int offset = 0; offset < stackSize; offset += sizeof(long))
                Marshal.WriteInt64(stack, offset, 0);
            var callData = new ObsNative.CallData
            {
                Stack = stack,
                Size = (nuint)nint.Size,
                Capacity = stackSize,
                Fixed = true,
            };
            if (!ObsNative.proc_handler_call(handler, "get_status", ref callData) ||
                !ObsNative.calldata_get_data(
                    ref callData,
                    "state",
                    out long state,
                    sizeof(long)) ||
                !ObsNative.calldata_get_data(
                    ref callData,
                    "error_code",
                    out long errorCode,
                    sizeof(long)) ||
                !Enum.IsDefined((ProcessAudioSourceState)state))
            {
                return false;
            }
            status = new ProcessAudioSourceStatus(
                (ProcessAudioSourceState)state,
                errorCode);
            return true;
        }
        finally
        {
            Marshal.FreeHGlobal(stack);
        }
    }

    private void CreateEncoders()
    {
        EncoderLoadProfile loadProfile = SelectLoadProfile();
        foreach (CodecCapability candidate in Capabilities.Candidates(_config.Codec))
        {
            nint settings = ObsNative.obs_data_create();
            try
            {
                ConfigureEncoderSettings(settings, candidate, loadProfile);
                _videoEncoder = ObsNative.obs_video_encoder_create(
                    candidate.EncoderId,
                    $"Shadowless {candidate.EncoderId}",
                    settings,
                    0);
                if (_videoEncoder == 0)
                {
                    Log.Write(
                        $"Encoder {candidate.EncoderId} rejected profile " +
                        $"{loadProfile}; trying the next candidate.");
                    continue;
                }

                ActiveEncoder = candidate.EncoderId;
                ActiveEncoderDisplayName = candidate.FamilyDisplayName;
                ActiveCodec = _config.Codec.ToLowerInvariant();
                break;
            }
            finally
            {
                ObsNative.obs_data_release(settings);
            }
        }

        if (_videoEncoder == 0)
        {
            throw new InvalidOperationException(
                Localization.Format(
                    "L.Engine.EncoderFailed",
                    _config.Codec.ToUpperInvariant()));
        }
        ObsNative.obs_encoder_set_video(_videoEncoder, ObsNative.obs_get_video());

        int audioTrackCount = AudioTrackCount();
        string audioEncoderId = string.Equals(
            _config.AudioCodec,
            "opus",
            StringComparison.OrdinalIgnoreCase)
            ? "ffmpeg_opus"
            : "ffmpeg_aac";
        for (int index = 0; index < audioTrackCount; index++)
        {
            nint audioSettings = ObsNative.obs_data_create();
            try
            {
                ObsNative.obs_data_set_int(
                    audioSettings,
                    "bitrate",
                    _config.AudioBitrateKbps);
                string encoderName = BuildAudioTrackName(RoutingConfig, index + 1);
                nint encoder = ObsNative.obs_audio_encoder_create(
                    audioEncoderId,
                    encoderName,
                    audioSettings,
                    (nuint)index,
                    0);
                if (encoder == 0)
                {
                    throw new InvalidOperationException(
                        Localization.Format(
                            "L.Engine.AudioEncoderFailed",
                            _config.AudioCodec.ToUpperInvariant()));
                }
                ObsNative.obs_encoder_set_audio(encoder, ObsNative.obs_get_audio());
                _audioEncoders.Add(encoder);
            }
            finally
            {
                ObsNative.obs_data_release(audioSettings);
            }
        }
    }

    private void ConfigureEncoderSettings(
        nint settings,
        CodecCapability encoder,
        EncoderLoadProfile loadProfile)
    {
        int bitrateMbps = _config.BitrateMbps > 0
            ? _config.BitrateMbps
            : AutomaticBitrateMbps(loadProfile, _config.Codec);
        if (encoder.Family == "qsv")
            bitrateMbps = Math.Min(bitrateMbps, 65);
        ActiveBitrateMbps = bitrateMbps;

        ObsNative.obs_data_set_int(settings, "bitrate", bitrateMbps * 1000L);
        ObsNative.obs_data_set_int(
            settings,
            "keyint_sec",
            _config.MaxReplaySizeMb > 0 ? 1 : 2);
        ObsNative.obs_data_set_string(settings, "rate_control", "CBR");

        switch (encoder.Family)
        {
            case "nvenc":
                ConfigureNvenc(settings, loadProfile, encoder.Codec);
                break;
            case "amf":
                ConfigureAmf(settings, loadProfile);
                break;
            case "qsv":
                ConfigureQsv(settings, loadProfile);
                break;
        }

        string profile = _config.Codec.Equals(
            "h264",
            StringComparison.OrdinalIgnoreCase)
            ? "high"
            : "main";
        ObsNative.obs_data_set_string(settings, "profile", profile);
    }

    private static void ConfigureNvenc(
        nint settings,
        EncoderLoadProfile loadProfile,
        string codec)
    {
        ObsNative.obs_data_set_string(
            settings,
            "preset",
            loadProfile switch
            {
                EncoderLoadProfile.Standard => "p4",
                EncoderLoadProfile.High => "p3",
                _ => "p2",
            });
        ObsNative.obs_data_set_string(
            settings,
            "tune",
            loadProfile == EncoderLoadProfile.Standard ? "hq" : "ll");
        ObsNative.obs_data_set_string(settings, "multipass", "disabled");
        ObsNative.obs_data_set_bool(settings, "lookahead", false);
        // AQ uses CUDA cores that should remain available to the game.
        ObsNative.obs_data_set_bool(settings, "adaptive_quantization", false);
        ObsNative.obs_data_set_int(
            settings,
            "bf",
            RecommendedNvencBFrames(
                codec,
                loadProfile == EncoderLoadProfile.Standard));
    }

    internal static int RecommendedNvencBFrames(string codec, bool standardLoad) =>
        standardLoad &&
        !codec.Equals("hevc", StringComparison.OrdinalIgnoreCase)
            ? 2
            : 0;

    private static void ConfigureAmf(
        nint settings,
        EncoderLoadProfile loadProfile)
    {
        ObsNative.obs_data_set_string(
            settings,
            "preset",
            loadProfile switch
            {
                EncoderLoadProfile.Standard => "quality",
                EncoderLoadProfile.High => "balanced",
                _ => "speed",
            });
        ObsNative.obs_data_set_bool(settings, "pre_analysis", false);
        ObsNative.obs_data_set_int(
            settings,
            "bf",
            loadProfile == EncoderLoadProfile.Standard ? 2 : 0);
    }

    private static void ConfigureQsv(
        nint settings,
        EncoderLoadProfile loadProfile)
    {
        ObsNative.obs_data_set_string(
            settings,
            "target_usage",
            loadProfile switch
            {
                EncoderLoadProfile.Standard => "TU4",
                EncoderLoadProfile.High => "TU6",
                _ => "TU7",
            });
        ObsNative.obs_data_set_string(
            settings,
            "latency",
            loadProfile == EncoderLoadProfile.Standard ? "low" : "ultra-low");
        ObsNative.obs_data_set_int(
            settings,
            "bframes",
            loadProfile == EncoderLoadProfile.Standard ? 2 : 0);
    }

    private EncoderLoadProfile SelectLoadProfile()
    {
        ulong pixelsPerSecond =
            (ulong)_outputWidth * _outputHeight * (uint)_config.FrameRate;
        if (_config.FrameRate >= 240 || pixelsPerSecond > 600_000_000)
            return EncoderLoadProfile.Extreme;
        if (_config.FrameRate >= 120 || pixelsPerSecond > 220_000_000)
            return EncoderLoadProfile.High;
        return EncoderLoadProfile.Standard;
    }

    private static int AutomaticBitrateMbps(
        EncoderLoadProfile loadProfile,
        string codec) =>
        (loadProfile, codec.ToLowerInvariant()) switch
        {
            (EncoderLoadProfile.Standard, "av1") => 15,
            (EncoderLoadProfile.Standard, "hevc") => 18,
            (EncoderLoadProfile.Standard, _) => 25,
            (EncoderLoadProfile.High, "av1") => 35,
            (EncoderLoadProfile.High, "hevc") => 45,
            (EncoderLoadProfile.High, _) => 55,
            (EncoderLoadProfile.Extreme, "av1") => 50,
            (EncoderLoadProfile.Extreme, "hevc") => 65,
            _ => 80,
        };

    private enum EncoderLoadProfile
    {
        Standard,
        High,
        Extreme,
    }

    private void ResumeOrStartGameReplayBuffer()
    {
        if (IsContinuousRecording || !IsReplayBufferEnabled)
            return;
        if (_output == 0)
            throw new InvalidOperationException(
                Localization.Text("L.Engine.BufferUnavailable"));

        if (ObsNative.obs_output_active(_output))
        {
            if (_gameOutputPaused)
            {
                if (!ObsNative.obs_output_pause(_output, false))
                    throw new InvalidOperationException(
                        Localization.Text("L.Engine.BufferStartFailed"));
                _gameOutputPaused = false;
                _previousFrameCheckUtc = default;
                Log.Write("Game Capture found; Replay Buffer resumed.");
            }
            return;
        }

        ResetObsVideo(_config.FrameRate);
        if (!ObsNative.obs_output_start(_output))
        {
            string error = PtrToString(ObsNative.obs_output_get_last_error(_output));
            throw new InvalidOperationException(
                string.IsNullOrWhiteSpace(error)
                    ? Localization.Text("L.Engine.BufferStartFailed")
                    : error);
        }

        _gameOutputPaused = false;
        _replayWindowStartedUtc = DateTime.UtcNow;
        _previousFrameCheckUtc = default;
        Log.Write("Game Capture found; Replay Buffer started.");
    }

    private void SuspendOrReleaseGameReplayBuffer()
    {
        if (IsContinuousRecording || !IsReplayBufferEnabled)
            return;
        if (_output == 0 || !ObsNative.obs_output_active(_output))
        {
            _gameHookLostUtc = default;
            _gameOutputPaused = false;
            return;
        }

        DateTime now = DateTime.UtcNow;
        if (_gameHookLostUtc == default)
            _gameHookLostUtc = now;

        if (!_gameOutputPaused)
        {
            if (ObsNative.obs_output_can_pause(_output) &&
                ObsNative.obs_output_pause(_output, true))
            {
                _gameOutputPaused = true;
                Log.Write(
                    "Game Capture lost; Replay Buffer paused for recovery grace.");
            }
            else
            {
                Log.Write(
                    "Game Capture lost; Replay Buffer pause unavailable.");
            }
        }

        if (now - _gameHookLostUtc <
            TimeSpan.FromSeconds(GameCaptureIdleReleaseSeconds))
        {
            return;
        }

        StopGameReplayBufferForIdle();
    }

    private void StopGameReplayBufferForIdle()
    {
        if (_output == 0 || !ObsNative.obs_output_active(_output))
            return;

        _idleOutputTransition = true;
        try
        {
            ObsNative.obs_output_stop(_output);
            for (int attempt = 0;
                 attempt < 20 && ObsNative.obs_output_active(_output);
                 attempt++)
            {
                Thread.Sleep(25);
            }
            if (ObsNative.obs_output_active(_output))
            {
                ObsNative.obs_output_force_stop(_output);
                for (int attempt = 0;
                     attempt < 20 && ObsNative.obs_output_active(_output);
                     attempt++)
                {
                    Thread.Sleep(25);
                }
            }
        }
        finally
        {
            _idleOutputTransition = false;
            _gameOutputPaused = false;
            _gameHookLostUtc = default;
            _replayWindowStartedUtc = default;
        }

        if (ObsNative.obs_output_active(_output))
            throw new InvalidOperationException(
                Localization.Text("L.Engine.BufferUnexpectedStop"));

        ResetObsVideo(GameCaptureIdleFrameRate);
        if (!ShouldWakeGameCapture(CaptureInterop.ForegroundApplication()))
            SetGameCaptureDetectorShowing(false);
        Log.Write("Game Capture idle; Replay Buffer released.");
    }

    private void SetGameCaptureDetectorShowing(bool showing)
    {
        if (_gameVideoSource == 0 || _gameCaptureDetectorShowing == showing)
            return;

        if (showing)
        {
            ObsNative.obs_source_inc_showing(_gameVideoSource);
            _gameCaptureDetectorActivatedUtc = DateTime.UtcNow;
        }
        else
        {
            ObsNative.obs_source_dec_showing(_gameVideoSource);
            _gameCaptureDetectorActivatedUtc = default;
        }

        _gameCaptureDetectorShowing = showing;
    }

    private void CreateOutput()
    {
        if (IsReplayBufferEnabled)
            CreateReplayBuffer();
        if (IsContinuousRecording)
            CreateRecordingOutput();
    }

    public void StartRecording()
    {
        if (_disposing || !_started)
            throw new InvalidOperationException(Localization.Text("L.Engine.BufferStopped"));
        if (IsContinuousRecording)
            return;
        // A game-only replay buffer may be sleeping while no game is hooked.
        if (_gameOutputPaused)
        {
            if (!ObsNative.obs_output_pause(_output, false))
                throw new InvalidOperationException(Localization.Text("L.Capture.PauseFailed"));
            _gameOutputPaused = false;
        }
        if (IsGameCapture && !ObsNative.obs_encoder_active(_videoEncoder))
            ResetObsVideo(_config.FrameRate);
        IsContinuousRecording = true;
        RecordingStopError = "";
        try
        {
            CreateRecordingOutput();
            if (IsReplayBufferEnabled && !ObsNative.obs_output_active(_output))
            {
                if (!ObsNative.obs_output_start(_output))
                    throw new InvalidOperationException(Localization.Text("L.Engine.BufferStartFailed"));
                _replayWindowStartedUtc = DateTime.UtcNow;
            }
        }
        catch
        {
            StopRecording();
            throw;
        }
    }

    public void StopRecording()
    {
        if (IsRecordingPaused)
            SetRecordingPaused(false);
        if (_recordingOutputSignals != 0)
        {
            ObsNative.signal_handler_disconnect(_recordingOutputSignals, "stop", _recordingStoppedCallback, 0);
            _recordingOutputSignals = 0;
        }
        string error = StopAndReleaseOutput(ref _recordingOutput, "recording");
        IsContinuousRecording = false;
        _recordingPaused = false;
        _recordingPauseStartedUtc = default;
        if (!string.IsNullOrWhiteSpace(error))
            RecordingStopError = error;
        if (!string.IsNullOrWhiteSpace(RecordingStopError))
            throw new IOException(RecordingStopError);
    }

    public void SetReplayBufferEnabled(bool enabled)
    {
        if (_disposing || !_started)
            throw new InvalidOperationException(Localization.Text("L.Engine.BufferStopped"));
        if (enabled == IsReplayBufferEnabled)
            return;
        if (IsRecordingPaused)
            throw new InvalidOperationException(Localization.Text("L.Capture.PausedHint"));
        if (enabled)
        {
            try
            {
                CreateReplayBuffer();
                IsReplayBufferEnabled = true;
            }
            catch
            {
                ReleaseReplayBuffer();
                throw;
            }
        }
        else
        {
            string error = ReleaseReplayBuffer();
            if (!string.IsNullOrWhiteSpace(error))
                throw new IOException(error);
        }
    }

    private string ReleaseReplayBuffer()
    {
        if (_outputSignals != 0)
        {
            ObsNative.signal_handler_disconnect(_outputSignals, "saved", _savedCallback, 0);
            ObsNative.signal_handler_disconnect(_outputSignals, "stop", _stoppedCallback, 0);
            _outputSignals = 0;
        }
        string error = StopAndReleaseOutput(ref _output, "replay");
        IsReplayBufferEnabled = false;
        _replayWindowStartedUtc = default;
        _gameOutputPaused = false;
        return error;
    }

    public void SetRecordingPaused(bool paused)
    {
        if (_disposing || !IsContinuousRecording || !IsActive || _recordingOutput == 0)
            throw new InvalidOperationException(Localization.Text("L.Engine.BufferStopped"));
        if (IsRecordingPaused == paused)
            return;
        // OBS pauses the shared encoders once; pausing both outputs would double-apply it.
        if (!ObsNative.obs_output_can_pause(_recordingOutput) ||
            !ObsNative.obs_output_pause(_recordingOutput, paused))
            throw new InvalidOperationException(Localization.Text("L.Capture.PauseFailed"));

        DateTime now = DateTime.UtcNow;
        if (paused)
            _recordingPauseStartedUtc = now;
        else
        {
            if (_recordingPauseStartedUtc != default && _replayWindowStartedUtc != default)
                _replayWindowStartedUtc += now - _recordingPauseStartedUtc;
            _recordingPauseStartedUtc = default;
        }
        _recordingPaused = paused;
        _previousFrameCheckUtc = default;
        Log.Write(paused ? "Continuous recording and replay capture paused." : "Continuous recording and replay capture resumed.");
    }

    private void CreateRecordingOutput()
    {
        string captureDirectory = _config.OutputDirectory;
        Directory.CreateDirectory(captureDirectory);
        bool opus = string.Equals(
            _config.AudioCodec,
            "opus",
            StringComparison.OrdinalIgnoreCase);
        string extension = opus ? "mkv" : "mp4";
        RecordingPath = Path.Combine(
            captureDirectory,
            $"Recording_{DateTime.Now:yyyy-MM-dd_HH-mm-ss-fff}.{extension}");

        nint settings = ObsNative.obs_data_create();
        try
        {
            ObsNative.obs_data_set_string(settings, "path", RecordingPath);
            if (!opus)
            {
                ObsNative.obs_data_set_string(
                    settings,
                    "muxer_settings",
                    "movflags=frag_keyframe+empty_moov+delay_moov");
            }
            _recordingOutput = ObsNative.obs_output_create(
                "ffmpeg_muxer",
                "Shadowless Recording",
                settings,
                0);
        }
        finally
        {
            ObsNative.obs_data_release(settings);
        }

        if (_recordingOutput == 0)
            throw new InvalidOperationException(
                Localization.Text("L.Engine.BufferUnavailable"));

        ConfigureOutputEncodersAndSignals(_recordingOutput, replay: false);
        if (!ObsNative.obs_output_start(_recordingOutput))
        {
            string error = PtrToString(
                ObsNative.obs_output_get_last_error(_recordingOutput));
            throw new InvalidOperationException(
                string.IsNullOrWhiteSpace(error)
                    ? Localization.Text("L.Engine.BufferStartFailed")
                    : error);
        }
        Log.Write($"Continuous recording started: {RecordingPath}");
    }

    private void CreateReplayBuffer()
    {
        // Game target is discovered at runtime. Save to root first, then move
        // completed file into game folder without copying across volumes.
        string captureDirectory = _config.OutputDirectory;
        Directory.CreateDirectory(captureDirectory);
        bool opus = string.Equals(
            _config.AudioCodec,
            "opus",
            StringComparison.OrdinalIgnoreCase);
        nint settings = ObsNative.obs_data_create();
        try
        {
            ObsNative.obs_data_set_int(
                settings,
                "max_time_sec",
                _config.BufferSeconds);
            ObsNative.obs_data_set_int(
                settings,
                "max_size_mb",
                Math.Max(0, _config.MaxReplaySizeMb));
            ObsNative.obs_data_set_string(settings, "directory", captureDirectory);
            ObsNative.obs_data_set_string(
                settings,
                "format",
                "Replay_%CCYY-%MM-%DD_%hh-%mm-%ss");
            ObsNative.obs_data_set_string(settings, "extension", opus ? "mkv" : "mp4");
            ObsNative.obs_data_set_bool(settings, "allow_spaces", false);
            if (!opus)
            {
                // Replay files are finite snapshots; finalize a seekable MP4 for Windows players.
                ObsNative.obs_data_set_string(
                    settings,
                    "muxer_settings",
                    "movflags=+faststart");
            }

            _output = ObsNative.obs_output_create(
                "replay_buffer",
                "Shadowless Replay Buffer",
                settings,
                0);
        }
        finally
        {
            ObsNative.obs_data_release(settings);
        }

        if (_output == 0)
            throw new InvalidOperationException(
                Localization.Text("L.Engine.BufferUnavailable"));

        ConfigureOutputEncodersAndSignals(_output, replay: true);

        if (IsGameCapture && !IsContinuousRecording)
        {
            _replayWindowStartedUtc = default;
            Log.Write(
                "Game Capture idle; hook detector active, Replay Buffer sleeping.");
            return;
        }

        if (!ObsNative.obs_output_start(_output))
        {
            string error = PtrToString(ObsNative.obs_output_get_last_error(_output));
            throw new InvalidOperationException(
                string.IsNullOrWhiteSpace(error)
                    ? Localization.Text("L.Engine.BufferStartFailed")
                    : error);
        }
        _replayWindowStartedUtc = DateTime.UtcNow;
    }

    private void ConfigureOutputEncodersAndSignals(nint output, bool replay)
    {
        ObsNative.obs_output_set_video_encoder(output, _videoEncoder);
        for (int index = 0; index < _audioEncoders.Count; index++)
            ObsNative.obs_output_set_audio_encoder(output, _audioEncoders[index], (nuint)index);

        nint signals = ObsNative.obs_output_get_signal_handler(output);
        if (replay)
        {
            _outputSignals = signals;
            ObsNative.signal_handler_connect(signals, "saved", _savedCallback, 0);
        }
        else
            _recordingOutputSignals = signals;
        ObsNative.signal_handler_connect(signals, "stop", replay ? _stoppedCallback : _recordingStoppedCallback, 0);
    }

    private int AudioTrackCount()
        => AudioTrackCount(RoutingConfig);

    internal static uint MixerBit(int track)
    {
        if (track is not (>= 1 and <= 6))
            throw new ArgumentOutOfRangeException(nameof(track));
        return 1u << (track - 1);
    }

    internal static int AudioTrackCount(Config config)
    {
        ArgumentNullException.ThrowIfNull(config);
        if (string.Equals(
                config.AudioRoutingMode,
                "advanced",
                StringComparison.OrdinalIgnoreCase))
        {
            int highest = config.ProcessAudioRoutes.Where(route => route.Enabled)
                .Select(route => route.Track).DefaultIfEmpty(1).Max();
            if (config.CaptureMicrophone)
                highest = Math.Max(highest, config.AdvancedMicrophoneTrack);
            if (config.CaptureSystemAudio)
            {
                if (config.AdvancedSystemAudioTrack == 0)
                    throw new InvalidOperationException(Localization.Text("L.Error.AdvancedSystemTrackFull"));
                highest = Math.Max(highest, config.AdvancedSystemAudioTrack);
            }
            return highest;
        }

        int enabled = (config.CaptureSystemAudio ? 1 : 0) +
                      (config.CaptureMicrophone ? 1 : 0);
        if (enabled == 0)
            return 1;
        if (UsesSeparateGameAudio(config))
            return config.CaptureMicrophone ? 3 : 2;
        return 1;
    }

    internal static bool UsesSeparateGameAudio(Config config) =>
        config.SeparateAudioTracks && config.CaptureSystemAudio &&
        !string.Equals(config.AudioRoutingMode, "advanced", StringComparison.OrdinalIgnoreCase);

    internal static bool UsesDetectedGameAudio(
        Config config,
        AdvancedProcessAudioAvailability processAudioAvailability)
    {
        ArgumentNullException.ThrowIfNull(config);
        return config.CaptureSystemAudio &&
               (UsesSeparateGameAudio(config) || string.Equals(
                   config.CaptureSource,
                   "game",
                   StringComparison.OrdinalIgnoreCase)) &&
               !string.Equals(
                   config.AudioRoutingMode,
                   "advanced",
                   StringComparison.OrdinalIgnoreCase) &&
               processAudioAvailability ==
                   AdvancedProcessAudioAvailability.Available;
    }

    internal static bool ShouldMonitorProcessAudio(
        Config config,
        AdvancedProcessAudioAvailability processAudioAvailability)
    {
        ArgumentNullException.ThrowIfNull(config);
        return (string.Equals(
                    config.AudioRoutingMode,
                    "advanced",
                    StringComparison.OrdinalIgnoreCase) &&
                (config.CaptureSystemAudio || config.ProcessAudioRoutes.Any(route => route.Enabled))) ||
               UsesDetectedGameAudio(config, processAudioAvailability);
    }

    internal static IReadOnlyList<ProcessAudioTarget> BuildProcessAudioTargets(
        Config config,
        string activeGameExecutable,
        AdvancedProcessAudioAvailability processAudioAvailability)
    {
        ArgumentNullException.ThrowIfNull(config);
        if (string.Equals(
                config.AudioRoutingMode,
                "advanced",
                StringComparison.OrdinalIgnoreCase))
        {
            return config.ProcessAudioRoutes
                .Where(route => route.Enabled)
                .Select(route => new ProcessAudioTarget(
                    route.Executable,
                    route.Track))
                .ToArray();
        }

        if (!UsesDetectedGameAudio(config, processAudioAvailability))
            return [];

        string executable = Config.NormalizeExecutableName(activeGameExecutable);
        return executable.Length == 0
            ? []
            : [new ProcessAudioTarget(executable, UsesSeparateGameAudio(config) ? 2 : 1)];
    }

    internal static string BuildAudioTrackName(Config config, int track)
    {
        ArgumentNullException.ThrowIfNull(config);
        if (track is not (>= 1 and <= 6))
            throw new ArgumentOutOfRangeException(nameof(track));

        if (string.Equals(
                config.AudioRoutingMode,
                "advanced",
                StringComparison.OrdinalIgnoreCase))
        {
            string[] applications = config.ProcessAudioRoutes
                .Where(route => route.Enabled && route.Track == track)
                .Select(route => Path.GetFileNameWithoutExtension(route.Executable))
                .Where(name => !string.IsNullOrWhiteSpace(name))
                .Distinct(StringComparer.OrdinalIgnoreCase)
                .OrderBy(name => name, StringComparer.OrdinalIgnoreCase)
                .ToArray();
            var sources = new List<string>(applications);
            if (config.CaptureSystemAudio && config.AdvancedSystemAudioTrack == track)
                sources.Add("System");
            if (config.CaptureMicrophone &&
                config.AdvancedMicrophoneTrack == track)
            {
                sources.Add("Microphone");
            }

            string suffix = sources.Count == 0
                ? ""
                : $" - {string.Join(" + ", sources)}";
            string name = $"Track {track}{suffix}";
            return name.Length <= 96 ? name : name[..96];
        }

        if (UsesSeparateGameAudio(config))
        {
            return track switch { 1 => "System", 2 => "Game", _ => "Microphone" };
        }
        if (config.CaptureSystemAudio && !config.CaptureMicrophone)
            return "System / Game";
        if (config.CaptureMicrophone && !config.CaptureSystemAudio)
            return "Microphone";
        return "Mixed audio";
    }

    internal static AdvancedProcessAudioAvailability DetectProcessAudioAvailability(
        Version windowsVersion,
        bool sourceRegistered)
    {
        ArgumentNullException.ThrowIfNull(windowsVersion);
        if (windowsVersion.Major < 10 ||
            windowsVersion.Major == 10 && windowsVersion.Build < ProcessLoopbackMinimumBuild)
        {
            return AdvancedProcessAudioAvailability.UnsupportedWindowsVersion;
        }
        return sourceRegistered
            ? AdvancedProcessAudioAvailability.Available
            : AdvancedProcessAudioAvailability.SourceUnavailable;
    }

    // Returns the config the engine should capture with. Never mutates `config`;
    // the saved preference survives so it works again on a capable system.
    internal static Config ResolveAudioRoutingConfig(
        Config config,
        AdvancedProcessAudioAvailability processAudioAvailability,
        out bool fellBackToMixedAudio)
    {
        ArgumentNullException.ThrowIfNull(config);
        fellBackToMixedAudio = !IsAudioRoutingAvailable(config, processAudioAvailability);
        return fellBackToMixedAudio ? config.WithMixedAudio() : config;
    }

    internal static Config ResolveSystemTrack(Config config, out bool systemDropped)
    {
        ArgumentNullException.ThrowIfNull(config);
        systemDropped = string.Equals(config.AudioRoutingMode, "advanced", StringComparison.OrdinalIgnoreCase) &&
                        config.CaptureSystemAudio && config.AdvancedSystemAudioTrack == 0;
        return systemDropped ? config.WithoutSystemAudio() : config;
    }

    internal static bool IsAudioRoutingAvailable(
        Config config,
        AdvancedProcessAudioAvailability processAudioAvailability)
    {
        ArgumentNullException.ThrowIfNull(config);
        return (!UsesSeparateGameAudio(config) && !string.Equals(
                   config.AudioRoutingMode,
                   "advanced",
                   StringComparison.OrdinalIgnoreCase)) ||
               processAudioAvailability == AdvancedProcessAudioAvailability.Available;
    }

    private bool IsAdvancedAudioRouting => string.Equals(
        RoutingConfig.AudioRoutingMode,
        "advanced",
        StringComparison.OrdinalIgnoreCase);

    private static bool HasInputType(string expected)
    {
        for (nuint index = 0;
             ObsNative.obs_enum_input_types(index, out nint id);
             index++)
        {
            if (string.Equals(PtrToString(id), expected, StringComparison.Ordinal))
                return true;
        }
        return false;
    }

    private void OnReplaySaved(nint _, nint __)
    {
        string path = ReadStringProcedure(
            ObsNative.obs_output_get_proc_handler(_output),
            "get_last_replay",
            "path");
        lock (_saveGate)
        {
            TaskCompletionSource<string>? completion = _pendingSave;
            _pendingSave = null;
            if (string.IsNullOrWhiteSpace(path))
                completion?.TrySetException(
                    new IOException(
                        Localization.Text("L.Engine.SavedPathMissing")));
            else
                completion?.TrySetResult(Path.GetFullPath(path));
        }
    }

    private void OnOutputStopped(nint _, nint __)
    {
        if (_disposing || _resettingReplayWindow || _idleOutputTransition)
            return;
        string error = PtrToString(ObsNative.obs_output_get_last_error(_output));
        Faulted?.Invoke(
            string.IsNullOrWhiteSpace(error)
                ? Localization.Text("L.Engine.BufferUnexpectedStop")
                : Localization.Format("L.Engine.BufferError", error));
    }

    private void OnRecordingOutputStopped(nint _, nint __)
    {
        if (_disposing)
            return;
        string error = PtrToString(ObsNative.obs_output_get_last_error(_recordingOutput));
        RecordingStopError = string.IsNullOrWhiteSpace(error)
            ? Localization.Text("L.Engine.RecordingUnexpectedStop") : error;
        Faulted?.Invoke(string.IsNullOrWhiteSpace(error)
            ? RecordingStopError
            : Localization.Format("L.Engine.RecordingError", error));
    }

    private static bool ReadBoolProcedure(nint handler, string procedure, string name)
    {
        if (handler == 0)
            return false;

        const int stackSize = 4096;
        nint stack = Marshal.AllocHGlobal(stackSize);
        try
        {
            for (int offset = 0; offset < stackSize; offset += sizeof(long))
                Marshal.WriteInt64(stack, offset, 0);
            var callData = new ObsNative.CallData
            {
                Stack = stack,
                Size = (nuint)nint.Size,
                Capacity = stackSize,
                Fixed = true,
            };
            if (!ObsNative.proc_handler_call(handler, procedure, ref callData) ||
                !ObsNative.calldata_get_data(
                    ref callData,
                    name,
                    out byte value,
                    1))
            {
                return false;
            }
            return value != 0;
        }
        finally
        {
            Marshal.FreeHGlobal(stack);
        }
    }

    private static string ReadStringProcedure(nint handler, string procedure, string name)
    {
        if (handler == 0)
            return "";

        const int stackSize = 4096;
        nint stack = Marshal.AllocHGlobal(stackSize);
        try
        {
            for (int offset = 0; offset < stackSize; offset += sizeof(long))
                Marshal.WriteInt64(stack, offset, 0);
            var callData = new ObsNative.CallData
            {
                Stack = stack,
                Size = (nuint)nint.Size,
                Capacity = stackSize,
                Fixed = true,
            };
            if (!ObsNative.proc_handler_call(handler, procedure, ref callData) ||
                !ObsNative.calldata_get_string(ref callData, name, out nint value))
            {
                return "";
            }
            return PtrToString(value);
        }
        finally
        {
            Marshal.FreeHGlobal(stack);
        }
    }

    private static string ObsVersion() =>
        PtrToString(ObsNative.obs_get_version_string());

    private static string PtrToString(nint value) =>
        value == 0 ? "" : Marshal.PtrToStringUTF8(value) ?? "";

    private static string StopAndReleaseOutput(ref nint output, string name)
    {
        if (output == 0)
            return "";
        bool forcedStop = false;
        if (ObsNative.obs_output_active(output))
        {
            ObsNative.obs_output_stop(output);
            for (int attempt = 0; attempt < 120 && ObsNative.obs_output_active(output); attempt++)
                Thread.Sleep(25);
            if (ObsNative.obs_output_active(output))
            {
                Log.Write($"OBS {name} output stop timed out; forcing stop: {PtrToString(ObsNative.obs_output_get_last_error(output))}");
                forcedStop = true;
                ObsNative.obs_output_force_stop(output);
                for (int attempt = 0; attempt < 40 && ObsNative.obs_output_active(output); attempt++)
                    Thread.Sleep(25);
            }
        }
        string error = PtrToString(ObsNative.obs_output_get_last_error(output));
        if ((forcedStop || ObsNative.obs_output_active(output)) && string.IsNullOrWhiteSpace(error))
            error = Localization.Text(name == "recording"
                ? "L.Engine.RecordingUnexpectedStop" : "L.Engine.BufferUnexpectedStop");
        if (!string.IsNullOrWhiteSpace(error))
            Log.Write($"OBS {name} output shutdown error: {error}");
        ObsNative.obs_output_release(output);
        output = 0;
        return error;
    }

    public void Dispose()
    {
        if (_disposing)
            return;
        _disposing = true;

        lock (_saveGate)
        {
            _pendingSave?.TrySetCanceled();
            _pendingSave = null;
        }

        if (!_obsStarted)
        {
            if (_logBridgeInstalled)
            {
                ObsLogBridge.Remove();
                _logBridgeInstalled = false;
            }
            _started = false;
            lock (ContextGate)
                _contextOwned = false;
            return;
        }

        if (_outputSignals != 0)
        {
            ObsNative.signal_handler_disconnect(
                _outputSignals,
                "saved",
                _savedCallback,
                0);
            ObsNative.signal_handler_disconnect(
                _outputSignals,
                "stop",
                _stoppedCallback,
                0);
            _outputSignals = 0;
        }

        if (_recordingOutputSignals != 0)
        {
            ObsNative.signal_handler_disconnect(_recordingOutputSignals, "stop", _recordingStoppedCallback, 0);
            _recordingOutputSignals = 0;
        }

        // Stop recording first: OBS unpauses shared encoders so its muxer can finalize.
        string stopError = StopAndReleaseOutput(ref _recordingOutput, "recording");
        if (!string.IsNullOrWhiteSpace(stopError))
            RecordingStopError = stopError;
        _recordingPaused = false;
        _recordingPauseStartedUtc = default;
        StopAndReleaseOutput(ref _output, "replay");
        if (_videoEncoder != 0)
        {
            ObsNative.obs_encoder_release(_videoEncoder);
            _videoEncoder = 0;
        }
        foreach (nint encoder in _audioEncoders)
            ObsNative.obs_encoder_release(encoder);
        _audioEncoders.Clear();

        for (uint channel = 0; channel < 6; channel++)
            ObsNative.obs_set_output_source(channel, 0);

        DestroyOverlayPreview();
        DestroyCaptureOverlayScene();

        if (_automaticGameSourceShowing && _gameVideoSource != 0)
        {
            ObsNative.obs_source_dec_showing(_gameVideoSource);
            _automaticGameSourceShowing = false;
        }
        if (_gameCaptureDetectorShowing && _gameVideoSource != 0)
        {
            ObsNative.obs_source_dec_showing(_gameVideoSource);
            _gameCaptureDetectorShowing = false;
        }

        _processAudioReconciler?.Dispose();
        _processAudioReconciler = null;
        _advancedSystemReconciler?.Dispose();
        _advancedSystemReconciler = null;
        _advancedSystemReady = false;
        if (_separateSystemSource != 0)
            DestroyProcessAudioSource(_separateSystemSource);
        _separateSystemSource = 0;
        _separateSystemIdentity = null;
        _processAudioSceneItems.Clear();

        if (_gameVideoScene != 0)
        {
            ObsNative.obs_scene_release(_gameVideoScene);
            _gameVideoScene = 0;
            _gameVideoOutputSource = 0;
        }

        if (_desktopVideoSource != 0)
            ObsNative.obs_source_remove(_desktopVideoSource);
        if (_gameVideoSource != 0)
            ObsNative.obs_source_remove(_gameVideoSource);
        foreach (nint source in _audioSources)
            ObsNative.obs_source_remove(source);

        if (_desktopVideoSource != 0)
        {
            ObsNative.obs_source_release(_desktopVideoSource);
            _desktopVideoSource = 0;
        }
        if (_gameVideoSource != 0)
        {
            ObsNative.obs_source_release(_gameVideoSource);
            _gameVideoSource = 0;
        }
        _videoSource = 0;
        foreach (nint source in _audioSources)
            ObsNative.obs_source_release(source);
        _audioSources.Clear();
        _systemAudioSource = 0;
        _microphoneSource = 0;
        if (_processAudioScene != 0)
        {
            ObsNative.obs_scene_release(_processAudioScene);
            _processAudioScene = 0;
        }

        ObsNative.obs_wait_for_destroy_queue();
        ObsNative.obs_shutdown();
        _obsStarted = false;
        if (_logBridgeInstalled)
        {
            ObsLogBridge.Remove();
            _logBridgeInstalled = false;
        }

        _started = false;
        lock (ContextGate)
            _contextOwned = false;
    }
}

public sealed record ReplaySaveOperation(
    Task<string> Completion,
    ulong InitialMuxBytes,
    string? GameExecutable);
