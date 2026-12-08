using System.Diagnostics;
using System.IO.Pipes;
using System.Security.Principal;
using System.Text;
using System.Text.Json;

// Runs the fake protocol suite and optionally the staged libobs lifecycle smoke test.
// usage: EngineHostQa [--host <path to Shadowless.EngineHost.dll>] [--obs-runtime <directory containing obs.dll>]
string host = Path.GetFullPath("src/Shadowless.EngineHost/bin/Release/net10.0-windows/Shadowless.EngineHost.dll");
string? runtimeDirectory = null;
for (int i = 0; i < args.Length; i++)
{
    string option = args[i];
    if (option != "--host" && option != "--obs-runtime") continue;
    if (i + 1 == args.Length || string.IsNullOrWhiteSpace(args[i + 1]) ||
        args[i + 1].StartsWith("--", StringComparison.Ordinal))
    {
        Console.Error.WriteLine($"{option} requires a path");
        return 2;
    }
    if (option == "--host") host = args[++i];
    else runtimeDirectory = args[++i];
}
if (!File.Exists(host)) { Console.Error.WriteLine("host dll not found: " + host); return 2; }
string pipe = "shadowless-qa-" + Guid.NewGuid().ToString("N");
int failures = 0;
void Check(string name, bool ok, string detail = "") { Console.WriteLine($"{(ok ? "PASS" : "FAIL")} {name} {detail}"); if (!ok) failures++; }

Process Start(string name, string? obsRuntime = null, bool replayFixture = false)
{
    ProcessStartInfo startInfo = new ProcessStartInfo("dotnet")
    {
        RedirectStandardError = true,
        RedirectStandardOutput = true,
        UseShellExecute = false,
    };
    startInfo.ArgumentList.Add(host);
    startInfo.ArgumentList.Add("--pipe");
    startInfo.ArgumentList.Add(name);
    if (replayFixture)
    {
        startInfo.ArgumentList.Add("--qa-fake-replay");
        startInfo.ArgumentList.Add("--os-version");
        startInfo.ArgumentList.Add("10.0.22631");
        startInfo.ArgumentList.Add("--client-pid");
        startInfo.ArgumentList.Add(Environment.ProcessId.ToString(System.Globalization.CultureInfo.InvariantCulture));
    }
    if (obsRuntime is not null)
    {
        startInfo.ArgumentList.Add("--obs-runtime");
        startInfo.ArgumentList.Add(obsRuntime);
    }
    return Process.Start(startInfo)!;
}

async Task<(NamedPipeClientStream s, StreamReader r)> Connect(string? name = null)
{
    NamedPipeClientStream s = new NamedPipeClientStream(".", name ?? pipe, PipeDirection.InOut,
        PipeOptions.Asynchronous | PipeOptions.CurrentUserOnly);
    try
    {
        await s.ConnectAsync(15000);
        return (s, new StreamReader(s, Encoding.UTF8));
    }
    catch
    {
        s.Dispose();
        throw;
    }
}

async Task<JsonElement> Ask(NamedPipeClientStream s, StreamReader r, string json, CancellationToken cancellationToken = default)
{
    using CancellationTokenSource? timeout = cancellationToken.CanBeCanceled ? null : new CancellationTokenSource(TimeSpan.FromSeconds(10));
    CancellationToken token = timeout?.Token ?? cancellationToken;
    await s.WriteAsync(Encoding.UTF8.GetBytes(json + "\n"), token);
    await s.FlushAsync(token);
    string? line = await r.ReadLineAsync(token);
    using JsonDocument reply = JsonDocument.Parse(line ?? throw new IOException("closed"));
    return reply.RootElement.Clone();
}

using var overall = new CancellationTokenSource(TimeSpan.FromMinutes(2));
using CancellationTokenRegistration watchdog = overall.Token.Register(() => { Console.WriteLine("FAIL fake protocol QA timeout"); Environment.Exit(1); });
using Process child = Start(pipe);
try
{
    var (c1, r1) = await Connect();
    var hello = await Ask(c1, r1, "{\"cmd\":\"hello\",\"v\":1}");
    Check("hello v1", hello.GetProperty("ev").GetString() == "hello" && hello.GetProperty("engine").GetString() == "fake");
    long conn1 = hello.GetProperty("connection").GetInt64();
    Check("caps", (await Ask(c1, r1, "{\"cmd\":\"caps\"}")).GetProperty("caps").GetProperty("replay").GetBoolean());
    Check("malformed json answered, session survives", (await Ask(c1, r1, "{not json")).GetProperty("code").GetString() == "malformed"
        && (await Ask(c1, r1, "{\"cmd\":\"status\"}")).GetProperty("ev").GetString() == "status");
    Check("unknown command rejected", (await Ask(c1, r1, "{\"cmd\":\"rm-rf\"}")).GetProperty("code").GetString() == "unknown-command");
    JsonElement unavailable = await Ask(c1, r1, "{\"cmd\":\"engine-start\"}");
    Check("engine lifecycle rejected in fake mode", unavailable.GetProperty("ev").GetString() == "error"
        && unavailable.GetProperty("code").GetString() == "bad-state");
    Check("wrong protocol version rejected", (await Ask(c1, r1, "{\"cmd\":\"hello\",\"v\":99}")).GetProperty("code").GetString() == "version");
    var acl = await Ask(c1, r1, "{\"cmd\":\"acl\"}");
    string me = WindowsIdentity.GetCurrent().User!.Value;
    var sids = acl.GetProperty("entries").EnumerateArray().Select(e => (sid: e.GetProperty("sid").GetString()!, type: e.GetProperty("type").GetString()!)).ToList();
    string[] broad = { "S-1-1-0", "S-1-5-11", "S-1-5-32-545", "S-1-5-32-544", "S-1-5-7" };   // Everyone, Authenticated Users, Users, Administrators, Anonymous
    Check("pipe DACL is exactly the current user (no broad principals)", sids.Count == 1 && sids[0].sid == me && sids[0].type == "Allow" && sids.All(x => !broad.Contains(x.sid)), string.Join(",", sids.Select(x => x.type + ":" + x.sid)));
    c1.Dispose();   // client vanishes without goodbye
    var (c2, r2) = await Connect();
    var hello2 = await Ask(c2, r2, "{\"cmd\":\"hello\",\"v\":1}");
    Check("reconnect works and host state (connection counter) survived", hello2.GetProperty("connection").GetInt64() > conn1, $"{conn1}->{hello2.GetProperty("connection").GetInt64()}");
    // oversized line: only that client is dropped
    var big = Encoding.UTF8.GetBytes(new string('x', 70_000) + "\n");
    using (var wcts = new CancellationTokenSource(TimeSpan.FromSeconds(10)))
    { try { await c2.WriteAsync(big, wcts.Token); await c2.FlushAsync(wcts.Token); } catch (Exception e) when (e is IOException or OperationCanceledException) { } }
    string? errLine = null; try { errLine = await r2.ReadLineAsync().WaitAsync(TimeSpan.FromSeconds(10)); } catch (Exception e) when (e is IOException or TimeoutException) { }
    Check("oversized line answered with error", errLine != null && errLine.Contains("oversized"), errLine ?? "(none)");
    c2.Dispose();
    var (c3, r3) = await Connect();
    Check("host still serving after oversized client", (await Ask(c3, r3, "{\"cmd\":\"status\"}")).GetProperty("ev").GetString() == "status");
    // capability detection and the Windows 10 fallback: one extra host per simulated OS version (test override --os-version)
foreach (var (ver, wgc, avail) in new[] { ("10.0.17763", false, "UnsupportedWindowsVersion"), ("10.0.19045", true, "UnsupportedWindowsVersion"), ("10.0.20348", true, "SourceUnavailable"), ("10.0.22631", true, "SourceUnavailable") })
{
    string name = pipe + "-os" + ver.Replace('.', '_');
    using Process h = Process.Start(new ProcessStartInfo("dotnet", $"\"{host}\" --pipe {name} --os-version {ver}") { RedirectStandardError = true, RedirectStandardOutput = true, UseShellExecute = false })!;
    try
    {
        var s = new NamedPipeClientStream(".", name, PipeDirection.InOut, PipeOptions.Asynchronous | PipeOptions.CurrentUserOnly);
        await s.ConnectAsync(15000);
        var rd = new StreamReader(s, Encoding.UTF8);
        var caps = (await Ask(s, rd, "{\"cmd\":\"caps\"}")).GetProperty("caps");
        bool okWgc = caps.GetProperty("windowsGraphicsCapture").GetBoolean() == wgc;
        string a = caps.GetProperty("processAudioAvailability").GetString()!;
        string fb = caps.GetProperty("audioFallback").GetString()!;
        Check($"capabilities for Windows {ver}", okWgc && a == avail && fb == "mixed" && !caps.GetProperty("processAudio").GetBoolean(), $"wgc={wgc} processAudio={a} fallback={fb}");
        await Ask(s, rd, "{\"cmd\":\"shutdown\"}"); s.Dispose();
        if (!h.WaitForExit(15000)) { h.Kill(); Check($"host for {ver} exits on shutdown", false); }
    }
    catch (Exception ex) { Check($"capabilities for Windows {ver}", false, ex.GetType().Name + ": " + ex.Message); if (!h.HasExited) h.Kill(); }
}
// single instance
    using Process second = Start(pipe);
    bool exited = second.WaitForExit(15000);
    Check("second host on the same pipe refuses to start", exited && second.ExitCode == 3, exited ? $"exit {second.ExitCode}" : "still running");
    if (!exited) second.Kill();
    Check("clean shutdown", (await Ask(c3, r3, "{\"cmd\":\"shutdown\"}")).GetProperty("ev").GetString() == "bye" && child.WaitForExit(15000) && child.ExitCode == 0, $"exit {(child.HasExited ? child.ExitCode : -1)}");
}
catch (Exception ex) { Check("no unexpected exception", false, ex.GetType().Name + ": " + ex.Message); if (!child.HasExited) child.Kill(); }
await CheckReplay();
watchdog.Dispose();

if (!Directory.Exists(runtimeDirectory))
{
    Console.WriteLine("NOT RUN real libobs version and startup (no OBS runtime directory)");
    Console.WriteLine("NOT RUN real libobs idempotent start and stop/restart cycles");
    Console.WriteLine("NOT RUN real libobs cleanup on disconnect and shutdown");
}
else
{
    await CheckObsLifecycle(runtimeDirectory!);
}

Console.WriteLine(failures == 0 ? "ENGINE HOST QA OK" : $"ENGINE HOST QA FAILED ({failures})");
return failures == 0 ? 0 : 1;

async Task CheckReplay()
{
    string name = pipe + "-replay";
    string output = Path.Combine(Path.GetTempPath(), name);
    using Process engine = Start(name, replayFixture: true);
    try
    {
        var (first, firstReader) = await Connect(name);
        using (first)
        using (firstReader)
        {
            string settings = JsonSerializer.Serialize(new
            {
                cmd = "replay-start", id = 1, generation = 0,
                settings = new
                {
                    outputDirectory = output,
                    audioRoutingMode = "advanced",
                    captureSystemAudio = true,
                    captureMicrophone = true,
                    advancedMicrophoneTrack = 6,
                    processAudioRoutes = Enumerable.Range(1, 5)
                        .Select(track => new { executable = $"app{track}.exe", track }),
                },
            });
            JsonElement start = await Ask(first, firstReader, settings);
            Check("fake replay start correlation", IsReply(start, "replay-start", 1, 1));
            JsonElement status = await Ask(first, firstReader, """{"cmd":"status","id":2}""");
            Check("active replay status", IsReply(status, "status", 2, 1)
                && status.GetProperty("replay").GetProperty("state").GetString() == "active");
            JsonElement replay = status.GetProperty("replay");
            JsonElement audio = replay.GetProperty("audio");
            JsonElement[] tracks = audio.GetProperty("tracks").EnumerateArray().ToArray();
            Check("track exhaustion drops only System",
                replay.GetProperty("audioFallback").GetString() == "NoFreeSystemTrack" &&
                audio.GetProperty("mode").GetString() == "tracks" && tracks.Length == 6 &&
                tracks.Count(track => track.GetProperty("role").GetString() == "application") == 5 &&
                tracks.Any(track => track.GetProperty("role").GetString() == "microphone" && track.GetProperty("number").GetInt32() == 6));

            JsonElement accepted = await Ask(first, firstReader, """{"cmd":"replay-save","id":3,"generation":1}""");
            Check("fake replay save acceptance", IsReply(accepted, "replay-save", 3, 1));
            JsonElement busy = await Ask(first, firstReader, """{"cmd":"replay-save","id":4,"generation":1}""");
            Check("pending replay save is fenced", IsReply(busy, "error", 4, 1) && busy.GetProperty("code").GetString() == "save-pending");
            JsonElement pending = (await Ask(first, firstReader, """{"cmd":"status","id":5}""")).GetProperty("replay").GetProperty("save");
            Check("pending record has identity and no path",
                pending.GetProperty("state").GetString() == "pending" &&
                pending.GetProperty("gameExecutable").GetString() == "fixture.exe" &&
                pending.GetProperty("path").ValueKind == JsonValueKind.Null);
        }

        var (second, secondReader) = await Connect(name);
        using (second)
        using (secondReader)
        {
            JsonElement status = default;
            JsonElement save = default;
            for (int id = 6; id <= 10; id++)
            {
                status = await Ask(second, secondReader, JsonSerializer.Serialize(new { cmd = "status", id }));
                save = status.GetProperty("replay").GetProperty("save");
                if (save.GetProperty("state").GetString() == "completed") break;
            }
            Check("completed replay survives disconnect",
                status.GetProperty("connection").GetInt64() == 2 &&
                status.GetProperty("replay").GetProperty("state").GetString() == "active" &&
                save.GetProperty("id").GetInt64() == 3 &&
                save.GetProperty("state").GetString() == "completed" &&
                File.Exists(save.GetProperty("path").GetString()));
            JsonElement stale = await Ask(second, secondReader, """{"cmd":"replay-stop","id":11,"generation":0}""");
            Check("stale generation cannot stop replay", IsReply(stale, "error", 11, 1)
                && stale.GetProperty("code").GetString() == "stale-generation");
            Check("correlated stop", IsReply(await Ask(second, secondReader, """{"cmd":"replay-stop","id":12,"generation":1}"""), "replay-stop", 12, 1));
            JsonElement stopped = await Ask(second, secondReader, """{"cmd":"status","id":13}""");
            Check("stopped status", IsReply(stopped, "status", 13, 1)
                && stopped.GetProperty("replay").GetProperty("state").GetString() == "stopped");
            await Ask(second, secondReader, """{"cmd":"shutdown"}""");
        }
        Check("fake replay host exits cleanly", engine.WaitForExit(15000) && engine.ExitCode == 0);
    }
    catch (Exception ex)
    {
        Check("fake replay lifecycle completed", false, ex.GetType().Name + ": " + ex.Message);
    }
    finally
    {
        if (!engine.HasExited)
        {
            engine.Kill(entireProcessTree: true);
            engine.WaitForExit(5000);
        }
        if (Directory.Exists(output))
            Directory.Delete(output, recursive: true);
    }
}

static bool IsReply(JsonElement reply, string ev, long id, long generation) =>
    reply.GetProperty("ev").GetString() == ev &&
    reply.GetProperty("id").GetInt64() == id &&
    reply.GetProperty("generation").GetInt64() == generation;

async Task CheckObsLifecycle(string directory)
{
    string name = pipe + "-obs";
    using Process obs = Start(name, directory);
    Task<string> stdout = obs.StandardOutput.ReadToEndAsync();
    Task<string> stderr = obs.StandardError.ReadToEndAsync();
    int previousFailures = failures;

    async Task<JsonElement> ReadObsCaps(NamedPipeClientStream client, StreamReader reader)
    {
        JsonElement reply = await Ask(client, reader, "{\"cmd\":\"caps\"}");
        return reply.GetProperty("caps").GetProperty("obs");
    }

    async Task<bool> SetRunning(NamedPipeClientStream client, StreamReader reader, string command)
    {
        JsonElement reply = await Ask(client, reader, JsonSerializer.Serialize(new { cmd = command }));
        if (reply.GetProperty("ev").GetString() == command) return true;
        Console.WriteLine(reply.GetRawText());
        return false;
    }

    try
    {
        (NamedPipeClientStream first, StreamReader firstReader) = await Connect(name);
        using (first)
        using (firstReader)
        {
            JsonElement caps = await ReadObsCaps(first, firstReader);
            string? version = caps.GetProperty("version").GetString();
            Check("real libobs version starts with 32.2.2", version?.StartsWith("32.2.2", StringComparison.Ordinal) == true, caps.GetRawText());
            Check("real libobs loaded and started at host startup", IsRunning(caps));

            for (int cycle = 1; cycle <= 3; cycle++)
            {
                bool stopped = await SetRunning(first, firstReader, "engine-stop");
                bool stoppedAgain = await SetRunning(first, firstReader, "engine-stop");
                JsonElement stoppedCaps = await ReadObsCaps(first, firstReader);
                Check($"real libobs cycle {cycle} stopped and unloaded", stopped && stoppedAgain && IsStopped(stoppedCaps), stoppedCaps.GetRawText());

                bool started = await SetRunning(first, firstReader, "engine-start");
                bool startedAgain = await SetRunning(first, firstReader, "engine-start");
                JsonElement runningCaps = await ReadObsCaps(first, firstReader);
                Check($"real libobs cycle {cycle} restarted and repeated start succeeded", started && startedAgain && IsRunning(runningCaps), runningCaps.GetRawText());
            }
        }

        (NamedPipeClientStream second, StreamReader secondReader) = await Connect(name);
        using (second)
        using (secondReader)
        {
            JsonElement caps = await ReadObsCaps(second, secondReader);
            Check("real libobs stopped and unloaded after client vanished", IsStopped(caps), caps.GetRawText());
            bool started = await SetRunning(second, secondReader, "engine-start");
            Check("real libobs active before shutdown", started && IsRunning(await ReadObsCaps(second, secondReader)));

            using CancellationTokenSource shutdownTimeout = new CancellationTokenSource(TimeSpan.FromSeconds(15));
            JsonElement bye = await Ask(second, secondReader, "{\"cmd\":\"shutdown\"}", shutdownTimeout.Token);
            Check("real libobs shutdown acknowledged", bye.GetProperty("ev").GetString() == "bye");
            await obs.WaitForExitAsync(shutdownTimeout.Token);
            Check("real libobs shutdown exited 0 within 15 s with no leftover host", obs.HasExited && obs.ExitCode == 0, $"exit {obs.ExitCode}");
        }
    }
    catch (Exception ex)
    {
        Check("real libobs lifecycle completed", false, $"{ex.GetType().Name}: {ex.Message}");
    }
    finally
    {
        if (!obs.HasExited)
        {
            obs.Kill(entireProcessTree: true);
            Check("real libobs host required forced cleanup", false);
            obs.WaitForExit(5000);
        }
        if (failures != previousFailures)
        {
            Console.WriteLine(await stdout.WaitAsync(TimeSpan.FromSeconds(5)));
            Console.WriteLine(await stderr.WaitAsync(TimeSpan.FromSeconds(5)));
        }
    }
}

static bool IsRunning(JsonElement caps) => caps.GetProperty("loaded").GetBoolean() && caps.GetProperty("started").GetBoolean();
static bool IsStopped(JsonElement caps) => !caps.GetProperty("loaded").GetBoolean() && !caps.GetProperty("started").GetBoolean();
