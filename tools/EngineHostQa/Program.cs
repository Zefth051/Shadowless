using System.Diagnostics;
using System.IO.Pipes;
using System.Security.Principal;
using System.Text;
using System.Text.Json;

// Protocol/lifecycle QA for Shadowless.EngineHost against its FAKE engine. Runs the host as a real child process.
// usage: EngineHostQa --host <path to Shadowless.EngineHost.dll>
// Proves: hello/caps over a current-user-only named pipe, malformed/oversized handling, reconnect keeps state, single instance, DACL readback, clean shutdown.
// Does NOT prove: anything about the real OBS engine (not linked yet).
string host = args.Length >= 2 && args[0] == "--host" ? args[1] : Path.GetFullPath("src/Shadowless.EngineHost/bin/Release/net10.0-windows/Shadowless.EngineHost.dll");   // default: run from the repo root after `dotnet build src/Shadowless.EngineHost -c Release`
if (!File.Exists(host)) { Console.Error.WriteLine("host dll not found: " + host); return 2; }
string pipe = "shadowless-qa-" + Guid.NewGuid().ToString("N");
int failures = 0;
void Check(string name, bool ok, string detail = "") { Console.WriteLine($"{(ok ? "PASS" : "FAIL")} {name} {detail}"); if (!ok) failures++; }

Process Start(string name) => Process.Start(new ProcessStartInfo("dotnet", $"\"{host}\" --pipe {name}") { RedirectStandardError = true, RedirectStandardOutput = true, UseShellExecute = false })!;
async Task<(NamedPipeClientStream s, StreamReader r)> Connect()
{
    var s = new NamedPipeClientStream(".", pipe, PipeDirection.InOut, PipeOptions.Asynchronous | PipeOptions.CurrentUserOnly);
    await s.ConnectAsync(15000);
    return (s, new StreamReader(s, Encoding.UTF8));
}
async Task<JsonElement> Ask(NamedPipeClientStream s, StreamReader r, string json)
{
    await s.WriteAsync(Encoding.UTF8.GetBytes(json + "\n")); await s.FlushAsync();
    string? line = await r.ReadLineAsync().WaitAsync(TimeSpan.FromSeconds(10));
    return JsonDocument.Parse(line ?? throw new IOException("closed")).RootElement.Clone();
}

using var overall = new CancellationTokenSource(TimeSpan.FromMinutes(2));
overall.Token.Register(() => { Console.WriteLine("FAIL overall QA timeout"); Environment.Exit(1); });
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
    Check("wrong protocol version rejected", (await Ask(c1, r1, "{\"cmd\":\"hello\",\"v\":99}")).GetProperty("code").GetString() == "version");
    var acl = await Ask(c1, r1, "{\"cmd\":\"acl\"}");
    string me = WindowsIdentity.GetCurrent().User!.Value;
    var sids = acl.GetProperty("entries").EnumerateArray().Select(e => (sid: e.GetProperty("sid").GetString()!, type: e.GetProperty("type").GetString()!)).ToList();
    string[] broad = { "S-1-1-0", "S-1-5-11", "S-1-5-32-545", "S-1-5-32-544", "S-1-5-7" };   // Everyone, Authenticated Users, Users, Administrators, Anonymous
    Check("pipe DACL is exactly the current user (no Everyone/Users/Administrators/Anonymous)", sids.Count == 1 && sids[0].sid == me && sids[0].type == "Allow" && sids.All(x => !broad.Contains(x.sid)), string.Join(",", sids.Select(x => x.type + ":" + x.sid)));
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
    // single instance
    using Process second = Start(pipe);
    bool exited = second.WaitForExit(15000);
    Check("second host on the same pipe refuses to start", exited && second.ExitCode == 3, exited ? $"exit {second.ExitCode}" : "still running");
    if (!exited) second.Kill();
    Check("clean shutdown", (await Ask(c3, r3, "{\"cmd\":\"shutdown\"}")).GetProperty("ev").GetString() == "bye" && child.WaitForExit(15000) && child.ExitCode == 0, $"exit {(child.HasExited ? child.ExitCode : -1)}");
}
catch (Exception ex) { Check("no unexpected exception", false, ex.GetType().Name + ": " + ex.Message); if (!child.HasExited) child.Kill(); }
Console.WriteLine(failures == 0 ? "ENGINE HOST QA OK" : $"ENGINE HOST QA FAILED ({failures})");
return failures == 0 ? 0 : 1;
