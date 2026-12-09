using Shadowless.Interop;

namespace Shadowless.EngineHost;

internal sealed partial class ObsRuntimeEngine
{
    private sealed class ReplaySession(ObsReplayEngine engine, Config effectiveAudio)
    {
        internal readonly ObsReplayEngine Engine = engine;
        internal Config EffectiveAudio = effectiveAudio;
        internal AudioDeviceNotifications? Devices;
        internal int DevicesChanged;
        internal string? Fault;
        internal PendingSave? Pending;
        internal long HealthCheckStarts;
        internal long NextCaptureCheck;
        internal long NextAudioCheck;
    }

    private sealed class PendingSave(ReplaySaveOperation operation)
    {
        internal readonly ReplaySaveOperation Operation = operation;
        internal bool WindowReset;
        internal bool TimedOut;
    }

    private ReplaySession? _session;
    private ReplaySaveStatus? _lastSave;

    public EngineError? ReplayStart(Config settings) => Invoke(() => ReplayStartCore(settings), StartDeadline);
    public EngineError? ReplaySave(long id) => Invoke(() => ReplaySaveCore(id), StopDeadline);
    public EngineError? ReplayStop() => Invoke(ReplayStopCore, StopDeadline);
    public ReplayStatus Status() => Invoke(ReadReplayStatus, StopDeadline);

    private EngineError? ReplayStartCore(Config settings)
    {
        if (_session is not null) return new("already-running");
        if (!settings.InstantClipEnabled) return new("replay-disabled");
        StopProbeAndUnload();
        try
        {
            LoadRuntime();
            EngineAppContext.BaseDirectory = _runtimeDirectory;
            AppDataPaths.ApplyCapturePaths(settings);
            Localization.CultureName = settings.ObsLocale;
            var engine = new ObsReplayEngine(settings, settings.WindowsGraphicsCaptureReady)
            {
                UseStableCaptureSelection = true,
            };
            // Fault callbacks can arrive during start, before the session is published.
            var session = new ReplaySession(engine, settings);
            engine.Faulted += reason => Interlocked.CompareExchange(ref session.Fault, reason, null);
            engine.Start(); // The linked engine cleans up a partially started graph.
            session.EffectiveAudio = engine.AudioRoutingFallback is null ? settings : settings.WithMixedAudio();
            if (engine.SystemAudioDropped)
                session.EffectiveAudio = session.EffectiveAudio.WithoutSystemAudio();
            session.HealthCheckStarts = Environment.TickCount64 + 8000;
            _session = session;
            _lastSave = null;
        }
        catch (Exception ex)
        {
            // Failed starts can be retried with a new request. The owner keeps
            // the runtime fixed for the lifetime of its cached P/Invoke handles.
            StopProbeAndUnload();
            return new(ex is CaptureSelectionException selection ? selection.Code : "replay-start-failed", ex.Message);
        }

        if (settings.CaptureMicrophone)
        {
            ReplaySession session = _session!;
            try
            {
                session.Devices = new AudioDeviceNotifications(() => Interlocked.Exchange(ref session.DevicesChanged, 1));
                Interlocked.Exchange(ref session.DevicesChanged, 1);
            }
            catch (Exception ex)
            {
                Log.Write($"Microphone device notifications unavailable: {ex.Message}");
            }
        }
        return null;
    }

    private EngineError? ReplaySaveCore(long id)
    {
        if (_session is not { } session) return new("replay-disabled");
        if (session.Pending is not null) return new("save-pending");
        if (Volatile.Read(ref session.Fault) is { } fault) return new("replay-faulted", fault);
        if (session.Engine.IsRecordingPaused) return new("replay-paused");
        if (!session.Engine.IsActive)
            return new(session.Engine.IsGameCapture ? "waiting-for-hook" : "replay-disabled");
        try
        {
            ReplaySaveOperation operation = session.Engine.BeginSaveReplay();
            session.Pending = new PendingSave(operation);
            _lastSave = new ReplaySaveStatus(id, "pending", operation.GameExecutable);
            return null;
        }
        catch (InvalidOperationException ex)
        {
            // Refresh and submission are part of BeginSaveReplay. A source
            // transition can change readiness after the checks above.
            string code = ex.Message switch
            {
                "L.Engine.SavePending" => "save-pending",
                "L.Engine.BufferStopped" => "replay-disabled",
                "L.Capture.PausedHint" => "replay-paused",
                _ => "save-rejected",
            };
            return new(code, ex.Message);
        }
    }

    private void MaintainReplay()
    {
        if (_session is not { } session) return;
        if (session.Pending is { TimedOut: false } pending)
        {
            SettleSave(session, pending, stopping: false);
            // A capture transition can stop a sleeping Game Capture output.
            // Hold it in place while the muxer owns a save.
            if (session.Pending is not null) return;
        }
        if (Volatile.Read(ref session.Fault) is not null || session.Pending is not null) return;

        long now = Environment.TickCount64;
        if (now < session.NextCaptureCheck) return;
        session.NextCaptureCheck = now + 500;
        var engine = session.Engine;
        try
        {
            engine.RefreshCaptureState();
            if (now >= session.HealthCheckStarts && !engine.IsHealthy)
                Interlocked.CompareExchange(ref session.Fault, "OBS capture is unhealthy.", null);
        }
        catch (Exception ex)
        {
            Interlocked.CompareExchange(ref session.Fault, ex.Message, null);
        }

        try
        {
            if (Interlocked.Exchange(ref session.DevicesChanged, 0) != 0)
                engine.RefreshMicrophoneDevice();
            if (engine.RequiresProcessAudioMonitoring && now >= session.NextAudioCheck)
            {
                session.NextAudioCheck = now + 1000;
                engine.ReconcileProcessAudio(ProcessSnapshot.Capture());
            }
        }
        catch (Exception ex)
        {
            Log.Write($"Audio monitor update failed: {ex.Message}");
        }
    }

    private void SettleSave(ReplaySession session, PendingSave pending, bool stopping)
    {
        Task<string> completion = pending.Operation.Completion;
        ReplaySaveStatus save = _lastSave!;
        if (!stopping && !pending.WindowReset)
        {
            try
            {
                if (completion.IsCompletedSuccessfully ||
                    (!completion.IsCompleted && session.Engine.HasSaveSnapshotStarted(pending.Operation)))
                {
                    pending.WindowReset = true;
                    session.Engine.ResetReplayWindow();
                }
            }
            catch (Exception ex)
            {
                // A finalized clip remains usable if resetting the next replay window fails.
                pending.WindowReset = true;
                Interlocked.CompareExchange(ref session.Fault, ex.Message, null);
            }
        }

        if (!completion.IsCompleted)
        {
            if (stopping)
                _lastSave = save with { State = "failed", Error = new("replay-stopped") };
            return;
        }

        try
        {
            string path = completion.GetAwaiter().GetResult();
            _lastSave = save with { State = "completed", Path = path };
        }
        catch (TimeoutException ex)
        {
            // OBS can finish after its managed wait times out. Preserve the
            // busy fence until teardown, so a retry never overlaps that muxer.
            pending.TimedOut = true;
            _lastSave = save with { State = "unknown-result", Error = new("save-timeout", ex.Message) };
            return;
        }
        catch (Exception ex)
        {
            _lastSave = save with { State = "failed", Error = new("save-failed", ex.Message) };
        }
        session.Pending = null;
    }

    private ReplayStatus ReadReplayStatus()
    {
        if (_session is not { } session) return new(Save: _lastSave);
        ObsReplayEngine engine = session.Engine;
        string? fault = Volatile.Read(ref session.Fault);
        bool active = engine.IsActive;
        string state = fault is not null ? "faulted" :
            engine.IsRecordingPaused ? "paused" :
            active ? "active" :
            engine.IsGameCapture ? "waiting-for-hook" : "inactive";
        string? fallback = engine.SystemAudioDropped ? "NoFreeSystemTrack" : engine.AudioRoutingFallback?.ToString();
        return new(state, session.Pending is not null, _lastSave, engine.AvailableReplaySeconds,
            fault, engine.ActiveGameExecutable, engine.ActiveCodec, fallback,
            ReplayAudioPlan.From(session.EffectiveAudio, engine.ActiveGameExecutable));
    }

    private EngineError? ReplayStopCore()
    {
        if (_session is not { } session) return null;
        _session = null;
        try { session.Devices?.Dispose(); }
        catch (Exception ex) { Log.Write($"Microphone monitor teardown: {ex.Message}"); }

        try
        {
            // The linked Dispose logs replay finalization errors. Releasing the
            // replay output explicitly exposes the same error to the caller.
            session.Engine.SetReplayBufferEnabled(false);
            return null;
        }
        catch (Exception ex) when (ex is IOException or InvalidOperationException)
        {
            return new("replay-stop-failed", ex.Message);
        }
        finally
        {
            // Replay output teardown disconnects the saved callback. Observe
            // any completion that won that race before disposing the graph.
            if (session.Pending is { TimedOut: false } pending)
                SettleSave(session, pending, stopping: true);
            if (session.Pending is { } abandoned)
            {
                // Dispose settles the libobs-backed task after we stop tracking it.
                _ = abandoned.Operation.Completion.ContinueWith(task => { _ = task.Exception; },
                    CancellationToken.None, TaskContinuationOptions.OnlyOnFaulted | TaskContinuationOptions.ExecuteSynchronously,
                    TaskScheduler.Default);
            }
            try
            {
                session.Engine.Dispose();
                StopProbeAndUnload();
            }
            catch (Exception ex)
            {
                throw new HostTerminationException("The OBS graph could not be torn down.", ex);
            }
        }
    }
}
