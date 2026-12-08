namespace Shadowless.EngineHost;

internal interface IEngine : IDisposable
{
    string Name { get; }
    object Capabilities();
    string? SetRunning(bool running);
    void ClientDisconnected();
    EngineError? ReplayStart(Config settings);
    EngineError? ReplaySave(long id);
    EngineError? ReplayStop();
    ReplayStatus Status();
}

internal sealed record EngineError(string Code, string? Detail = null);

internal sealed record ReplayStatus(
    string State = "stopped",
    bool SavePending = false,
    ReplaySaveStatus? Save = null,
    int AvailableSeconds = 0,
    string? Fault = null,
    string? GameExecutable = null,
    string? Codec = null,
    string? AudioFallback = null,
    ReplayAudioPlan? Audio = null);

internal sealed record ReplayAudioTrack(int Number, string Role, string? Executable = null);

internal sealed record ReplayAudioPlan(string Mode, IReadOnlyList<ReplayAudioTrack>? Tracks = null)
{
    internal static ReplayAudioPlan From(Config effective, string? gameExecutable)
    {
        var tracks = new List<ReplayAudioTrack>();
        if (effective.AudioRoutingMode == "advanced")
        {
            tracks.AddRange(effective.ProcessAudioRoutes.Where(route => route.Enabled)
                .Select(route => new ReplayAudioTrack(route.Track, "application", route.Executable)));
            if (effective.CaptureSystemAudio)
                tracks.Add(new(effective.AdvancedSystemAudioTrack, "system"));
            if (effective.CaptureMicrophone)
                tracks.Add(new(effective.AdvancedMicrophoneTrack, "microphone"));
        }
        else if (ObsReplayEngine.UsesSeparateGameAudio(effective))
        {
            tracks.Add(new(1, "system"));
            if (!string.IsNullOrWhiteSpace(gameExecutable))
                tracks.Add(new(2, "application", gameExecutable));
            if (effective.CaptureMicrophone)
                tracks.Add(new(3, "microphone"));
        }
        else
        {
            return new("mixed");
        }
        return new("tracks", tracks);
    }
}

internal sealed record ReplaySaveStatus(
    long Id,
    string State,
    string? GameExecutable = null,
    string? Path = null,
    EngineError? Error = null);

internal sealed class FakeEngine(Version os, bool writeFixtureClips = false) : IEngine
{
    private string _state = "stopped";
    private ReplaySaveStatus? _save;
    private Config? _effective;
    private string? _audioFallback;
    private int _pendingReads;

    private AdvancedProcessAudioAvailability ProcessAudioAvailability =>
        ObsReplayEngine.DetectProcessAudioAvailability(os, sourceRegistered: writeFixtureClips);

    public string Name => "fake";
    public object Capabilities() => OsCapabilities.For(os, processAudioSourcePresent: writeFixtureClips);
    public string? SetRunning(bool running) => "bad-state";
    public void ClientDisconnected() { }

    public EngineError? ReplayStart(Config settings)
    {
        if (_state != "stopped") return new("already-running");
        if (!settings.InstantClipEnabled) return new("replay-disabled");
        _effective = ObsReplayEngine.ResolveAudioRoutingConfig(settings, ProcessAudioAvailability, out bool mixed);
        _effective = ObsReplayEngine.ResolveSystemTrack(_effective, out bool systemDropped);
        _audioFallback = systemDropped ? "NoFreeSystemTrack" : mixed ? ProcessAudioAvailability.ToString() : null;
        _state = settings.CaptureSource == "game" ? "waiting-for-hook" : "active";
        _save = null;
        return null;
    }

    public EngineError? ReplaySave(long id)
    {
        if (_state == "stopped") return new("replay-disabled");
        if (_state == "waiting-for-hook") return new("waiting-for-hook");
        if (_save?.State == "pending") return new("save-pending");
        _save = new ReplaySaveStatus(id, "pending", "fixture.exe");
        // Give the pipe fixtures a deterministic pending observation.
        _pendingReads = 3;
        return null;
    }

    // Completion can be controlled by QA without adding a wire command.
    internal void CompleteSave(string path) => _save = _save! with { State = "completed", Path = path };

    public EngineError? ReplayStop()
    {
        if (_save?.State == "pending")
            _save = _save with { State = "failed", Error = new("replay-stopped") };
        _state = "stopped";
        _effective = null;
        return null;
    }

    public ReplayStatus Status()
    {
        if (writeFixtureClips && _save is { State: "pending" } save && _pendingReads-- == 0)
        {
            try
            {
                string directory = _effective!.OutputDirectory;
                Directory.CreateDirectory(directory);
                string path = Path.Combine(directory, $"fixture-{Guid.NewGuid():N}.mp4");
                File.WriteAllText(path, "Synthetic EngineHost replay fixture");
                CompleteSave(path);
            }
            catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
            {
                _save = save with { State = "failed", Error = new("save-failed", ex.Message) };
            }
        }
        return new(_state, _save?.State == "pending", _save,
            AudioFallback: _effective is null ? null : _audioFallback,
            Audio: _effective is null ? null : ReplayAudioPlan.From(_effective, "fixture.exe"));
    }
    public void Dispose() => ReplayStop();
}
