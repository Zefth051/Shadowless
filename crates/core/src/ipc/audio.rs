use super::{ClientId, Core, LINE_LIMIT};
use crate::settings::AUDIO_KEYS;
use contracts::{
    AudioApplyError, AudioCapabilities, AudioConfig, AudioEntry, AudioMeter, AudioPlan, AudioRouting,
    BackendError, Capabilities, EffectiveAudio, TrackRole,
};
use serde_json::{json, Value};
use std::collections::{BTreeSet, VecDeque};

#[derive(Default)]
pub(super) struct AudioNotices {
    recent: VecDeque<Value>,
    omitted: u64,
}

impl AudioNotices {
    pub fn record(&mut self, event: &str, data: &Value) {
        let notice = json!({"event":event,"detail":data});
        if self.recent.contains(&notice) { return; }
        if self.recent.len() == 4 {
            self.recent.pop_front();
            self.omitted = self.omitted.saturating_add(1);
        }
        self.recent.push_back(notice);
    }

    pub fn snapshot(&self) -> Value {
        json!({"recent":self.recent,"omitted":self.omitted})
    }
}

pub(super) fn short_text(text: &str) -> String {
    let mut chars = text.chars().filter(|ch| !ch.is_control());
    let mut short: String = chars.by_ref().take(96).collect();
    if chars.next().is_some() {
        short.push('…');
    }
    short
}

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
                        // Legacy manual-group readback for older clients.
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
        self.capture_lock(fields).map_err(|error| ApplyError::new("capture-active", "", error.into_backend().to_string()))?;
        let requested = next.capture_audio(&self.audio, self.advanced_app_audio);
        let changing_groups = keys.contains("audio_groups");
        // Keep validating legacy layout writes accepted from older clients.
        let validate_routes = keys.contains("audio_routes") || changing_groups
            || self.advanced_app_audio && next.audio.mode.is_none() && ["system_audio", "mic", "app_audio_disabled"]
                .iter().any(|key| keys.contains(key));
        let legacy = validate_routes.then(|| next.legacy_requested_audio(&self.audio));
        let validate_routes = legacy.as_ref().filter(|config| config.explicit_routes);
        if changing_groups || validate_routes.is_some() || keys.contains("audio_codec") || keys.contains("audio_bitrate_kbps") {
            let caps = self.supervisor.audio_capabilities()
                .map_err(|error| ApplyError::new("capabilities", "", error.to_string()))?;
            if changing_groups {
                let issues = next.effective_groups().validate(caps.max_tracks.unwrap_or(6));
                if !issues.is_empty() {
                    return Err(ApplyError::new("invalid-value", "audio_groups", format!("{issues:?}")));
                }
            }
            if let Some(legacy) = validate_routes {
                validate_layout(legacy, &caps).map_err(|mut error| {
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

        let staged = self.stage_audio_update(&next, fields)
            .map_err(|error| ApplyError::new("persist", "", error.to_string()))?;
        self.supervisor.apply_audio(requested, Box::new(move || {
            staged.map_or(Ok(()), crate::settings::StagedSettings::commit)
        })).map_err(|error| match error {
            AudioApplyError::UnsupportedGain(key) => ApplyError::new(
                "unsupported", key, "The active recorder audio plan does not support this control",
            ),
            AudioApplyError::Backend(error) => ApplyError::new(
                if matches!(error, BackendError::UnknownResult { .. }) { "unknown-result" } else { "backend" },
                "", error.to_string(),
            ),
            AudioApplyError::Persist(error) => ApplyError::new("persist", "", error.to_string()),
        })?;
        let mute_changed = self.settings.audio.levels.mic_mute != next.audio.levels.mic_mute;
        self.settings = next;
        if mute_changed {
            // The on-screen indicator shows the mute, whoever changed it.
            let config = self.overlay_config();
            self.broadcast(super::Feed::Overlay, &config);
        }
        self.publish_audio_state();
        Ok(())
    }

    pub(super) fn validate_group_slots(&self, requested: &contracts::AudioConfig) -> Result<(), BackendError> {
        if self.advanced_app_audio && self.settings.audio.mode.is_none() && self.settings.audio.groups.is_some() && !requested.system_slot_matches(u8::MAX)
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

    pub(super) fn audio_state(&self) -> Result<Value, BackendError> {
        let status = self.supervisor.audio_status()?;
        let requested = self.settings.capture_audio(&self.audio, self.advanced_app_audio);
        let caps = self.supervisor.capabilities()?;
        let restart_required = status.session.as_deref().map_or_else(Vec::new, |active| {
            let mut keys = requested.changed_keys(active);
            if self.settings.audio.mode.is_some() {
                keys.retain(|key| !matches!(*key, "audio_routes" | "audio_routing" | "isolate_apps" | "app_audio_disabled"));
                if requested.mode != contracts::AudioMode::Groups && active.mode != contracts::AudioMode::Groups {
                    keys.retain(|key| *key != "audio_separate");
                }
            } else if caps.engine_info.is_none() {
                keys.retain(|key| *key != "audio_routing");
            }
            keys
        });
        let confirmation = dynamic_confirmation(
            status.effective.as_ref().is_some_and(|audio| audio.config.routing == AudioRouting::Dynamic),
            caps.engine_info.as_ref().is_some_and(|engine| engine.audio_ready),
            self.observed_audio.as_ref().is_some_and(|audio| audio.ready_acknowledged),
            self.observed_audio.as_ref().is_some_and(|audio| audio.dynamic_evidence),
        );
        let planned_mode = if self.advanced_app_audio { self.settings.audio.mode } else { Some(requested.mode) };
        let mut state = json!({
            "audio_mode": planned_mode.map(contracts::AudioMode::as_str),
            "audio_separate": requested.separate.format(),
            "planned_tracks": requested.track_names.iter().map(|(_, title)| title).collect::<Vec<_>>(),
            "effective": status.effective.as_deref().map(effective_json),
            "restart_required": restart_required,
            "linux_audio_routing_available": caps.engine_info.is_some(),
            "dynamic_audio_blocked": dynamic_audio_problem(&requested, &caps),
            "dynamic_audio_confirmed": confirmation[0],
            "dynamic_audio_ready": confirmation[1],
            "dynamic_audio_activity": confirmation[2],
            "registered_stems": status.effective.as_ref().filter(|audio| audio.config.routing == AudioRouting::Dynamic)
                .and(self.observed_audio.as_ref()).map_or(0, |audio| audio.registered_count()),
            "microphone": self.observed_audio.as_ref().and_then(|audio| audio.microphone.as_ref()),
            "overflow_reported": self.observed_audio.as_ref().map_or(0, |audio| audio.overflow_count()),
            "overflow_omitted": self.observed_audio.as_ref().map_or(0, |audio| audio.overflow_omitted),
            "degradation": self.observed_audio.as_ref().map(|audio| audio.details.snapshot()),
            "clip_layout_issues": self.clip_layout_issues.snapshot(),
        });
        if state.to_string().len() + "event audio-effective ".len() >= LINE_LIMIT {
            // Preserve readback of routing and the presence of degradation
            // when custom route IDs and recent diagnostics jointly fill a frame.
            for key in ["degradation", "clip_layout_issues"] {
                let omitted = state[key]["omitted"].as_u64().unwrap_or(0)
                    .saturating_add(state[key]["recent"].as_array().map_or(0, |items| items.len() as u64));
                state[key] = json!({"recent":[],"omitted":omitted});
            }
            state["metadata_omitted"] = json!(true);
            if state.to_string().len() + "event audio-effective ".len() >= LINE_LIMIT {
                state["effective"]["tracks"] = Value::Null;
                state["effective"]["skipped_apps"] = Value::Null;
            }
            if state.to_string().len() + "event audio-effective ".len() >= LINE_LIMIT {
                state["effective"]["track_names"] = Value::Null;
            }
        }
        Ok(state)
    }

    pub(super) fn layout_issue(&mut self, path: &std::path::Path, reason: &str) {
        let detail = json!({"path":short_text(&path.to_string_lossy()),"reason":short_text(reason)});
        self.clip_layout_issues.record("audio-layout-unavailable", &detail);
        let frame = format!("event audio-layout-unavailable {detail}");
        self.broadcast(super::Feed::Control, &frame);
        self.publish_audio(&frame, false);
        self.publish_audio_state();
    }

    /// One toast per distinct degradation. `ApplicationAudioUnconfirmed` is not a degradation (capture is attempted): it
    /// only shows in the audio state. Nothing is announced while capture is stopped (`None`) and the memory is kept, so a
    /// restart under the same condition does not repeat the message.
    pub(super) fn announce_audio_degradation(&mut self, effective: Option<&EffectiveAudio>) -> bool {
        let Some(effective) = effective else { return false };
        let mut key: Vec<String> = effective.fallback.iter()
            .filter(|reason| !INFORMATIONAL.contains(&reason.as_str()))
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
            let (title, detail) = degradation_message(effective);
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
        let frame = if frame.len() >= LINE_LIMIT {
            r#"event audio-degraded {"reason":"AudioMetadataOmitted"}"#
        } else {
            frame
        };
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
        "live_gain_roles": caps.live_gain_roles.map(|roles| json!({
            "system": roles.system, "mic": roles.mic, "game": roles.game, "music": roles.music,
        })),
        "dynamic_audio": caps.engine_info.as_ref().and_then(|engine| engine.dynamic_tracks()).is_some(),
        "dynamic_audio_tracks": caps.engine_info.as_ref().and_then(|engine| engine.dynamic_tracks()),
        "engine_contract": caps.engine_info.as_ref().and_then(|engine| engine.contract_version),
        "dynamic_audio_unavailable": caps.engine_info.as_ref().and_then(|engine| engine.dynamic_problem()),
        "live_app_choices": caps.live_app_choices,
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
        "audio_mode": config.mode.as_str(),
        "audio_separate": config.separate.format(),
        "track_names": config.track_names.iter().map(|(_, title)| title).collect::<Vec<_>>(),
        "routing": config.routing.as_str(),
        "tracks": tracks,
        "system_audio": config.system_enabled, "mic": config.mic_enabled, "communications_audio": config.communications,
        "isolate_apps": config.isolate_apps,
        "output_device": config.output_device, "input_device": config.input_device,
        "system_gain": config.levels.system_gain, "system_mute": config.levels.system_mute,
        "mic_gain": config.levels.mic_gain, "mic_mute": config.levels.mic_mute,
        "mic_boost_db": config.levels.mic_boost_db,
        "mic_noise_suppression": config.levels.mic_noise_suppression,
        "mic_auto_sensitivity": config.levels.mic_auto_sensitivity,
        "mic_sensitivity_db": config.levels.mic_sensitivity_db,
        "game_gain": config.levels.game_gain, "game_mute": config.levels.game_mute,
        "music_gain": config.levels.music_gain, "music_mute": config.levels.music_mute,
        "audio_codec": config.codec, "audio_bitrate_kbps": config.bitrate_kbps,
        "fallback": effective.fallback,
        "skipped_apps": effective.skipped_apps,
    })
}

pub(super) fn dynamic_audio_problem(config: &AudioConfig, caps: &Capabilities) -> Option<&'static str> {
    if config.routing != AudioRouting::Dynamic || config.system_enabled == Some(false)
        || config.mode == contracts::AudioMode::Groups
            && !(config.separate.game || config.separate.chat || config.separate.music)
    {
        return None;
    }
    caps.engine_info.as_ref().and_then(contracts::EngineInfo::dynamic_problem)
}

/// `[confirmed, ready, activity]` for a dynamic session (all null otherwise). Confirmation requires the engine's
/// positive startup acknowledgement (`shadowless_audio_ready|1`): engines without that capability are never
/// confirmed whatever activity they report, and their readiness is null (unknowable), not false.
fn dynamic_confirmation(dynamic: bool, capable: bool, acknowledged: bool, activity: bool) -> [Value; 3] {
    if !dynamic {
        return [Value::Null, Value::Null, Value::Null];
    }
    [json!(capable && acknowledged), if capable { json!(acknowledged) } else { Value::Null }, json!(activity)]
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn native_capture_preserves_the_saved_linux_routing_preference() {
        let dir = tempfile::tempdir().unwrap();
        let native = crate::MockBackend::new(dir.path().to_path_buf());
        let (mut core, _) = Core::new(Box::new(native), AudioPlan::Mixed).unwrap();
        core.advanced_app_audio = true;
        core.settings.set("audio_routing", "dynamic").unwrap();
        core.start_capture_with_layout(contracts::CaptureMode::Replay).unwrap();
        let state = core.audio_state().unwrap();
        assert_eq!(state["linux_audio_routing_available"], false);
        assert_eq!(state["dynamic_audio_blocked"], Value::Null);
        assert_eq!(state["effective"]["routing"], "auto");
        assert_eq!(state["effective"]["mode"], "mixed");
        assert!(core.settings.audio_line().contains("audio_routing=dynamic"));
    }

    #[test]
    fn reconnect_snapshot_reports_mic_loss_and_bounds_overflow_and_layout_diagnostics() {
        use contracts::{DynamicAudioEvent, Event};
        let root = tempfile::tempdir().unwrap();
        let (mut core, _) = Core::new(Box::new(crate::MockBackend::new(root.path().into())), AudioPlan::Mixed).unwrap();
        core.publish_backend(Event::AudioEffective(Some(Box::new(EffectiveAudio {
            config: AudioConfig { routing: AudioRouting::Dynamic, ..Default::default() },
            fallback: vec![], skipped_apps: vec![],
        }))));
        core.publish_backend(Event::DynamicAudio(DynamicAudioEvent::Microphone {
            available: false, source: "synthetic-input".into(),
        }));
        for n in 0..68 {
            core.publish_backend(Event::DynamicAudio(DynamicAudioEvent::Overflow { name: format!("app{n}") }));
        }
        core.publish_backend(Event::DynamicAudio(DynamicAudioEvent::AppFailed {
            name: "missing".into(), reason: "route-unavailable".into(),
        }));
        for n in 0..7 {
            core.layout_issue(&root.path().join(format!("{n}.mkv")), "Invalid stream mapping");
        }
        let state = core.audio_state().unwrap();
        assert_eq!(state["microphone"]["available"], false);
        assert_eq!(state["overflow_reported"], 64);
        assert_eq!(state["overflow_omitted"], 4);
        assert_eq!(state["degradation"]["recent"][0]["detail"]["reason"], "route-unavailable");
        assert_eq!(state["clip_layout_issues"]["omitted"], 3);
        assert_eq!(state["clip_layout_issues"]["recent"].as_array().unwrap().len(), 4);
        assert!(state.to_string().len() < LINE_LIMIT);
        core.publish_backend(Event::DynamicAudio(DynamicAudioEvent::Microphone {
            available: true, source: "synthetic-input".into(),
        }));
        assert_eq!(core.audio_state().unwrap()["microphone"]["available"], true);
    }

    #[test]
    fn only_a_ready_acknowledgement_from_a_capable_engine_confirms_dynamic_audio() {
        let (t, f, n) = (Value::Bool(true), Value::Bool(false), Value::Null);
        // Older engine: activity (apps, finalization) or a stray ready event never confirms; readiness is null.
        assert_eq!(dynamic_confirmation(true, false, false, true), [f.clone(), n.clone(), t.clone()]);
        assert_eq!(dynamic_confirmation(true, false, true, true), [f.clone(), n.clone(), t.clone()]);
        // Capable engine: pending until acknowledged.
        assert_eq!(dynamic_confirmation(true, true, false, true), [f.clone(), f.clone(), t.clone()]);
        assert_eq!(dynamic_confirmation(true, true, true, false), [t.clone(), t.clone(), f.clone()]);
        assert_eq!(dynamic_confirmation(false, true, true, true), [n.clone(), n.clone(), n]);
    }

    #[test]
    fn audio_state_reports_why_explicit_dynamic_capture_was_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let stock = gsr_adapter::GsrBackend::new(
            |_, _| panic!("stock recorder must not launch an explicit dynamic request"),
            Capabilities {
                engine_info: Some(gsr_adapter::parse_engine_info(Some("section=system_info\nsupports_app_audio|yes\n"))),
                ..Default::default()
            },
            dir.path().to_owned(),
            std::time::Duration::from_secs(1),
            std::time::Duration::from_secs(1),
        );
        let (mut core, _) = Core::new(Box::new(stock), AudioPlan::Mixed).unwrap();
        core.advanced_app_audio = true;
        core.settings.set("audio_routing", "dynamic").unwrap();
        let error = core.start_capture_with_layout(contracts::CaptureMode::Replay).unwrap_err();
        assert!(error.to_string().contains("DynamicAudioContractMissing"));
        let state = core.audio_state().unwrap();
        assert_eq!(state["dynamic_audio_blocked"], "DynamicAudioContractMissing");
        assert_eq!(state["effective"], Value::Null);
        assert_eq!(core.settings.requested_audio(&AudioPlan::Mixed).routing, AudioRouting::Dynamic);
    }
}

/// Fallback notes that describe a working capture and are shown only in the audio state, never as a toast.
const INFORMATIONAL: [&str; 2] = ["ApplicationAudioUnconfirmed", "DynamicAudioUsesAllOutputs"];

/// Toast text for an audio degradation, in words; the raw reasons stay in the detail for support.
pub(super) fn degradation_message(effective: &EffectiveAudio) -> (&'static str, String) {
    let has = |reason: &str| effective.fallback.iter().any(|r| r == reason);
    if has("ApplicationAudioUnavailable") {
        ("Application audio unavailable",
            format!("Not recorded: {}. Other tracks are unchanged.", effective.skipped_apps.join(", ")))
    } else if has("ReducedCapabilityStaticAudio") {
        let reasons: Vec<_> = effective.fallback.iter().filter(|r| r.as_str() != "ReducedCapabilityStaticAudio")
            .map(String::as_str).collect();
        let (system, mic) = match &effective.config.plan {
            AudioPlan::Tracks(tracks) => (tracks.iter().any(|t| t.role == contracts::TrackRole::System),
                tracks.iter().any(|t| t.role == contracts::TrackRole::Microphone)),
            AudioPlan::Mixed => (effective.config.system_enabled != Some(false), effective.config.mic_enabled == Some(true)),
        };
        let gets = match (system, mic) {
            (true, true) => "one mixed PC track and the microphone",
            (true, false) => "one mixed PC track",
            (false, true) => "only the microphone (no output device is available)",
            (false, false) => "no audio (no output or microphone is available)",
        };
        ("Per-app audio unavailable",
            format!("This recorder cannot record applications separately ({}). Clips get {gets} until per-app audio \
                is available again.", reasons.join(", ")))
    } else {
        ("Audio routing adjusted", effective.fallback.join(", "))
    }
}
