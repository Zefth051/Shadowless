use super::{ClientId, Core, LINE_LIMIT};
use crate::settings::AUDIO_KEYS;
use contracts::{
    AudioApplyError, AudioCapabilities, AudioEntry, AudioMeter, AudioPlan, BackendError,
    EffectiveAudio, TrackRole,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub(super) struct ApplyError {
    code: &'static str,
    key: String,
    message: String,
}

impl ApplyError {
    fn new(code: &'static str, key: &str, message: impl Into<String>) -> Self {
        Self { code, key: key.chars().take(32).collect(), message: message.into() }
    }

    fn line(self) -> String {
        format!("err audio-apply {}", json!({
            "code": self.code, "key": self.key,
            "message": self.message.chars().take(256).collect::<String>(),
        }))
    }

    pub(super) fn into_backend(self) -> BackendError {
        BackendError::Transient(self.message)
    }
}

impl Core {
    pub(super) fn audio_input(&mut self, id: ClientId, line: &str) -> bool {
        let mut tokens = line.split_ascii_whitespace();
        let reply = match tokens.next() {
            Some("audio-apply") => {
                let reply = tokens.map(|field| field.split_once('=')).collect::<Option<Vec<_>>>()
                    .ok_or_else(|| ApplyError::new("syntax", "", "expected audio-apply key=value ..."))
                    .and_then(|fields| self.apply_audio(&fields));
                self.reply(id, reply.map_or_else(ApplyError::line, |()| "ok".into()));
                return true;
            }
            Some("audio-catalog") => {
                let offset = tokens.next().map_or(Ok(0), str::parse::<usize>);
                match offset {
                    Ok(offset) if tokens.next().is_none() => self.audio_catalog(id, offset),
                    _ => Err(BackendError::Transient("expected an audio catalog offset".into())),
                }
            }
            Some(command @ ("audio-caps" | "audio-settings" | "audio-effective" | "audio-groups")) => {
                if tokens.next().is_some() {
                    Err(BackendError::Transient(format!("unexpected arguments to {command}")))
                } else {
                    match command {
                        "audio-caps" => self.supervisor.audio_capabilities()
                            .map(|caps| format!("audio-caps {}", caps_json(&caps))),
                        "audio-settings" => {
                            let fields = self.settings.audio_line();
                            Ok(if fields.is_empty() { command.into() } else { format!("{command} {fields}") })
                        }
                        // The groups in force: stored, migrated from older routes, or the defaults (read-only view).
                        "audio-groups" => Ok(format!("audio-groups {}", contracts::group_wire::format(&self.settings.effective_groups()))),
                        _ => self.audio_state().map(|state| format!("audio-effective {state}")),
                    }
                }
            }
            _ => return false,
        };
        self.reply(id, reply.unwrap_or_else(|err| format!("err {err:?}")));
        true
    }

    pub(super) fn apply_audio(&mut self, fields: &[(&str, &str)]) -> Result<(), ApplyError> {
        if fields.is_empty() {
            return Err(ApplyError::new("syntax", "", "expected at least one audio setting"));
        }
        let mut next = self.settings.clone();
        let mut keys = BTreeSet::new();
        for &(key, value) in fields {
            if !AUDIO_KEYS.contains(&key) {
                return Err(ApplyError::new("unknown-setting", key, "unknown audio setting"));
            }
            if !keys.insert(key) {
                return Err(ApplyError::new("duplicate-setting", key, "audio setting appears twice"));
            }
            next.set(key, value).map_err(|error| ApplyError::new("invalid-value", key, error))?;
        }
        let requested = next.requested_audio(&self.audio);
        let changing_groups = keys.contains("audio_groups");
        let validate_routes = requested.explicit_routes && ["audio_groups", "audio_routes", "system_audio", "mic", "app_audio_disabled"]
            .iter().any(|key| keys.contains(key));
        if changing_groups || validate_routes || keys.contains("audio_codec") || keys.contains("audio_bitrate_kbps") {
            let caps = self.supervisor.audio_capabilities()
                .map_err(|error| ApplyError::new("capabilities", "", error.to_string()))?;
            if changing_groups {
                let issues = next.effective_groups().validate(caps.max_tracks.unwrap_or(6));
                if !issues.is_empty() {
                    return Err(ApplyError::new("invalid-value", "audio_groups", format!("{issues:?}")));
                }
            }
            if validate_routes {
                validate_layout(&requested, &caps).map_err(|mut error| {
                    if changing_groups {
                        error.key = "audio_groups".into();
                    }
                    error
                })?;
            }
            if keys.contains("audio_codec")
                && requested.codec.as_ref().is_some_and(|codec| !caps.codecs.contains(codec))
            {
                return Err(ApplyError::new("unsupported", "audio_codec", "audio codec is unavailable"));
            }
            if let Some(kbps) = requested.bitrate_kbps.filter(|_| keys.contains("audio_bitrate_kbps")) {
                let range = caps.bitrate_kbps.ok_or_else(|| ApplyError::new(
                    "unsupported", "audio_bitrate_kbps", "audio bitrate is unavailable"
                ))?;
                if !(range.contains(kbps) || kbps == 0 && caps.automatic_bitrate) {
                    return Err(ApplyError::new("out-of-range", "audio_bitrate_kbps", "bitrate is outside backend choices"));
                }
            }
        }

        let staged = self.stage_settings(&next)
            .map_err(|error| ApplyError::new("persist", "", error.to_string()))?;
        self.supervisor.apply_audio(requested, Box::new(move || {
            staged.map_or(Ok(()), crate::settings::StagedSettings::commit)
        })).map_err(|error| match error {
            AudioApplyError::Backend(error) => ApplyError::new(
                if matches!(error, BackendError::UnknownResult { .. }) { "unknown-result" } else { "backend" },
                "", error.to_string(),
            ),
            AudioApplyError::Persist(error) => ApplyError::new("persist", "", error.to_string()),
        })?;
        self.settings = next;
        self.publish_audio_state();
        Ok(())
    }

    pub(super) fn validate_group_slots(&self, requested: &contracts::AudioConfig) -> Result<(), BackendError> {
        if self.settings.audio.groups.is_some() && !requested.system_slot_matches(u8::MAX)
            && self.supervisor.audio_capabilities()?.first_free_system_slot
        {
            return Err(BackendError::Transient(
                "System audio needs its own group track on this backend".into(),
            ));
        }
        Ok(())
    }

    fn audio_catalog(&mut self, id: ClientId, offset: usize) -> Result<String, BackendError> {
        let client = self.clients.get_mut(&id).unwrap();
        if offset == 0 {
            let mut catalog = self.supervisor.audio_catalog()?;
            catalog.sort_by(|a, b| (a.kind, &a.id).cmp(&(b.kind, &b.id)));
            catalog.dedup_by(|a, b| a.kind == b.kind && a.id == b.id);
            client.audio_catalog = Some(catalog);
        }
        let catalog = client.audio_catalog.as_deref().ok_or_else(|| {
            BackendError::Transient("start or refresh the audio catalog at offset 0".into())
        })?;
        catalog_page(catalog, offset)
    }

    fn audio_state(&self) -> Result<Value, BackendError> {
        let status = self.supervisor.audio_status()?;
        let requested = self.settings.requested_audio(&self.audio);
        let restart_required = status.session.as_deref().map_or_else(Vec::new, |active| {
            requested.changed_keys(active)
        });
        Ok(json!({
            "effective": status.effective.as_deref().map(effective_json),
            "restart_required": restart_required,
        }))
    }

    /// One toast per distinct degradation. `ApplicationAudioUnconfirmed` is not a degradation (capture is attempted): it
    /// only shows in the audio state. Nothing is announced while capture is stopped (`None`) and the memory is kept, so a
    /// restart under the same condition does not repeat the message.
    pub(super) fn announce_audio_degradation(&mut self, effective: Option<&EffectiveAudio>) -> bool {
        let Some(effective) = effective else { return false };
        let mut key: Vec<String> = effective.fallback.iter()
            .filter(|reason| reason.as_str() != "ApplicationAudioUnconfirmed")
            .cloned()
            .collect();
        key.extend(effective.skipped_apps.iter().map(|app| format!("app:{app}")));
        key.sort();
        key.dedup();
        if key == self.audio_notified {
            return false;
        }
        let announce = !key.is_empty();
        if announce {
            let (title, detail) = if effective.fallback.iter().any(|reason| reason == "ApplicationAudioUnavailable") {
                (
                    "Application audio unavailable",
                    format!("Not recorded: {}. Other tracks are unchanged.", effective.skipped_apps.join(", ")),
                )
            } else {
                ("Audio routing adjusted", effective.fallback.join(", "))
            };
            self.overlay_toast("device", title, &detail);
        }
        self.audio_notified = key;
        announce
    }

    pub(super) fn publish_audio_state(&mut self) {
        if self.clients.values().any(|client| client.audio_subscribed) {
            if let Ok(state) = self.audio_state() {
                let frame = format!("event audio-effective {state}");
                if self.last_audio_frame.as_deref() != Some(&frame) {
                    self.publish_audio(&frame, false);
                    self.last_audio_frame = Some(frame);
                }
            }
        }
    }

    pub(super) fn publish_audio_meters(&mut self, meters: &[AudioMeter]) {
        if !self.clients.values().any(|client| client.audio_subscribed) {
            return;
        }
        // Split samples at entry boundaries. A slow meter consumer may drop samples.
        let iter = meters.iter().map(|meter| json!({
            "kind": meter.kind.name(), "id": meter.id, "peak": meter.peak.min(1000),
        }));
        let mut batch = Vec::new();
        let mut bytes = "event audio-meters []".len();
        for entry in iter {
            let entry_bytes = entry.to_string().len() + 1;
            if "event audio-meters []".len() + entry_bytes >= LINE_LIMIT {
                continue;
            }
            if bytes + entry_bytes >= LINE_LIMIT {
                self.publish_audio(&format!("event audio-meters {}", json!(batch)), true);
                batch.clear();
                bytes = "event audio-meters []".len();
            }
            bytes += entry_bytes;
            batch.push(entry);
        }
        if meters.is_empty() || !batch.is_empty() {
            self.publish_audio(&format!("event audio-meters {}", json!(batch)), !meters.is_empty());
        }
    }

    pub(super) fn publish_audio(&mut self, frame: &str, lossy: bool) {
        if frame.len() >= LINE_LIMIT {
            return;
        }
        self.clients.retain(|_, client| {
            if !client.audio_subscribed {
                return true;
            }
            match client.output.try_send(frame.into()) {
                Ok(()) => true,
                Err(std::sync::mpsc::TrySendError::Full(_)) => lossy,
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => false,
            }
        });
    }
}

fn validate_layout(requested: &contracts::AudioConfig, caps: &AudioCapabilities) -> Result<(), ApplyError> {
    let AudioPlan::Tracks(tracks) = &requested.plan else { return Ok(()) };
    let max = caps.max_tracks.unwrap_or(6);
    if tracks.iter().any(|track| track.number.get() > max) {
        return Err(ApplyError::new("out-of-range", "audio_routes", format!("maximum track is {max}")));
    }
    if caps.first_free_system_slot {
        let mut seen = BTreeSet::new();
        for track in tracks {
            if let TrackRole::Application(app) = &track.role {
                let exe = windows_executable(&app.0);
                if !exe.is_some_and(|exe| seen.insert(exe)) {
                    return Err(ApplyError::new("invalid-value", "audio_routes", "duplicate or invalid executable"));
                }
            }
        }
        if !requested.system_slot_matches(max) {
            return Err(ApplyError::new("reserved-system-slot", "audio_routes", "system audio needs the first unoccupied track"));
        }
    }
    Ok(())
}

fn windows_executable(id: &str) -> Option<String> {
    let basename = id.trim().trim_matches('"').rsplit(['/', '\\']).next()?.trim();
    if basename.is_empty() || basename.contains(['<', '>', ':', '"', '|', '?', '*']) {
        return None;
    }
    let basename = basename.to_ascii_lowercase();
    match basename.rsplit_once('.') {
        Some((_, "exe")) => Some(basename),
        None | Some((_, "")) => Some(format!("{basename}.exe")),
        _ => None,
    }
}

fn catalog_page(entries: &[AudioEntry], offset: usize) -> Result<String, BackendError> {
    let mut page = Vec::new();
    let mut next = offset.min(entries.len());
    let mut bytes = 100; // command prefix, pagination fields and JSON punctuation
    for entry in entries.iter().skip(next) {
        let entry = json!({
            "kind": entry.kind.name(), "id": entry.id, "label": entry.label, "default": entry.is_default,
        });
        bytes += entry.to_string().len() + 1;
        if bytes >= LINE_LIMIT {
            if page.is_empty() {
                return Err(BackendError::Transient("audio catalog entry exceeds the line limit".into()));
            }
            break;
        }
        page.push(entry);
        next += 1;
    }
    Ok(format!("audio-catalog {}", json!({
        "entries": page, "total": entries.len(), "next": (next < entries.len()).then_some(next),
    })))
}

fn caps_json(caps: &AudioCapabilities) -> Value {
    json!({
        "max_tracks": caps.max_tracks,
        "per_app": caps.per_app, "app_support": caps.app_support.as_str(), "separate_mic": caps.separate_mic,
        "first_free_system_slot": caps.first_free_system_slot,
        "process_audio_availability": caps.process_audio_availability,
        "endpoints": caps.endpoints, "applications": caps.applications,
        "catalog_changes": caps.catalog_changes, "meters": caps.meters,
        "live_levels": caps.live_levels, "live_devices": caps.live_devices,
        "codecs": caps.codecs, "bitrate_kbps": caps.bitrate_kbps.map(|range| [range.min, range.max]),
        "automatic_bitrate": caps.automatic_bitrate,
    })
}

fn effective_json(effective: &EffectiveAudio) -> Value {
    let config = &effective.config;
    let tracks = match &config.plan {
        AudioPlan::Mixed => None,
        AudioPlan::Tracks(tracks) => Some(tracks.iter().map(|track| {
            let number = track.number.get();
            match &track.role {
                TrackRole::System => json!({"number": number, "role": "system"}),
                TrackRole::Microphone => json!({"number": number, "role": "microphone"}),
                TrackRole::Application(app) => json!({"number": number, "role": "application", "id": app.0}),
            }
        }).collect::<Vec<_>>()),
    };
    json!({
        "mode": if tracks.is_some() { "tracks" } else { "mixed" },
        "tracks": tracks,
        "system_audio": config.system_enabled, "mic": config.mic_enabled,
        "isolate_apps": config.isolate_apps,
        "output_device": config.output_device, "input_device": config.input_device,
        "system_gain": config.levels.system_gain, "system_mute": config.levels.system_mute,
        "mic_gain": config.levels.mic_gain, "mic_mute": config.levels.mic_mute,
        "mic_boost_db": config.levels.mic_boost_db,
        "audio_codec": config.codec, "audio_bitrate_kbps": config.bitrate_kbps,
        "fallback": effective.fallback,
        "skipped_apps": effective.skipped_apps,
    })
}
