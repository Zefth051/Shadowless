namespace Shadowless.EngineHost;

public static partial class Program
{
    private static bool RunGpuQa()
    {
        bool passed = true;
        void Check(string name, bool condition)
        {
            Console.WriteLine($"{(condition ? "PASS" : "FAIL")} {name}");
            passed &= condition;
        }

        static bool HasError(string code, Action resolve)
        {
            try { resolve(); }
            catch (CaptureSelectionException exception) { return exception.Code == code; }
            return false;
        }

        var discrete = new CaptureAdapter(0, "Discrete", 0x10de, 0x1000, 1, 100, 1024L * 1024 * 1024, []);
        var integrated = new CaptureAdapter(1, "Integrated", 0x8086, 0x1000, 2, 200, 128L * 1024 * 1024,
            [new(42, "Display")]);
        CaptureAdapter[] adapters = [discrete, integrated];
        Check("Automatic selects the display owner", GpuPreference.Resolve(adapters, "auto", 42) == integrated);
        Check("Automatic uses DXGI order when ownership is unknown", GpuPreference.Resolve(adapters, "auto", 99) == discrete);
        var renamed = new CaptureAdapter(0, "Discrete (renamed by a driver update)", discrete.VendorId, discrete.DeviceId,
            discrete.SubsystemId, 400, discrete.DedicatedMemory, []);
        Check("A renamed adapter is found again by vendor, device and subsystem when unique",
            GpuPreference.Resolve([integrated, renamed], discrete.Identity, 42) == renamed);
        var renamedTwin = renamed with { Index = 2, Name = "Another name", Luid = 500 };
        Check("A renamed adapter with an identical-model twin stays ambiguous", HasError("gpu-ambiguous",
            () => GpuPreference.Resolve([integrated, renamed, renamedTwin], discrete.Identity, 42)));
        Check("A different subsystem is never matched by family", HasError("gpu-unavailable",
            () => GpuPreference.Resolve([new CaptureAdapter(0, "Discrete", discrete.VendorId, discrete.DeviceId,
                9, 100, discrete.DedicatedMemory, [])], discrete.Identity, 42)));
        Check("An exact identity wins over a same-family neighbour",
            GpuPreference.Resolve([renamed, discrete], discrete.Identity, 42) == discrete);
        Check("Non-PCI preferences have no family", GpuPreference.IdentityFamily("high-performance") == "");
        Check("Automatic can delegate to OBS without an adapter catalog", GpuPreference.Resolve([], "auto", 42) is null);
        Check("Explicit GPU ignores display affinity", GpuPreference.Resolve(adapters, discrete.Identity, 42) == discrete);
        var reordered = new CaptureAdapter(1, discrete.Name, discrete.VendorId, discrete.DeviceId,
            discrete.SubsystemId, 300, discrete.DedicatedMemory, []);
        Check("Stable identity survives index and LUID changes",
            GpuPreference.Resolve([integrated with { Index = 0 }, reordered], discrete.Identity, 42) == reordered);
        Check("Different subsystems have different identities",
            discrete.Identity != new CaptureAdapter(0, discrete.Name, discrete.VendorId, discrete.DeviceId,
                3, discrete.Luid, discrete.DedicatedMemory, []).Identity);
        Check("Stale identity has a typed error", HasError("gpu-unavailable",
            () => GpuPreference.Resolve([integrated], discrete.Identity, 42)));
        Check("Identical boards are ambiguous", HasError("gpu-ambiguous",
            () => GpuPreference.Resolve([discrete, reordered], discrete.Identity, 42)));

        Check("Auto can fall back from DXGI to supported WGC",
            MonitorCapturePolicy.Resolve("auto", true, true, false).SequenceEqual(new[] { 1L, 2L }));
        Check("Auto can use WGC for a cross-adapter display",
            MonitorCapturePolicy.Resolve("auto", false, true, false).SequenceEqual(new[] { 2L }));
        Check("Auto uses DXGI if WGC is unavailable",
            MonitorCapturePolicy.Resolve("auto", true, false, true).SequenceEqual(new[] { 1L }));
        Check("Explicit methods do not include a fallback",
            MonitorCapturePolicy.Resolve("dxgi", true, true, true).SequenceEqual(new[] { 1L }) &&
            MonitorCapturePolicy.Resolve("wgc", true, true, false).SequenceEqual(new[] { 2L }));
        Check("Explicit incompatible methods are rejected",
            HasError("capture-method-unavailable", () => MonitorCapturePolicy.Resolve("dxgi", false, true, true)) &&
            HasError("capture-method-unavailable", () => MonitorCapturePolicy.Resolve("wgc", true, false, false)));

        var defaults = new Config { OutputDirectory = Path.GetTempPath() };
        Check("Host defaults to Automatic", defaults.Normalize() is { GpuPreference: "auto", DesktopCaptureMethod: "auto" });
        Check("Host preserves explicit settings through normalization",
            (defaults with { Gpu = discrete.Identity, DesktopCaptureMethod = "wgc" }).Normalize() is
                { DesktopCaptureMethod: "wgc" } selection && selection.GpuPreference == discrete.Identity);
        return passed;
    }
}
