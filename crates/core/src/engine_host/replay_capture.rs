//! Capture settings expressible through the existing EngineHost replay protocol.
use contracts::{
    resolve_value, CaptureCapabilities, CaptureConfig, EffectiveCapture, Gpu, Range, Resolution,
};
use serde_json::{json, Value};

const RESOLUTIONS: [(Resolution, &str); 4] = [
    (
        Resolution {
            width: 1280,
            height: 720,
        },
        "720p",
    ),
    (
        Resolution {
            width: 1920,
            height: 1080,
        },
        "1080p",
    ),
    (
        Resolution {
            width: 2560,
            height: 1440,
        },
        "1440p",
    ),
    (
        Resolution {
            width: 3840,
            height: 2160,
        },
        "2160p",
    ),
];

pub(super) fn capabilities(host: &Value, settings: &Value) -> CaptureCapabilities {
    if host["replay"] != true {
        return CaptureCapabilities::default();
    }
    let mut sources = Vec::new();
    if host["monitorCaptureMethod"].is_string() {
        sources.push("desktop".into());
    }
    if host["gameCapture"] == true {
        sources.push("game".into());
    }
    let mut caps = CaptureCapabilities {
        default_source: Some(
            settings["captureSource"]
                .as_str()
                .unwrap_or("desktop")
                .into(),
        ),
        sources,
        monitor_capture_method: host["monitorCaptureMethod"].as_str().map(str::to_owned),
        codecs: ["h264", "hevc", "av1"].map(str::to_owned).into(),
        containers: vec![container(settings).into()],
        fps: Some(Range { min: 30, max: 240 }),
        fps_values: vec![30, 60, 120, 144, 240],
        video_bitrate_kbps: Some(Range {
            min: 0,
            max: 100_000,
        }),
        video_bitrate_step: 1000,
        resolutions: RESOLUTIONS.iter().map(|&(size, _)| size).collect(),
        replay_secs: Some(Range { min: 15, max: 900 }),
        replay_secs_values: vec![15, 30, 60, 120, 300, 600, 900],
        size_limit_mb: vec![0, 250, 500, 1000, 2000, 5000, 10000],
        editable_output: true,
        ..Default::default()
    };
    if host["gpus"].is_array() {
        load_windows_capabilities(host, &mut caps);
    }
    caps
}

fn load_windows_capabilities(host: &Value, caps: &mut CaptureCapabilities) {
    fn string(value: &Value) -> Option<String> {
        value.as_str().map(str::to_owned)
    }
    fn strings(value: &Value) -> Vec<String> {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(string)
            .collect()
    }
    fn uint(value: &Value) -> u32 {
        value
            .as_u64()
            .and_then(|value| value.try_into().ok())
            .unwrap_or_default()
    }

    let windows = caps.windows.get_or_insert_with(Default::default);
    windows.capture_methods = strings(&host["captureMethods"]);
    windows.capture_methods_verified = host["captureMethodsVerified"] == true;
    windows.restart_required.gpu = host["restartRequired"]["gpu"] == true;
    windows.restart_required.capture_method = host["restartRequired"]["captureMethod"] == true;
    windows.render_adapter_id = string(&host["renderAdapter"]["id"]);
    windows.render_adapter_luid = string(&host["renderAdapter"]["luid"]);
    windows.active_capture_method = string(&host["activeCaptureMethod"]);
    windows.encoder_device = string(&host["encoderDevice"]);
    windows.active_encoder = string(&host["activeEncoder"]);

    for entry in host["gpus"].as_array().into_iter().flatten() {
        let (Some(id), Some(name), Some(luid), Some(kind)) = (
            string(&entry["identity"]),
            string(&entry["name"]),
            string(&entry["luid"]),
            string(&entry["kind"]),
        ) else {
            continue;
        };
        let selectable = entry["selectable"] == true;
        if selectable {
            caps.gpus.push(Gpu {
                id: id.clone(),
                name: name.clone(),
            });
        }
        windows.gpus.push(Default::default());
        let adapter = windows.gpus.last_mut().unwrap();
        adapter.id = id;
        adapter.name = name;
        adapter.vendor_id = uint(&entry["vendorId"]);
        adapter.device_id = uint(&entry["deviceId"]);
        adapter.subsystem_id = uint(&entry["subsystemId"]);
        adapter.luid = luid;
        adapter.kind = kind;
        adapter.owns_displays = strings(&entry["ownsDisplays"]);
        adapter.selectable = selectable;
    }
    if let Some(entries) = host["encoders"].as_array() {
        let encoders = windows.encoders.get_or_insert_with(Vec::new);
        for entry in entries {
            let (Some(id), Some(codec), Some(family)) = (
                string(&entry["id"]),
                string(&entry["codec"]),
                string(&entry["family"]),
            ) else {
                continue;
            };
            caps.encoders.push(id.clone());
            encoders.push(Default::default());
            let encoder = encoders.last_mut().unwrap();
            encoder.id = id;
            encoder.codec = codec;
            encoder.family = family;
        }
    }
}

fn container(settings: &Value) -> &'static str {
    if settings["audioCodec"]
        .as_str()
        .is_some_and(|s| s.eq_ignore_ascii_case("opus"))
    {
        "mkv"
    } else {
        "mp4"
    }
}

/// Apply overrides to the original host settings so existing launch options
/// like monitor index, OBS paths and desktop method still reach the host.
pub(super) fn prepare(
    settings: &mut Value,
    caps: &CaptureCapabilities,
    requested: &CaptureConfig,
) -> EffectiveCapture {
    let mut actual = CaptureConfig::default();
    let mut adjusted = Vec::new();
    if let Some(source) = &requested.source {
        if caps.supports_source(source) {
            settings["captureSource"] = json!(source);
        } else {
            adjusted.push("capture_source");
        }
    }
    // Windows adapter and method are passed through untouched: the host validates them at start and answers with a typed
    // error (gpu-unavailable, gpu-ambiguous, gpu-changed, capture-method-unavailable). An explicit choice is never
    // replaced here; an absent one leaves the launch options or Automatic in force.
    if let Some(gpu) = &requested.gpu {
        settings["gpu"] = json!(gpu);
    }
    if let Some(method) = &requested.capture_method {
        settings["desktopCaptureMethod"] = json!(method);
    }
    actual.gpu = settings["gpu"].as_str().filter(|v| *v != "auto").map(str::to_owned);
    actual.capture_method = settings["desktopCaptureMethod"].as_str().filter(|v| *v != "auto").map(str::to_owned);
    let source = settings["captureSource"].as_str().unwrap_or("desktop");
    actual.source = Some(if source == "game" { "game" } else { "desktop" }.into());
    if let Some(codec) = &requested.codec {
        settings["codec"] = json!(codec);
    }
    if let Some(root) = &requested.output_root {
        settings["outputDirectory"] = json!(root);
    }
    actual.output_root = settings["outputDirectory"].as_str().map(Into::into);
    actual.container = Some(container(settings).into());
    if requested.container.is_some() && requested.container != actual.container {
        adjusted.push("container");
    }

    if let Some(kbps) = requested.video_bitrate_kbps {
        let mbps = kbps.saturating_add(500).min(100_000) / 1000;
        settings["bitrateMbps"] = json!(mbps);
        if kbps != mbps * 1000 {
            adjusted.push("video_bitrate_kbps");
        }
        // Runtime bitrate can be adaptive or capped by the encoder.
    }
    if requested.native_resolution {
        settings["recordingResolution"] = json!("source");
    } else if let Some(size) = requested.resolution {
        if let Some(&(_, preset)) = RESOLUTIONS.iter().find(|&&(value, _)| value == size) {
            settings["recordingResolution"] = json!(preset);
        } else {
            settings["recordingResolution"] = json!("source");
            adjusted.push("resolution");
        }
    }
    actual.resolution = RESOLUTIONS
        .iter()
        .find_map(|&(size, preset)| (settings["recordingResolution"] == preset).then_some(size));
    actual.fps = number(
        settings,
        "frameRate",
        requested.fps,
        caps.fps,
        &caps.fps_values,
        60,
    );
    actual.replay_secs = number(
        settings,
        "bufferSeconds",
        requested.replay_secs,
        caps.replay_secs,
        &caps.replay_secs_values,
        300,
    );
    actual.size_limit_mb = number(
        settings,
        "maxReplaySizeMb",
        requested.size_limit_mb,
        Some(Range { min: 0, max: 10000 }),
        &caps.size_limit_mb,
        0,
    );
    for (key, saved, applied) in [
        ("fps", requested.fps, actual.fps),
        ("replay_secs", requested.replay_secs, actual.replay_secs),
        (
            "size_limit_mb",
            requested.size_limit_mb,
            actual.size_limit_mb,
        ),
    ] {
        if saved.is_some() && saved != applied {
            adjusted.push(key);
        }
    }
    EffectiveCapture {
        config: actual,
        adjusted,
    }
}

fn number(
    settings: &mut Value,
    host_key: &str,
    requested: Option<u32>,
    range: Option<Range>,
    values: &[u32],
    default: u32,
) -> Option<u32> {
    let range = range?;
    if let Some(value) = requested {
        let value = resolve_value(value, range, values);
        settings[host_key] = json!(value);
        Some(value)
    } else {
        let value = settings[host_key]
            .as_u64()
            .and_then(|v| u32::try_from(v).ok());
        Some(
            value
                .filter(|&v| range.contains(v) && values.contains(&v))
                .unwrap_or(default),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_host_capabilities_and_new_launch_settings_are_preserved() {
        let host = json!({"replay": true, "monitorCaptureMethod": "auto"});
        let mut settings = json!({"gpu": "auto", "desktopCaptureMethod": "wgc"});
        let caps = capabilities(&host, &settings);
        assert!(caps.windows.is_none());
        assert_eq!(caps.monitor_capture_method.as_deref(), Some("auto"));
        prepare(&mut settings, &caps, &CaptureConfig::default());
        assert_eq!(settings["gpu"], "auto");
        assert_eq!(settings["desktopCaptureMethod"], "wgc");
    }

    #[test]
    fn maps_gpu_and_encoder_details_without_persisting_luids_as_selectors() {
        let host = json!({
            "replay": true, "monitorCaptureMethod": "wgc",
            "gpus": [
                {"id": "integrated", "identity": "integrated", "name": "GPU 1", "vendorId": 32902,
                    "deviceId": 1, "subsystemId": 2, "luid": "0000000000000001", "kind": "integrated",
                    "ownsDisplays": ["DISPLAY1"], "selectable": true},
                {"id": "duplicate", "identity": "duplicate", "name": "GPU 2", "vendorId": 4318,
                    "deviceId": 3, "subsystemId": 4, "luid": "0000000000000002", "kind": "discrete",
                    "ownsDisplays": [], "selectable": false},
            ],
            "captureMethods": ["auto", "dxgi", "wgc"], "captureMethodsVerified": true,
            "restartRequired": {"gpu": true, "captureMethod": true},
            "renderAdapter": {"id": "integrated", "luid": "0000000000000001"},
            "activeCaptureMethod": "dxgi", "encoderDevice": "obs-managed", "activeEncoder": "qsv",
            "encoders": [{"id": "qsv", "codec": "h264", "family": "qsv"}],
        });
        let caps = capabilities(&host, &json!({}));
        assert_eq!(caps.gpus.len(), 1);
        assert_eq!(caps.gpus[0].id, "integrated");
        assert_eq!(caps.encoders, ["qsv"]);
        let windows = caps.windows.unwrap();
        assert_eq!(windows.gpus.len(), 2);
        assert_eq!(windows.gpus[0].owns_displays, ["DISPLAY1"]);
        assert_eq!(windows.gpus[0].vendor_id, 32902);
        assert_eq!(windows.gpus[1].kind, "discrete");
        assert!(!windows.gpus[1].selectable);
        assert_eq!(
            windows.render_adapter_luid.as_deref(),
            Some("0000000000000001")
        );
        assert_eq!(windows.capture_methods, ["auto", "dxgi", "wgc"]);
        assert!(windows.capture_methods_verified);
        assert!(windows.restart_required.gpu && windows.restart_required.capture_method);
        assert_eq!(windows.active_capture_method.as_deref(), Some("dxgi"));
        assert_eq!(windows.encoder_device.as_deref(), Some("obs-managed"));
        assert_eq!(windows.encoders.unwrap()[0].codec, "h264");
    }
}
