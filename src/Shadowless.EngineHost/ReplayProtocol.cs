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
    string? AudioFallback = null);

internal sealed record ReplaySaveStatus(
    long Id,
    string State,
    string? GameExecutable = null,
    string? Path = null,
    EngineError? Error = null);

internal sealed class FakeEngine(Version os) : IEngine
{
    private string _state = "stopped";
    private ReplaySaveStatus? _save;

    public string Name => "fake";
    public object Capabilities() => OsCapabilities.For(os, processAudioSourcePresent: false);
    public string? SetRunning(bool running) => "bad-state";
    public void ClientDisconnected() { }

    public EngineError? ReplayStart(Config settings)
    {
        if (_state != "stopped") return new("already-running");
        if (!settings.InstantClipEnabled) return new("replay-disabled");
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
        return null;
    }

    // Completion can be controlled by QA without adding a wire command.
    internal void CompleteSave(string path) => _save = _save! with { State = "completed", Path = path };

    public EngineError? ReplayStop()
    {
        if (_save?.State == "pending")
            _save = _save with { State = "failed", Error = new("replay-stopped") };
        _state = "stopped";
        return null;
    }

    public ReplayStatus Status() => new(_state, _save?.State == "pending", _save);
    public void Dispose() => ReplayStop();
}
