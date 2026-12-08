//! EngineHost audio settings and opt-in telemetry/control extensions.
use contracts::{
    AudioCapabilities, AudioConfig, AudioEntry, AudioEntryKind, AudioMeter, AudioPlan,
    BackendError, Capabilities, EffectiveAudio, Range, TrackRole,
};
use serde_json::{json, Value};

pub(super) fn base_capabilities(host: &Value) -> Capabilities {
    Capabilities {
        per_app_audio: host["processAudio"] == true,
        dynamic_audio_tracks: host["tracks"].as_u64().and_then(|n| u8::try_from(n).ok()),
        separate_mic: host["separateMic"] == true,
        game_capture: host["gameCapture"] == true,
        replay_in_ram: host["replay"] == true,
        ..Capabilities::default()
    }
}

pub(super) fn capabilities(host: &Value) -> AudioCapabilities {
    let audio = &host["audioRouting"];
    let endpoints = audio["endpoints"] == true;
    let applications = audio["applications"] == true;
    let replay = host["replay"] == true;
    AudioCapabilities {
        first_free_system_slot: replay,
        process_audio_availability: host["processAudioAvailability"].as_str()
            .filter(|reason| reason.len() <= 64).map(str::to_owned),
        endpoints,
        applications,
        catalog_changes: (endpoints || applications) && audio["catalogChanges"] == true,
        meters: audio["meters"] == true,
        live_levels: replay && audio["liveLevels"] == true,
        live_devices: replay && audio["liveDevices"] == true,
        codecs: if replay { vec!["aac".into(), "opus".into()] } else { Vec::new() },
        bitrate_kbps: replay.then_some(Range { min: 64, max: 512 }),
        ..base_capabilities(host).into()
    }
}

pub(super) fn resolve(
    requested: &AudioConfig,
    base: &Capabilities,
    caps: &AudioCapabilities,
    launch: &Value,
) -> EffectiveAudio {
    let mut state = requested.resolve(base, caps);
    let config = &mut state.config;
    if config.isolate_apps {
        state.fallback.push("IsolationUnavailable".into());
        config.isolate_apps = false;
    }
    if let AudioPlan::Tracks(tracks) = &config.plan {
        config.system_enabled = Some(tracks.iter().any(|track| track.role == TrackRole::System));
        config.mic_enabled = Some(tracks.iter().any(|track| track.role == TrackRole::Microphone));
    } else if launch["audioRoutingMode"] != "advanced" && launch["separateAudioTracks"] != true {
        config.system_enabled.get_or_insert(launch["captureSystemAudio"] != false);
        config.mic_enabled.get_or_insert(launch["captureMicrophone"] == true);
    }
    let device = |key: &str| launch[key].as_str().unwrap_or("").trim().to_owned();
    config.output_device.get_or_insert_with(|| device("systemAudioDeviceId"));
    config.input_device.get_or_insert_with(|| device("microphoneDeviceId"));
    let level = |key: &str, default, max| {
        launch[key].as_i64().map_or(default, |n| n.clamp(0, max) as u8)
    };
    let levels = &mut config.levels;
    levels.system_gain.get_or_insert_with(|| level("systemAudioVolume", 100, 100));
    levels.mic_gain.get_or_insert_with(|| level("microphoneVolume", 100, 100));
    levels.mic_boost_db.get_or_insert_with(|| level("microphoneBoostDb", 0, 20));
    levels.system_mute.get_or_insert_with(|| launch["systemAudioMuted"] == true);
    levels.mic_mute.get_or_insert_with(|| launch["microphoneMuted"] == true);
    if caps.bitrate_kbps.is_some() {
        config.bitrate_kbps.get_or_insert_with(|| launch["audioBitrateKbps"]
            .as_i64().map_or(192, |n| n.clamp(64, 512) as u32));
    }
    if !caps.codecs.is_empty() {
        config.codec.get_or_insert_with(|| {
            if launch["audioCodec"].as_str().is_some_and(|s| s.trim().eq_ignore_ascii_case("opus")) {
                "opus".into()
            } else {
                "aac".into()
            }
        });
    }
    state
}

pub(super) fn prepare(settings: &mut Value, audio: &AudioConfig) {
    if audio.plan == AudioPlan::Mixed
        && (audio.explicit_routes || audio.system_enabled.is_some() || audio.mic_enabled.is_some())
    {
        settings["audioRoutingMode"] = json!("simple");
        settings["separateAudioTracks"] = json!(false);
    }
    if let Some(enabled) = audio.system_enabled {
        settings["captureSystemAudio"] = json!(enabled);
    }
    if let Some(enabled) = audio.mic_enabled {
        settings["captureMicrophone"] = json!(enabled);
    }
    if let Some(codec) = &audio.codec {
        settings["audioCodec"] = json!(codec);
    }
    if let Some(bitrate) = audio.bitrate_kbps {
        settings["audioBitrateKbps"] = json!(bitrate);
    }
    for (key, value) in controls(audio).as_object().unwrap() {
        settings[key] = value.clone();
    }
}

pub(super) fn changed_controls(previous: &AudioConfig, candidate: &AudioConfig) -> Value {
    let previous = controls(previous);
    let mut changes = controls(candidate);
    changes.as_object_mut().unwrap().retain(|key, value| previous[key] != *value);
    changes
}

pub(super) fn supports_controls(settings: &Value, caps: &AudioCapabilities) -> bool {
    settings.as_object().is_some_and(|fields| fields.keys().all(|key| match key.as_str() {
        "systemAudioDeviceId" | "microphoneDeviceId" => caps.live_devices,
        _ => caps.live_levels,
    }))
}

fn controls(audio: &AudioConfig) -> Value {
    let mut settings = json!({
        "systemAudioDeviceId": audio.output_device,
        "microphoneDeviceId": audio.input_device,
        "systemAudioVolume": audio.levels.system_gain,
        "systemAudioMuted": audio.levels.system_mute,
        "microphoneVolume": audio.levels.mic_gain,
        "microphoneMuted": audio.levels.mic_mute,
        "microphoneBoostDb": audio.levels.mic_boost_db,
    });
    settings.as_object_mut().unwrap().retain(|_, value| !value.is_null());
    settings
}

fn kind(value: &Value) -> Option<AudioEntryKind> {
    match value.as_str()? {
        "output" => Some(AudioEntryKind::Output),
        "input" => Some(AudioEntryKind::Input),
        "application" => Some(AudioEntryKind::Application),
        _ => None,
    }
}

pub(super) fn catalog(value: &Value, caps: &AudioCapabilities) -> Result<Vec<AudioEntry>, BackendError> {
    let rows = value.as_array().ok_or_else(|| BackendError::Transient("invalid EngineHost audio catalog".into()))?;
    Ok(rows.iter().filter_map(|row| {
        let kind = kind(&row["kind"])?;
        if !(if kind == AudioEntryKind::Application { caps.applications } else { caps.endpoints }) {
            return None;
        }
        Some(AudioEntry {
            kind,
            id: row["id"].as_str()?.to_owned(),
            label: row["label"].as_str()?.to_owned(),
            is_default: row["default"].as_bool()?,
        })
    }).collect())
}

pub(super) fn meters(value: &Value) -> Option<Vec<AudioMeter>> {
    Some(value.as_array()?.iter().filter_map(|row| {
        Some(AudioMeter {
            kind: kind(&row["kind"])?,
            id: row["id"].as_str()?.to_owned(),
            peak: row["peak"].as_u64()?.min(1000) as u16,
        })
    }).collect())
}
