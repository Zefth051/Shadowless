using System.IO;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text;

namespace Shadowless;

internal static class GpuPreference
{
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate void AdapterCallback(uint index, nint name, uint vendor, uint device,
        uint subsystem, ulong luid, ulong dedicatedMemory);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate void DisplayCallback(uint index, nint monitor, nint name);

    [DllImport("ShadowlessObsBridge.dll", CallingConvention = CallingConvention.Cdecl)]
    private static extern int shadowless_enum_capture_adapters(AdapterCallback adapter, DisplayCallback display);

    [DllImport("ShadowlessObsBridge.dll", CallingConvention = CallingConvention.Cdecl)]
    internal static extern int shadowless_get_render_adapter_luid(nint device, out ulong luid);

    internal static IReadOnlyList<CaptureAdapter> Enumerate()
    {
        var adapters = new Dictionary<uint, CaptureAdapter>();
        try
        {
            int result = shadowless_enum_capture_adapters(
                (index, name, vendor, device, subsystem, luid, memory) =>
                    adapters.Add(index, new(index, Marshal.PtrToStringUni(name)!, vendor,
                        device, subsystem, luid, memory, [])),
                (index, monitor, name) =>
                    adapters[index].Displays.Add(new(monitor, Marshal.PtrToStringUni(name)!)));
            if (result >= 0)
                return adapters.Values.OrderBy(adapter => adapter.Index).ToArray();
            Log.Write($"DXGI adapter enumeration failed (0x{result:x8}).");
        }
        catch (Exception exception) when (exception is DllNotFoundException or
            EntryPointNotFoundException or BadImageFormatException)
        {
            Log.Write($"DXGI adapter enumeration unavailable: {exception.Message}");
        }
        return [];
    }

    /// <summary>"pci:vvvv:dddd:ssssssss:" of a saved identity, or empty when it is not one.</summary>
    internal static string IdentityFamily(string identity)
    {
        int cut = identity.LastIndexOf(':');
        return cut > 0 && identity.StartsWith("pci:", StringComparison.OrdinalIgnoreCase) ? identity[..(cut + 1)] : "";
    }

    internal static bool IsLegacy(string preference) => preference is "high-performance" or "power-saving";

    internal static CaptureAdapter? Resolve(IReadOnlyList<CaptureAdapter> adapters,
        string preference, nint monitor)
    {
        if (preference == "auto")
            return adapters.FirstOrDefault(adapter => adapter.Displays.Any(display => display.Handle == monitor))
                ?? adapters.FirstOrDefault();

        CaptureAdapter[] matches = adapters.Where(adapter =>
            string.Equals(adapter.Identity, preference, StringComparison.OrdinalIgnoreCase)).ToArray();
        if (matches.Length == 0)
        {
            // A driver update may rename the adapter, which changes only the name hash. The same vendor, device and
            // subsystem is the same hardware model: accept it only when exactly one adapter has that family. Two or
            // more (identical boards) fall through to gpu-ambiguous; none stays gpu-unavailable. The caller reports
            // the new identity so the saved setting is refreshed.
            string family = IdentityFamily(preference);
            if (family.Length > 0)
                matches = adapters.Where(adapter =>
                    adapter.Identity.StartsWith(family, StringComparison.OrdinalIgnoreCase)).ToArray();
        }
        return matches.Length switch
        {
            1 => matches[0],
            0 => throw new CaptureSelectionException("gpu-unavailable",
                "The selected capture GPU is unavailable. Reconnect it or choose Automatic."),
            _ => throw new CaptureSelectionException("gpu-ambiguous",
                "Multiple capture GPUs match the saved identity. Choose Automatic."),
        };
    }

    [DllImport("ShadowlessObsBridge.dll", CallingConvention = CallingConvention.Cdecl)]
    private static extern int shadowless_get_high_performance_adapter_index();

    [DllImport("ShadowlessObsBridge.dll", CallingConvention = CallingConvention.Cdecl)]
    private static extern int shadowless_get_power_saving_adapter_index();

    [DllImport("ShadowlessObsBridge.dll", CallingConvention = CallingConvention.Cdecl)]
    private static extern int shadowless_get_monitor_adapter_index(nint monitor);

    internal static int MonitorAdapterIndex(nint monitor)
    {
        try
        {
            return shadowless_get_monitor_adapter_index(monitor);
        }
        catch (Exception exception) when (exception is DllNotFoundException or
            EntryPointNotFoundException or BadImageFormatException)
        {
            Log.Write($"Display adapter detection unavailable; preserving capture selection: {exception.Message}");
            return -1;
        }
    }

    internal static uint AdapterIndex(string preference)
    {
        try
        {
            int index = preference == "power-saving"
                ? shadowless_get_power_saving_adapter_index()
                : shadowless_get_high_performance_adapter_index();
            if (index >= 0)
            {
                Log.Write($"GPU preference: {preference} adapter index={index}.");
                return (uint)index;
            }

            Log.Write($"GPU preference: {preference} adapter unavailable; using adapter 0.");
        }
        catch (Exception exception)
        {
            Log.Write(
                $"GPU preference {preference} detection failed; using adapter 0: " +
                exception.Message);
        }

        return 0;
    }
}

internal sealed record CaptureDisplay(nint Handle, string Name);

internal sealed record CaptureAdapter(uint Index, string Name, uint VendorId, uint DeviceId,
    uint SubsystemId, ulong Luid, ulong DedicatedMemory, List<CaptureDisplay> Displays)
{
    internal string Identity { get; } = $"pci:{VendorId:x4}:{DeviceId:x4}:{SubsystemId:x8}:" +
        Convert.ToHexStringLower(SHA256.HashData(Encoding.UTF8.GetBytes(Name.Trim().ToUpperInvariant())));

    // UMA drivers can report some reserved VRAM. This is a display hint only.
    internal string Kind => DedicatedMemory >= 512UL * 1024 * 1024 ? "discrete" : "integrated";
}

internal sealed class CaptureSelectionException(string code, string message) : InvalidOperationException(message)
{
    internal string Code { get; } = code;
}

internal static class MonitorCapturePolicy
{
    internal const long Auto = 0;
    internal const long Dxgi = 1;
    internal const long Wgc = 2;

    internal static string Name(long method) => method switch { Dxgi => "dxgi", Wgc => "wgc", _ => "auto" };

    // A fallback is eligible only if we verified support and monitor compatibility.
    internal static IReadOnlyList<long> Resolve(string requested, bool dxgi, bool wgc, bool preferWgc)
    {
        if (requested == "dxgi" && dxgi) return [Dxgi];
        if (requested == "wgc" && wgc) return [Wgc];
        if (requested == "auto")
        {
            if (dxgi && wgc) return preferWgc ? [Wgc, Dxgi] : [Dxgi, Wgc];
            if (dxgi) return [Dxgi];
            if (wgc) return [Wgc];
        }

        throw new CaptureSelectionException("capture-method-unavailable", requested switch
        {
            "dxgi" => "Desktop Duplication is unavailable for this display on the selected capture GPU. Choose Automatic or use the display's GPU.",
            "wgc" => "Windows Graphics Capture is unavailable. Choose Automatic.",
            _ => "No supported Windows capture method can use the selected display on this GPU.",
        });
    }
}

internal static class ObsCaptureProbe
{
    internal const string SourceId = "monitor_capture";

    [DllImport(ObsNative.Library, CallingConvention = CallingConvention.Cdecl)]
    private static extern nint gs_get_device_obj();

    [DllImport(ObsNative.Library, CallingConvention = CallingConvention.Cdecl)]
    private static extern int gs_duplicator_get_monitor_index(nint monitor);

    [DllImport(ObsNative.Library, CallingConvention = CallingConvention.Cdecl)]
    private static extern nint obs_get_source_properties([MarshalAs(UnmanagedType.LPUTF8Str)] string id);

    [DllImport(ObsNative.Library, CallingConvention = CallingConvention.Cdecl)]
    private static extern nint obs_properties_get(nint properties, [MarshalAs(UnmanagedType.LPUTF8Str)] string name);

    [DllImport(ObsNative.Library, CallingConvention = CallingConvention.Cdecl)]
    private static extern void obs_properties_destroy(nint properties);

    [DllImport(ObsNative.Library, CallingConvention = CallingConvention.Cdecl)]
    private static extern nuint obs_property_list_item_count(nint property);

    [DllImport(ObsNative.Library, CallingConvention = CallingConvention.Cdecl)]
    private static extern long obs_property_list_item_int(nint property, nuint index);

    [DllImport(ObsNative.Library, CallingConvention = CallingConvention.Cdecl)]
    [return: MarshalAs(UnmanagedType.I1)]
    private static extern bool obs_property_list_item_disabled(nint property, nuint index);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate int WinRtCaptureSupported(); // Win32 BOOL

    internal static ulong? RendererLuid()
    {
        ObsNative.obs_enter_graphics();
        try
        {
            return GpuPreference.shadowless_get_render_adapter_luid(gs_get_device_obj(), out ulong luid) >= 0
                ? luid : null;
        }
        finally { ObsNative.obs_leave_graphics(); }
    }

    internal static bool CanDuplicate(nint monitor)
    {
        ObsNative.obs_enter_graphics();
        try { return monitor != 0 && gs_duplicator_get_monitor_index(monitor) >= 0; }
        finally { ObsNative.obs_leave_graphics(); }
    }

    internal static IReadOnlyList<string> ReadMethods()
    {
        nint properties = obs_get_source_properties(SourceId);
        if (properties == 0) return [];

        var methods = new List<string>();
        try
        {
            nint method = obs_properties_get(properties, "method");
            if (method == 0) return [];
            for (nuint index = 0; index < obs_property_list_item_count(method); index++)
            {
                long id = obs_property_list_item_int(method, index);
                if (id is < MonitorCapturePolicy.Auto or > MonitorCapturePolicy.Wgc ||
                    obs_property_list_item_disabled(method, index)) continue;
                if (id == MonitorCapturePolicy.Wgc && !WinRtAvailable(AppContext.BaseDirectory)) continue;
                methods.Add(MonitorCapturePolicy.Name(id));
            }
            return methods;
        }
        finally { obs_properties_destroy(properties); }
    }

    internal static bool WinRtAvailable(string runtimeDirectory)
    {
        if (!NativeLibrary.TryLoad(Path.Combine(runtimeDirectory, "libobs-winrt.dll"),
            typeof(ObsCaptureProbe).Assembly, DllImportSearchPath.UseDllDirectoryForDependencies |
            DllImportSearchPath.SafeDirectories, out nint module)) return false;
        try
        {
            // The pinned monitor plugin calls these imports directly while ticking.
            string[] exports = ["supported", "cursor_toggle_supported", "init_monitor", "free",
                "active", "get_color_space", "render", "width", "height"];
            return exports.All(name => NativeLibrary.TryGetExport(module, "winrt_capture_" + name, out _)) &&
                Marshal.GetDelegateForFunctionPointer<WinRtCaptureSupported>(
                    NativeLibrary.GetExport(module, "winrt_capture_supported"))() != 0;
        }
        finally { NativeLibrary.Free(module); }
    }
}
