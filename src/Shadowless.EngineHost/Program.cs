using System.IO.Pipes;
using System.Security.AccessControl;
using System.Security.Principal;
using System.Text;
using System.Text.Json;

namespace Shadowless.EngineHost;

/// <summary>Engine operations exposed by the host protocol.</summary>
public interface IEngine : IDisposable
{
    string Name { get; }
    object Capabilities();
    string? SetRunning(bool running);
}

/// <summary>
/// OS-dependent capability rules, mirrored from ObsReplayEngine (ProcessLoopbackMinimumBuild 20348, WindowsGraphicsCaptureMinimumBuild 18362) until the
/// engine itself is extracted and this class is replaced by the real thing. Pure function of the Windows version so every OS can be tested.
/// </summary>
public static class OsCapabilities
{
    public const int ProcessLoopbackMinimumBuild = 20348;
    public const int WindowsGraphicsCaptureMinimumBuild = 18362;

    public static object For(Version os, bool processAudioSourcePresent, object? obs = null)
    {
        bool wgc = os.Major > 10 || (os.Major == 10 && os.Build >= WindowsGraphicsCaptureMinimumBuild);
        bool loopbackOs = os.Major > 10 || (os.Major == 10 && os.Build >= ProcessLoopbackMinimumBuild);
        string availability = !loopbackOs ? "UnsupportedWindowsVersion" : processAudioSourcePresent ? "Available" : "SourceUnavailable";
        Dictionary<string, object> caps = new Dictionary<string, object>
        {
            ["os"] = os.ToString(),
            ["windowsGraphicsCapture"] = wgc,
            ["monitorCaptureMethod"] = wgc ? "wgc" : "auto",
            ["processAudio"] = availability == "Available",
            ["processAudioAvailability"] = availability,
            // Windows 10 (and any OS without per-process loopback): saved routing is kept, capture falls back to mixed audio.
            ["audioFallback"] = availability == "Available" ? "none" : "mixed",
            ["tracks"] = 6,
            ["replay"] = true,
            ["recording"] = true,
        };
        if (obs is not null) caps["obs"] = obs;
        return caps;
    }
}

public sealed class FakeEngine : IEngine
{
    private readonly Version _os;
    public FakeEngine(Version os) { _os = os; }
    public string Name => "fake";
    // The native process-audio plugin is not linked into the fake engine: availability reflects only the OS rule plus "source missing".
    public object Capabilities() => OsCapabilities.For(_os, processAudioSourcePresent: false);
    public string? SetRunning(bool running) => "bad-state";
    public void Dispose() { }
}

public static class Program
{
    private const int ProtocolVersion = 1;
    private const int MaxLineBytes = 64 * 1024;

    public static async Task<int> Main(string[] args)
    {
        string pipeName = "shadowless-engine-" + WindowsIdentity.GetCurrent().User!.Value;
        Version os = Environment.OSVersion.Version;
        string? runtimeDirectory = null;
        for (int i = 0; i < args.Length; i++)
        {
            switch (args[i])
            {
                case "--pipe" when i + 1 < args.Length:
                    pipeName = args[++i];
                    break;
                // QA uses this override to exercise capability rules for different Windows builds.
                case "--os-version" when i + 1 < args.Length:
                    os = Version.Parse(args[++i]);
                    break;
                case "--obs-runtime":
                    if (i + 1 == args.Length || string.IsNullOrWhiteSpace(args[i + 1]) ||
                        args[i + 1].StartsWith("--", StringComparison.Ordinal))
                    {
                        Console.Error.WriteLine("engine host: --obs-runtime requires the directory containing obs.dll");
                        return 2;
                    }
                    runtimeDirectory = args[++i];
                    break;
            }
        }
        long connections = 0;
        bool shutdown = false;
        // One server instance for the whole process lifetime (maxNumberOfServerInstances: 1 => a second host on the same name fails to start).
        // DACL = current user only. The pipe name stays reserved across client disconnects.
        NamedPipeServerStream server;
        try
        {
            // Explicit DACL: exactly the current user's SID. (PipeOptions.CurrentUserOnly alone grants the token OWNER, which is the
            // Administrators group for an elevated user: CI showed S-1-5-32-544.) No no ACE for Everyone, the Users group, Anonymous or network principals.
            var security = new PipeSecurity();
            security.AddAccessRule(new PipeAccessRule(WindowsIdentity.GetCurrent().User!,
                PipeAccessRights.ReadWrite | PipeAccessRights.CreateNewInstance, AccessControlType.Allow));
            server = NamedPipeServerStreamAcl.Create(pipeName, PipeDirection.InOut, 1, PipeTransmissionMode.Byte,
                PipeOptions.Asynchronous, 0, 0, security);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            Console.Error.WriteLine($"engine host: pipe '{pipeName}' is already served ({ex.Message})");
            return 3;
        }
        await using (server)
        {
            IEngine engine = runtimeDirectory is null ? new FakeEngine(os) : new ObsRuntimeEngine(os, runtimeDirectory);
            using CancellationTokenSource stopping = new CancellationTokenSource();

            void CancelHost(object? sender, ConsoleCancelEventArgs e)
            {
                e.Cancel = true;
                try { stopping.Cancel(); }
                catch (ObjectDisposedException) { /* the host already finished exiting */ }
            }

            void OnProcessExit(object? sender, EventArgs e) => engine.Dispose();

            try
            {
                if (runtimeDirectory is not null)
                {
                    Console.CancelKeyPress += CancelHost;
                    AppDomain.CurrentDomain.ProcessExit += OnProcessExit;
                    // A failed startup leaves the pipe available for capabilities and a retry.
                    engine.SetRunning(true);
                }
                while (!shutdown)
                {
                    await server.WaitForConnectionAsync(stopping.Token);
                    connections++;
                    shutdown = await ServeClientAsync(server, engine, connections, stopping.Token);
                    if (!shutdown)
                    {
                        engine.SetRunning(false);
                        server.Disconnect();
                    }
                }
            }
            catch (OperationCanceledException) when (stopping.IsCancellationRequested) { }
            finally
            {
                try { engine.Dispose(); }
                finally
                {
                    if (runtimeDirectory is not null)
                    {
                        Console.CancelKeyPress -= CancelHost;
                        AppDomain.CurrentDomain.ProcessExit -= OnProcessExit;
                    }
                }
            }
        }
        return 0;
    }

    private static async Task<bool> ServeClientAsync(NamedPipeServerStream pipe, IEngine engine, long connection, CancellationToken cancellationToken)
    {
        var buffer = new byte[4096];
        using var line = new MemoryStream();
        async Task Send(object o)
        {
            byte[] b = Encoding.UTF8.GetBytes(JsonSerializer.Serialize(o) + "\n");
            await pipe.WriteAsync(b, cancellationToken);
            await pipe.FlushAsync(cancellationToken);
        }
        try
        {
            while (pipe.IsConnected)
            {
                int n = await pipe.ReadAsync(buffer, cancellationToken);
                if (n == 0) return false;
                for (int i = 0; i < n; i++)
                {
                    if (buffer[i] != (byte)'\n')
                    {
                        if (line.Length >= MaxLineBytes)
                        {
                            await Send(new { ev = "error", code = "oversized" });
                            return false;   // drop this client only; the host keeps running
                        }
                        line.WriteByte(buffer[i]);
                        continue;
                    }
                    string text = Encoding.UTF8.GetString(line.GetBuffer(), 0, (int)line.Length);
                    line.SetLength(0);
                    cancellationToken.ThrowIfCancellationRequested();
                    if (await HandleAsync(text, engine, connection, pipe, Send)) return true;
                }
            }
        }
        catch (IOException) { /* client vanished */ }
        return false;
    }

    private static async Task<bool> HandleAsync(string text, IEngine engine, long connection, NamedPipeServerStream pipe, Func<object, Task> send)
    {
        JsonDocument doc;
        try { doc = JsonDocument.Parse(text); }
        catch (JsonException) { await send(new { ev = "error", code = "malformed" }); return false; }
        using (doc)
        {
            string? cmd = doc.RootElement.ValueKind == JsonValueKind.Object && doc.RootElement.TryGetProperty("cmd", out var c) ? c.GetString() : null;
            switch (cmd)
            {
                case "hello":
                    int v = doc.RootElement.TryGetProperty("v", out var ver) && ver.TryGetInt32(out int vi) ? vi : -1;
                    if (v != ProtocolVersion) { await send(new { ev = "error", code = "version", supported = ProtocolVersion }); return false; }
                    await send(new { ev = "hello", v = ProtocolVersion, engine = engine.Name, connection });
                    return false;
                case "caps": await send(new { ev = "caps", caps = engine.Capabilities() }); return false;
                case "status": await send(new { ev = "status", connection, pid = Environment.ProcessId }); return false;
                case "acl": await send(new { ev = "acl", entries = DescribeAcl(pipe) }); return false;
                case "engine-start":
                case "engine-stop":
                    string? error = engine.SetRunning(cmd == "engine-start");
                    if (error is null) await send(new { ev = cmd });
                    else await send(new { ev = "error", code = error });
                    return false;
                case "shutdown":
                    engine.Dispose();
                    try { await send(new { ev = "bye" }); }
                    catch (IOException) { /* shutdown was requested before the client vanished */ }
                    return true;
                default: await send(new { ev = "error", code = "unknown-command" }); return false;
            }
        }
    }

    /// <summary>DACL of the pipe as Windows applied it: one entry per ACE (sid, allow/deny, rights).</summary>
    private static object DescribeAcl(NamedPipeServerStream pipe)
    {
        PipeSecurity sec = pipe.GetAccessControl();
        return sec.GetAccessRules(true, false, typeof(SecurityIdentifier)).Cast<PipeAccessRule>()
            .Select(r => new { sid = r.IdentityReference.Value, type = r.AccessControlType.ToString(), rights = r.PipeAccessRights.ToString() }).ToArray();
    }
}
