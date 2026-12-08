use contracts::{AudioCapabilities, AudioConfig, AudioEntry, AudioEntryKind, AudioLevels, AudioPlan, EffectiveAudio, TrackRole};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub(crate) fn write_levels(path: &Path, levels: &AudioLevels) -> io::Result<()> {
    let gain = |percent: Option<u8>, muted: Option<bool>| {
        if muted == Some(true) { 0.0 } else { f64::from(percent.unwrap_or(100)) / 100.0 }
    };
    let system = gain(levels.system_gain, levels.system_mute);
    let mic = gain(levels.mic_gain, levels.mic_mute)
        * 10.0f64.powf(f64::from(levels.mic_boost_db.unwrap_or(0)) / 20.0);
    let tmp = path.with_extension("tmp");
    let mut file = OpenOptions::new().mode(0o600).write(true).create_new(true).open(&tmp)?;
    let result = writeln!(file, "{system:.6} {mic:.6} {system:.6} {system:.6}");
    drop(file);
    let result = result.and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

pub(crate) fn resolve_devices(effective: &mut EffectiveAudio, catalog: &[AudioEntry]) {
    let config = &mut effective.config;
    let (system, mic) = enabled_sources(config);
    for (enabled, device, kind, fallback, no_device, default) in [
        (system, &mut config.output_device, AudioEntryKind::Output, "OutputDeviceUnavailable",
            "NoDefaultOutput", "default_output"),
        (mic, &mut config.input_device, AudioEntryKind::Input, "InputDeviceUnavailable",
            "NoDefaultInput", "default_input"),
    ] {
        if !enabled {
            continue;
        }
        let available = device.as_ref().is_some_and(|id| !id.is_empty()
            && catalog.iter().any(|entry| entry.kind == kind && entry.id == *id));
        if available {
            continue;
        }
        if device.as_ref().is_some_and(|id| !id.is_empty()) {
            effective.fallback.push(fallback.into());
        }
        *device = Some(String::new());
        if !catalog.iter().any(|entry| entry.kind == kind && entry.id == default) {
            effective.fallback.push(no_device.into());
            match kind {
                AudioEntryKind::Output => config.system_enabled = Some(false),
                AudioEntryKind::Input => config.mic_enabled = Some(false),
                AudioEntryKind::Application => unreachable!(),
            }
            if let AudioPlan::Tracks(tracks) = &mut config.plan {
                tracks.retain(|track| !matches!((&track.role, kind),
                    (TrackRole::System, AudioEntryKind::Output) |
                    (TrackRole::Microphone, AudioEntryKind::Input)));
            }
        }
    }
}

pub(crate) fn enabled_sources(config: &AudioConfig) -> (bool, bool) {
    match &config.plan {
        AudioPlan::Mixed => (config.system_enabled != Some(false), config.mic_enabled == Some(true)),
        AudioPlan::Tracks(tracks) => (
            tracks.iter().any(|t| t.role == TrackRole::System),
            tracks.iter().any(|t| t.role == TrackRole::Microphone),
        ),
    }
}

pub(crate) fn resolve_isolation(effective: &mut EffectiveAudio) {
    let config = &mut effective.config;
    let count = match &config.plan {
        AudioPlan::Tracks(tracks) => tracks.iter()
            .filter(|track| matches!(track.role, TrackRole::Application(_))).count(),
        AudioPlan::Mixed => 0,
    };
    if config.isolate_apps && count > 0 && config.system_enabled == Some(true)
        && (config.output_device.as_ref().is_some_and(|id| !id.is_empty())
            || (count > 1 && !config.explicit_routes))
    {
        config.isolate_apps = false;
        effective.fallback.push("IsolationUnavailable".into());
    }
}

pub(crate) fn capabilities(base: contracts::Capabilities, support: contracts::AppAudioSupport) -> AudioCapabilities {
    use contracts::AppAudioSupport::{Supported, Unconfirmed, Unsupported};
    // Only an explicit "no" (or a backend without the capability at all) turns application capture off; an old
    // recorder that cannot answer keeps it on and is reported as unconfirmed.
    let per_app = base.per_app_audio && support != Unsupported;
    AudioCapabilities {
        endpoints: true,
        applications: per_app,
        app_support: if base.per_app_audio { support } else { Unsupported },
        process_audio_availability: match (per_app, support) {
            (false, _) => Some("PipeWireApplicationAudioUnavailable".into()),
            (true, Unconfirmed) => Some("ApplicationAudioUnconfirmed".into()),
            (true, Supported | Unsupported) => None,
        },
        live_levels: true,
        codecs: vec!["aac".into(), "opus".into()],
        bitrate_kbps: Some(contracts::Range { min: 32, max: 320 }),
        automatic_bitrate: true,
        per_app,
        ..base.into()
    }
}
