using System.Text.Json;

namespace Shadowless.EngineHost;

public static partial class Program
{
    private static async Task<int> RunProtocolQaAsync()
    {
        using var engine = new FakeEngine(new Version(10, 0, 19045));
        var protocol = new ProtocolSession(engine);
        long connection = 1;
        string directory = Path.GetTempPath();
        var settings = new { outputDirectory = directory };

        bool failures = false;
        void Check(string name, bool passed)
        {
            Console.WriteLine($"{(passed ? "PASS" : "FAIL")} {name}");
            failures |= !passed;
        }

        async Task<JsonElement> Ask(object request)
        {
            JsonElement reply = default;
            int replies = 0;
            await protocol.HandleAsync(JsonSerializer.Serialize(request, WireJson), connection, () => Array.Empty<object>(), message =>
            {
                reply = JsonSerializer.SerializeToElement(message, WireJson);
                replies++;
                return Task.CompletedTask;
            });
            if (replies != 1)
                throw new InvalidOperationException($"Expected one reply, got {replies}.");
            return reply;
        }

        static bool Event(JsonElement reply, string expected, long id) =>
            reply.GetProperty("ev").GetString() == expected &&
            reply.GetProperty("id").GetInt64() == id;

        static bool Error(JsonElement reply, string expected, long id) =>
            Event(reply, "error", id) && reply.GetProperty("code").GetString() == expected;

        Check("save while stopped", Error(await Ask(new { cmd = "replay-save", id = 1 }), "replay-disabled", 1));
        Check("reject missing settings", Error(await Ask(new { cmd = "replay-start", id = 2 }), "invalid-settings", 2));
        Check("reject relative output path", Error(await Ask(new { cmd = "replay-start", id = 3,
            settings = new { outputDirectory = "relative" } }), "invalid-settings", 3));
        Check("reject nonnumeric request ID",
            (await Ask(new { cmd = "replay-stop", id = "bad" })).GetProperty("code").GetString() == "invalid-request-id");

        JsonElement started = await Ask(new { cmd = "replay-start", id = 4, generation = 0, settings });
        long generation = started.GetProperty("generation").GetInt64();
        Check("start reply and session generation", Event(started, "replay-start", 4) && generation == 1);
        Check("start cannot replace an active session",
            Error(await Ask(new { cmd = "replay-start", id = 5, generation, settings }), "already-running", 5));
        Check("save acceptance", Event(await Ask(new { cmd = "replay-save", id = 6, generation }), "replay-save", 6));
        Check("second save rejected while pending",
            Error(await Ask(new { cmd = "replay-save", id = 7, generation }), "save-pending", 7));

        JsonElement status = await Ask(new { cmd = "status", id = 42 });
        JsonElement replay = status.GetProperty("replay");
        JsonElement save = replay.GetProperty("save");
        Check("status correlates the request and the pending save",
            Event(status, "status", 42) && status.GetProperty("lastRequestId").GetInt64() == 7 &&
            replay.GetProperty("state").GetString() == "active" && replay.GetProperty("savePending").GetBoolean() &&
            save.GetProperty("id").GetInt64() == 6 && save.GetProperty("gameExecutable").GetString() == "fixture.exe" &&
            save.GetProperty("path").ValueKind == JsonValueKind.Null);

        string clip = Path.Combine(directory, "fixture.mp4");
        engine.CompleteSave(clip);
        engine.ClientDisconnected();
        connection++;
        status = await Ask(new { cmd = "status", id = 43 });
        replay = status.GetProperty("replay");
        save = replay.GetProperty("save");
        Check("completed result survives reconnect",
            status.GetProperty("connection").GetInt64() == 2 && status.GetProperty("generation").GetInt64() == generation &&
            !replay.GetProperty("savePending").GetBoolean() && save.GetProperty("id").GetInt64() == 6 &&
            save.GetProperty("state").GetString() == "completed" && save.GetProperty("path").GetString() == clip);
        Check("duplicate save rejected across reconnect",
            Error(await Ask(new { cmd = "replay-save", id = 6, generation }), "duplicate-or-old-request", 6));

        bool lostReply = false;
        try
        {
            await protocol.HandleAsync("""{"cmd":"replay-save","id":8,"generation":1}""", connection,
                () => Array.Empty<object>(), _ => throw new IOException("fixture disconnected before reply"));
        }
        catch (IOException) { lostReply = true; }
        engine.ClientDisconnected();
        connection++;
        Check("lost acceptance cannot submit the same save again",
            lostReply && Error(await Ask(new { cmd = "replay-save", id = 8, generation }), "duplicate-or-old-request", 8));
        Check("stop reply", Event(await Ask(new { cmd = "replay-stop", id = 9, generation }), "replay-stop", 9));
        replay = (await Ask(new { cmd = "status" })).GetProperty("replay");
        save = replay.GetProperty("save");
        Check("stop settles the pending save",
            replay.GetProperty("state").GetString() == "stopped" && !replay.GetProperty("savePending").GetBoolean() &&
            save.GetProperty("id").GetInt64() == 8 && save.GetProperty("state").GetString() == "failed" &&
            save.GetProperty("error").GetProperty("code").GetString() == "replay-stopped");
        Check("stop is idempotent", Event(await Ask(new { cmd = "replay-stop", id = 10, generation }), "replay-stop", 10));

        started = await Ask(new { cmd = "replay-start", id = 11, generation,
            settings = new { outputDirectory = directory, captureSource = "game" } });
        long nextGeneration = started.GetProperty("generation").GetInt64();
        Check("restart advances generation", Event(started, "replay-start", 11) && nextGeneration == generation + 1);
        Check("old generation cannot stop the replacement",
            Error(await Ask(new { cmd = "replay-stop", id = 12, generation }), "stale-generation", 12));
        JsonElement waiting = (await Ask(new { cmd = "status" })).GetProperty("replay");
        Check("game detector reports waiting and clears the previous save",
            waiting.GetProperty("state").GetString() == "waiting-for-hook" &&
            waiting.GetProperty("save").ValueKind == JsonValueKind.Null &&
            Error(await Ask(new { cmd = "replay-save", id = 13, generation = nextGeneration }), "waiting-for-hook", 13));
        Check("clean final stop", Event(await Ask(new { cmd = "replay-stop", id = 14, generation = nextGeneration }), "replay-stop", 14));

        Console.WriteLine("NOT RUN real OBS replay start/save/stop (requires an interactive Windows GPU fixture)");
        return failures ? 1 : 0;
    }
}
