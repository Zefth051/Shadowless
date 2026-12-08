//! Capture settings expressible through the existing EngineHost replay protocol.
use contracts::{
    resolve_value, CaptureCapabilities, CaptureConfig, EffectiveCapture, Range, Resolution,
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
    CaptureCapabilities {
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
