//! Capture capability discovery from the bundled GSR --info format.
use contracts::{
    CaptureCapabilities, CaptureConfig, EffectiveCapture, Gpu, Monitor, Range, Resolution,
};
use std::path::Path;

pub fn capture_capabilities(info: Option<&str>) -> CaptureCapabilities {
    let mut caps = CaptureCapabilities {
        default_source: Some("portal".into()),
        fps: Some(Range { min: 24, max: 240 }),
        video_bitrate_kbps: Some(Range {
            min: 0,
            max: 100_000,
        }),
        video_bitrate_step: 1,
        dimensions: Some(Range { min: 2, max: 8192 }),
        replay_secs: Some(Range { min: 5, max: 900 }),
        editable_output: true,
        private_output: true,
        ..Default::default()
    };
    let Some(info) = info else {
        caps.containers = ["mp4".into(), "mkv".into()].into();
        return caps;
    };
    let mut section = "";
    let mut vendor = None;
    let mut card = None;
    let mut x11 = false;
    for line in info.lines() {
        if let Some(name) = line.strip_prefix("section=") {
            section = name;
            continue;
        }
        match (section, line) {
            ("system_info", "display_server|x11") => x11 = true,
            ("gpu_info", line) => {
                if let Some(value) = line.strip_prefix("vendor|") {
                    vendor = label(value);
                } else if let Some(value) = line.strip_prefix("card_path|") {
                    card = label(value);
                }
            }
            ("video_codecs", encoder)
                if !encoder.is_empty()
                    && encoder.len() <= 64
                    && encoder
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_') =>
            {
                push_unique(&mut caps.encoders, encoder);
                if ["h264", "hevc", "av1"].contains(&encoder) {
                    push_unique(&mut caps.codecs, encoder);
                }
            }
            ("containers", container @ ("mp4" | "mkv")) => {
                push_unique(&mut caps.containers, container)
            }
            ("capture_options", source @ ("portal" | "window" | "focused")) => {
                push_unique(&mut caps.sources, source);
            }
            ("capture_options", line) => {
                if let Some((name, size)) = line.split_once('|') {
                    if let (Some(name), Some(resolution)) =
                        (monitor_name(name), Resolution::parse(size))
                    {
                        if !caps.monitors.iter().any(|m| m.id == name) {
                            caps.monitors.push(Monitor {
                                id: name.clone(),
                                name,
                                resolution,
                                primary: None,
                                selectable: false,
                            });
                        }
                    }
                }
            }
            _ => {}
        }
    }
    // On the direct X11 NVIDIA path, GSR uses NvFBC. All other monitor paths
    // require KMS, which Core does not invoke. The portal owns Wayland selection.
    if x11 && vendor.as_deref() == Some("nvidia") && !caps.monitors.is_empty() {
        push_unique(&mut caps.sources, "monitor");
        for (index, m) in caps.monitors.iter_mut().enumerate() {
            m.primary = Some(index == 0); // GSR's "screen" is the first monitor.
            m.selectable = true;
        }
        caps.default_source = Some(format!("monitor:{}", caps.monitors[0].id));
    } else if x11 && caps.supports_source("focused") {
        caps.default_source = Some("focused".into());
    }
    if let Some(id) = card {
        caps.gpus.push(Gpu {
            name: vendor.unwrap_or_else(|| id.clone()),
            id,
        });
    }
    caps
}

fn push_unique(values: &mut Vec<String>, value: &str) {
    if !values.iter().any(|v| v == value) {
        values.push(value.into());
    }
}

fn label(value: &str) -> Option<String> {
    (!value.is_empty() && value.len() <= 128 && !value.chars().any(char::is_control))
        .then(|| value.into())
}

fn monitor_name(value: &str) -> Option<String> {
    // Recorder source strings are composable. Only accept literal connector names here.
    (!value.is_empty()
        && !matches!(
            value,
            "screen" | "screen-direct" | "screen-direct-force" | "portal" | "focused" | "region"
        )
        && !value.starts_with("0x")
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')))
    .then(|| label(value))
    .flatten()
}

pub(crate) fn resolve(
    caps: &CaptureCapabilities,
    config: &CaptureConfig,
    output: &Path,
    replay_override: Option<u32>,
) -> EffectiveCapture {
    let mut actual = config.clone();
    let requested_source = config.source.as_deref();
    if !requested_source.is_some_and(|source| caps.supports_source(source)) {
        actual.source.clone_from(&caps.default_source);
    }
    let codec = config.codec.as_deref().unwrap_or("h264");
    actual.codec = Some(
        if caps.codecs.is_empty() || caps.codecs.iter().any(|v| v == codec) {
            codec.into()
        } else {
            caps.codecs
                .iter()
                .find(|v| *v == "h264")
                .unwrap_or(&caps.codecs[0])
                .clone()
        },
    );
    let container = config.container.as_deref().unwrap_or("mp4");
    actual.container = Some(
        if caps.containers.is_empty() || caps.containers.iter().any(|v| v == container) {
            container.into()
        } else {
            caps.containers[0].clone()
        },
    );
    let clamp = |value: u32, range: Option<Range>| range.map_or(value, |range| range.clamp(value));
    actual.fps = Some(clamp(config.fps.unwrap_or(30), caps.fps));
    actual.video_bitrate_kbps = Some(clamp(
        config.video_bitrate_kbps.unwrap_or(0),
        caps.video_bitrate_kbps,
    ));
    if let Some(resolution) = &mut actual.resolution {
        if let Some(range) = caps.dimensions {
            let even = |value| range.clamp(value) & !1;
            resolution.width = even(resolution.width);
            resolution.height = even(resolution.height);
        }
    } else if actual.source.as_deref() == Some("focused") {
        actual.resolution = Some(Resolution {
            width: 1920,
            height: 1080,
        });
    }
    actual.replay_secs = Some(
        replay_override
            .unwrap_or_else(|| clamp(config.replay_secs.unwrap_or(10), caps.replay_secs)),
    );
    actual.size_limit_mb = None;
    actual.output_root.get_or_insert_with(|| output.into());
    let mut adjusted = Vec::new();
    macro_rules! adjusted {
        ($($field:ident),+) => {$(
            if config.$field.is_some() && actual.$field != config.$field {
                adjusted.push(stringify!($field));
            }
        )+};
    }
    adjusted!(
        codec,
        container,
        fps,
        video_bitrate_kbps,
        resolution,
        replay_secs
    );
    if config.source.is_some() && config.source != actual.source {
        adjusted.push("capture_source");
    }
    if config.native_resolution && actual.resolution.is_some() {
        adjusted.push("resolution");
    }
    if config.size_limit_mb.is_some_and(|mb| mb > 0) {
        adjusted.push("size_limit_mb");
    }
    EffectiveCapture {
        config: actual,
        adjusted,
    }
}

pub(crate) fn is_codec_fallback(line: &str) -> bool {
    matches!(line,
        "gsr warning: selected video codec hevc is not supported by your hardware, trying h264 instead"
        | "gsr warning: selected video codec av1 is not supported by your hardware, trying h264 instead"
    )
}

pub(crate) fn observe_fallback(event: &contracts::Event, effective: &mut EffectiveCapture) -> bool {
    if matches!(event, contracts::Event::Diagnostic(line) if is_codec_fallback(line))
        && effective.config.codec.as_deref() != Some("h264")
    {
        effective.config.codec = Some("h264".into());
        if !effective.adjusted.contains(&"codec") {
            effective.adjusted.push("codec");
        }
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use contracts::Event;

    const INFO: &str = "section=system_info
display_server|x11
section=gpu_info
vendor|nvidia
card_path|/dev/dri/card1
section=video_codecs
h264
av1_vulkan
section=video_yuv444
av1
section=containers
mp4
mkv
webm
section=capture_options
window
focused
DP-2|1920x1080
DP-3|2560x1440
/dev/video0|1280x720@30hz|yuyv
screen-direct-force|1920x1080";

    #[test]
    fn reads_only_relevant_sections_and_preserves_backend_identifiers() {
        let caps = capture_capabilities(Some(INFO));
        assert_eq!(caps.encoders, ["h264", "av1_vulkan"]);
        assert_eq!(caps.codecs, ["h264"]);
        assert_eq!(caps.gpus[0].id, "/dev/dri/card1");
        assert_eq!(caps.containers, ["mp4", "mkv"]);
        assert_eq!(caps.monitors.len(), 2);
        assert_eq!(caps.monitors[0].primary, Some(true));
        assert_eq!(caps.monitors[1].resolution.width, 2560);
        assert!(caps.supports_source("monitor:DP-2"));
        assert!(caps.supports_source("window:0x12"));
        assert!(!caps.supports_source("monitor:screen-direct-force"));

        let wayland = INFO
            .replace("display_server|x11", "display_server|wayland")
            .replace("window\nfocused", "portal");
        let caps = capture_capabilities(Some(&wayland));
        assert_eq!(caps.default_source.as_deref(), Some("portal"));
        assert_eq!(caps.monitors.len(), 2);
        assert_eq!(caps.monitors[0].primary, None);
        assert!(!caps.supports_source("monitor:DP-2"));
        assert!(!caps.supports_source("window:0x12"));
    }

    #[test]
    fn resolves_a_saved_preference_against_current_ranges_without_mutating_it() {
        let mut caps = capture_capabilities(Some(INFO));
        caps.fps = Some(Range { min: 24, max: 90 });
        caps.dimensions = Some(Range { min: 2, max: 1920 });
        caps.video_bitrate_kbps = Some(Range {
            min: 0,
            max: 30_000,
        });
        let config = CaptureConfig {
            source: Some("monitor:disconnected".into()),
            codec: Some("hevc".into()),
            fps: Some(144),
            video_bitrate_kbps: Some(50_000),
            resolution: Resolution::parse("2560x1440"),
            replay_secs: Some(30),
            size_limit_mb: Some(250),
            ..Default::default()
        };
        let effective = resolve(&caps, &config, Path::new("/clips"), Some(60));
        assert_eq!(effective.config.source.as_deref(), Some("monitor:DP-2"));
        assert_eq!(effective.config.codec.as_deref(), Some("h264"));
        assert_eq!(effective.config.fps, Some(90));
        assert_eq!(effective.config.video_bitrate_kbps, Some(30_000));
        assert_eq!(effective.config.resolution, Resolution::parse("1920x1440"));
        assert_eq!(effective.config.replay_secs, Some(60));
        assert_eq!(effective.config.size_limit_mb, None);
        assert!(effective.adjusted.contains(&"capture_source"));
        assert_eq!(config.fps, Some(144));
    }

    #[test]
    fn recognizes_a_codec_fallback_reported_by_the_recorder() {
        let mut effective = EffectiveCapture {
            config: CaptureConfig {
                codec: Some("hevc".into()),
                ..Default::default()
            },
            adjusted: Vec::new(),
        };
        let event = Event::Diagnostic(
            "gsr warning: selected video codec hevc is not supported by your hardware, trying h264 instead".into()
        );
        assert!(observe_fallback(&event, &mut effective));
        assert_eq!(effective.config.codec.as_deref(), Some("h264"));
        assert_eq!(effective.adjusted, ["codec"]);
        assert!(!observe_fallback(&event, &mut effective));
    }
}
