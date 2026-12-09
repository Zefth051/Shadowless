namespace Shadowless;

// The linked replay engine uses this Config type. The app's persisted Config
// remains in its own assembly. Each replay start gets a fresh normalized copy.
public sealed record Config
{
    public int BufferSeconds { get; init; } = 300;
    public int MaxReplaySizeMb { get; init; }
    public int FrameRate { get; init; } = 60;
    public int BitrateMbps { get; init; }
    public bool InstantClipEnabled { get; init; } = true;
    internal string CaptureMode => "replay";
    public string Codec { get; set; } = "h264"; // OBS can select an effective codec.
    public int MonitorIndex { get; init; }
    public string RecordingResolution { get; init; } = "source";
    public string CaptureSource { get; init; } = "desktop";
    public string DesktopCaptureMethod { get; init; } = "auto";
    public string GpuPreference { get; init; } = "auto";
    public string? Gpu { get; init; }
    public bool WindowsGraphicsCaptureReady { get; init; }

    public bool CaptureSystemAudio { get; init; } = true;
    public int SystemAudioVolume { get; init; } = 100;
    public bool SystemAudioMuted { get; init; }
    public string SystemAudioDeviceId { get; init; } = "";
    public bool CaptureMicrophone { get; init; }
    public int MicrophoneVolume { get; init; } = 100;
    public bool MicrophoneMuted { get; init; }
    public int MicrophoneBoostDb { get; init; }
    public string MicrophoneDeviceId { get; init; } = "";
    public int AudioBitrateKbps { get; init; } = 192;
    public string AudioCodec { get; init; } = "aac";
    public bool SeparateAudioTracks { get; init; }
    public string AudioRoutingMode { get; init; } = "simple";
    public List<ProcessAudioRoute> ProcessAudioRoutes { get; init; } = [];
    public int AdvancedMicrophoneTrack { get; init; } = 1;

    public bool CaptureOverlaysEnabled { get; init; }
    public List<CaptureOverlay> CaptureOverlays { get; init; } = [];
    public required string OutputDirectory { get; init; }
    public string? ObsConfigDirectory { get; init; }
    public string? ObsPluginCacheRoot { get; init; }
    public string ObsLocale { get; init; } = "en-US";

    internal bool SupportsLiveDeviceAudio =>
        CaptureSource == "desktop" && AudioRoutingMode == "simple" && !SeparateAudioTracks;

    internal int AdvancedSystemAudioTrack => !CaptureSystemAudio ? 0 : Enumerable.Range(1, 6)
        .FirstOrDefault(track => (!CaptureMicrophone || track != AdvancedMicrophoneTrack) &&
            !ProcessAudioRoutes.Any(route => route.Enabled && route.Track == track));

    internal Config WithMixedAudio() => this with { AudioRoutingMode = "simple", SeparateAudioTracks = false };
    internal Config WithoutSystemAudio() => this with { CaptureSystemAudio = false };

    internal Config Normalize()
    {
        var routes = new Dictionary<string, ProcessAudioRoute>(StringComparer.OrdinalIgnoreCase);
        foreach (ProcessAudioRoute? route in ProcessAudioRoutes ?? [])
        {
            string executable = NormalizeExecutableName(route?.Executable);
            if (executable.Length > 0 && route is { Track: >= 1 and <= 6 })
                routes.TryAdd(executable, route with { Executable = executable });
        }

        string locale = ObsLocale?.Trim() ?? "";
        if (locale.Length is 0 or > 32 || locale.Any(c => !char.IsAsciiLetterOrDigit(c) && c != '-'))
            throw new ArgumentException("Expected an OBS locale such as en-US.");

        string method = DesktopCaptureMethod?.Trim().ToLowerInvariant() ?? "";
        if (method is not ("auto" or "wgc" or "dxgi"))
            throw new ArgumentException("Expected desktopCaptureMethod auto, wgc, or dxgi.");
        string gpu = (Gpu ?? GpuPreference)?.Trim().ToLowerInvariant() ?? "";
        if (gpu != "auto" && !IsGpuIdentity(gpu) && !(Gpu is null && Shadowless.GpuPreference.IsLegacy(gpu)))
            throw new ArgumentException("Expected gpu Automatic (auto) or a capture GPU identity.");

        return this with
        {
            BufferSeconds = AllowedValue(BufferSeconds, [15, 30, 60, 120, 300, 600, 900], 300),
            MaxReplaySizeMb = AllowedValue(MaxReplaySizeMb, [0, 250, 500, 1000, 2000, 5000, 10000], 0),
            FrameRate = AllowedValue(FrameRate, [30, 60, 120, 144, 240], 60),
            BitrateMbps = Math.Clamp(BitrateMbps, 0, 100),
            Codec = AllowedText(Codec, ["h264", "hevc", "av1"], "h264"),
            MonitorIndex = Math.Clamp(MonitorIndex, 0, 63),
            RecordingResolution = AllowedText(RecordingResolution, ["source", "720p", "1080p", "1440p", "2160p"], "source"),
            CaptureSource = AllowedText(CaptureSource, ["desktop", "game"], "desktop"),
            DesktopCaptureMethod = method,
            GpuPreference = gpu,
            SystemAudioVolume = Math.Clamp(SystemAudioVolume, 0, 100),
            SystemAudioDeviceId = NormalizeIdentifier(SystemAudioDeviceId),
            MicrophoneVolume = Math.Clamp(MicrophoneVolume, 0, 100),
            MicrophoneBoostDb = Math.Clamp(MicrophoneBoostDb, 0, 20),
            MicrophoneDeviceId = NormalizeIdentifier(MicrophoneDeviceId),
            AudioBitrateKbps = Math.Clamp(AudioBitrateKbps, 64, 512),
            AudioCodec = AllowedText(AudioCodec, ["aac", "opus"], "aac"),
            AudioRoutingMode = AllowedText(AudioRoutingMode, ["simple", "advanced"], "simple"),
            AdvancedMicrophoneTrack = AdvancedMicrophoneTrack is >= 1 and <= 6 ? AdvancedMicrophoneTrack : 1,
            ProcessAudioRoutes = routes.Values.OrderBy(route => route.Executable, StringComparer.OrdinalIgnoreCase).ToList(),
            CaptureOverlays = CaptureOverlay.Normalize(CaptureOverlays),
            OutputDirectory = NormalizeDirectory(OutputDirectory),
            ObsConfigDirectory = ObsConfigDirectory is null ? null : NormalizeDirectory(ObsConfigDirectory),
            ObsPluginCacheRoot = ObsPluginCacheRoot is null ? null : NormalizeDirectory(ObsPluginCacheRoot),
            ObsLocale = locale,
        };
    }

    private static bool IsGpuIdentity(string value)
    {
        string[] parts = value.Split(':');
        return parts is ["pci", { Length: 4 }, { Length: 4 }, { Length: 8 }, { Length: 64 }] &&
            parts.Skip(1).All(part => part.All(char.IsAsciiHexDigit));
    }

    internal static string NormalizeExecutableName(string? value)
    {
        string name = Path.GetFileName((value?.Trim().Trim('"') ?? "").Replace('/', '\\')).Trim();
        if (name.Length is 0 or > 260 || name.IndexOfAny(Path.GetInvalidFileNameChars()) >= 0)
            return "";
        string extension = Path.GetExtension(name);
        if (extension.Length == 0)
            name += ".exe";
        else if (!extension.Equals(".exe", StringComparison.OrdinalIgnoreCase))
            return "";
        return name.ToLowerInvariant();
    }

    private static int AllowedValue(int value, int[] allowed, int fallback) =>
        allowed.Contains(value) ? value : fallback;

    private static string AllowedText(string? value, string[] allowed, string fallback)
    {
        string text = value?.Trim().ToLowerInvariant() ?? "";
        return allowed.Contains(text, StringComparer.Ordinal) ? text : fallback;
    }

    private static string NormalizeIdentifier(string? value)
    {
        string text = value?.Trim() ?? "";
        return text.Length <= 1024 ? text : "";
    }

    private static string NormalizeDirectory(string? value)
    {
        string path = value?.Trim() ?? "";
        if (path.Length is 0 or > 1024 || !Path.IsPathFullyQualified(path))
            throw new ArgumentException("Expected an absolute capture directory.");
        return Path.GetFullPath(path);
    }
}

public sealed record ProcessAudioRoute
{
    public string Executable { get; init; } = "";
    public int Track { get; init; } = 1;
    public bool Enabled { get; init; } = true;
}
