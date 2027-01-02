use super::{escape, parse_flag, Settings, Snapshot, StagedSettings};
use crate::legacy_migration_windows as windows;
use contracts::{AppAudioChoice, AppAudioGroup, AppAudioPreferences, AppIdentity, AudioConfig,
    AudioLevels, AudioMode, AudioPlan, AudioRouting, AudioRule, AudioTrack, GroupSet,
    Separation, TrackRole, WindowsAudioRouting};
#[cfg(test)]
use contracts::SourceId;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU8;

pub(crate) const AUDIO_KEYS: &[&str] = &[
    "audio_mode", "audio_separate",
    "audio_routes", "audio_groups", "system_audio", "mic", "app_audio", "app_audio_disabled", "isolate_apps", "output_device",
    "input_device", "communications_audio", "system_gain", "system_mute", "mic_gain", "mic_mute", "mic_boost_db",
    "mic_noise_suppression", "mic_auto_sensitivity", "mic_sensitivity_db",
    "audio_codec", "audio_bitrate_kbps",
    "audio_routing", "audio_rules", "audio_app_choices", "game_gain", "game_mute", "music_gain", "music_mute",
    windows::ROUTING_KEY,
];

// Keep the serialized routing setting within the Core settings reply's 4 KiB frame.
const WINDOWS_AUDIO_ROUTING_MAX_TOKEN: usize = 2048;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioPreferences {
    pub(crate) mode: Option<AudioMode>,
    pub(crate) separate: Option<Separation>,
    pub(crate) routes: Option<Vec<AudioTrack>>,
    /// Legacy manual groups retained for migration and older clients.
    pub(crate) groups: Option<GroupSet>,
    pub(crate) system_enabled: Option<bool>,
    pub(crate) communications: Option<bool>,
    pub(crate) disabled_apps: Vec<String>,
    pub(crate) levels: AudioLevels,
    pub(crate) codec: Option<String>,
    pub(crate) bitrate_kbps: Option<u32>,
    pub(crate) output_default: bool,
    pub(crate) input_default: bool,
    pub(crate) windows_routing: Option<WindowsAudioRouting>,
    pub(crate) routing: AudioRouting,
    rules: Vec<AudioRule>,
    choices: BTreeMap<String, AppAudioChoice>,
    pub(crate) device_audio_ack: Option<String>,
}

impl AudioPreferences {
    pub(crate) fn device_audio_disclosure(&self) -> Option<(String, Vec<String>)> {
        let mut names = BTreeMap::new();
        for name in self.choices.iter().filter(|(_, choice)| !choice.included).map(|(name, _)| name)
            .chain(self.disabled_apps.iter())
        {
            names.entry(name.to_ascii_lowercase()).or_insert_with(|| name.clone());
        }
        if names.is_empty() {
            return None;
        }
        // FNV-1a over the canonical list is stable across restarts and platforms.
        let bytes = serde_json::to_vec(&names.keys().collect::<Vec<_>>()).expect("serialize app names");
        let hash = bytes.into_iter().fold(0xcbf29ce484222325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
        });
        let fingerprint = format!("{hash:016x}");
        (self.device_audio_ack.as_ref() != Some(&fingerprint))
            .then(|| (fingerprint, names.into_values().collect()))
    }

    /// Whether any per-application choice is stored explicitly.
    pub(crate) fn has_choices(&self) -> bool {
        !self.choices.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn choice(&self, name: &str) -> Option<&AppAudioChoice> {
        self.choices.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, choice)| choice)
    }

    /// A 0.4 layout (groups or explicit routes) the user built.
    pub(crate) fn has_layout(&self) -> bool {
        self.groups.is_some() || self.routes.is_some()
    }

    pub(crate) fn has_routing(&self) -> bool {
        self.routing != AudioRouting::Auto
    }

    pub(super) fn set(&mut self, key: &str, value: &str) -> Result<bool, String> {
        match key {
            "audio_mode" => self.mode = Some(AudioMode::parse(value)
                .ok_or("audio_mode must be single, dual, groups or individual")?),
            "audio_separate" => self.separate = Some(Separation::parse(value)
                .ok_or("audio_separate must be a comma-separated subset of game,chat,music,mic or -")?),
            "audio_routes" => self.routes = parse_routes(value)?,
            "audio_groups" => self.groups = parse_groups(value)?,
            windows::ROUTING_KEY => self.windows_routing = if value == "auto" {
                None
            } else {
                let routing = windows::parse_routing(json_setting(value)?)
                    .map_err(|err| format!("invalid Windows audio routing: {err}"))?;
                if !valid_windows_routing(&routing) {
                    return Err("invalid track, executable, or size for Windows audio routing".into());
                }
                Some(routing)
            },
            "system_audio" => self.system_enabled = Some(parse_flag(value)?),
            "communications_audio" => self.communications = Some(parse_flag(value)?),
            "app_audio_disabled" => self.disabled_apps = disabled_apps(value)?,
            "system_gain" => self.levels.system_gain = Some(percent(value)?),
            "system_mute" => self.levels.system_mute = Some(parse_flag(value)?),
            "mic_gain" => self.levels.mic_gain = Some(percent(value)?),
            "mic_mute" => self.levels.mic_mute = Some(parse_flag(value)?),
            "game_gain" => self.levels.game_gain = Some(percent(value)?),
            "game_mute" => self.levels.game_mute = Some(parse_flag(value)?),
            "music_gain" => self.levels.music_gain = Some(percent(value)?),
            "music_mute" => self.levels.music_mute = Some(parse_flag(value)?),
            "audio_routing" => self.routing = match value {
                "auto" => AudioRouting::Auto,
                "legacy" => AudioRouting::Legacy,
                "dynamic" => AudioRouting::Dynamic,
                "static" => AudioRouting::Static,
                _ => return Err("audio_routing must be auto, legacy, dynamic or static".into()),
            },
            "audio_rules" => self.rules = parse_rules(json_setting(value)?)?,
            "audio_app_choices" => self.choices = parse_choices(json_setting(value)?)?,
            "device_audio_ack" if value.len() == 16 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) => {
                self.device_audio_ack = Some(value.into());
            }
            "mic_boost_db" => {
                self.levels.mic_boost_db = Some(value.parse::<u8>().ok().filter(|&n| n <= 20)
                    .ok_or("mic_boost_db must be 0..=20")?);
            }
            "mic_noise_suppression" => {
                self.levels.mic_noise_suppression = Some(contracts::parse_mic_noise_suppression(value)
                    .ok_or("mic_noise_suppression must be on or off")?);
            }
            "mic_auto_sensitivity" => {
                self.levels.mic_auto_sensitivity = Some(parse_flag(value)?);
            }
            "mic_sensitivity_db" => {
                self.levels.mic_sensitivity_db = Some(value.parse::<i8>().ok().filter(|&n| (-60..=0).contains(&n))
                    .ok_or("mic_sensitivity_db must be -60..=0")?);
            }
            "audio_codec" => {
                self.codec = match value {
                    "auto" => None,
                    "aac" | "opus" => Some(value.into()),
                    _ => return Err("audio_codec must be auto, aac or opus".into()),
                };
            }
            "audio_bitrate_kbps" => {
                self.bitrate_kbps = Some(value.parse().ok().filter(|&n| n == 0 || (32..=512).contains(&n))
                    .ok_or("audio_bitrate_kbps must be 0 or 32..=512")?);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub(super) fn fields(&self) -> Vec<String> {
        let mut fields = Vec::new();
        if let Some(ack) = &self.device_audio_ack {
            fields.push(format!("device_audio_ack={ack}"));
        }
        if let Some(mode) = self.mode {
            fields.push(format!("audio_mode={}", mode.as_str()));
        }
        if let Some(separate) = self.separate {
            fields.push(format!("audio_separate={}", separate.format()));
        }
        if let Some(routes) = &self.routes {
            fields.push(format!("audio_routes={}", format_routes(routes)));
        }
        if let Some(groups) = &self.groups {
            fields.push(format!("audio_groups={}", format_groups(groups)));
        }
        if let Some(routing) = &self.windows_routing {
            fields.push(format!("{}={}", windows::ROUTING_KEY, windows::route_token(routing)));
        }
        if !self.disabled_apps.is_empty() {
            fields.push(format!("app_audio_disabled={}", self.disabled_apps.iter()
                .map(|id| escape(id)).collect::<Vec<_>>().join(",")));
        }
        if self.routing != AudioRouting::Auto {
            fields.push(format!("audio_routing={}", self.routing.as_str()));
        }
        if !self.rules.is_empty() {
            let rules = self.rules.iter().map(|rule| json!({
                "match": format!("{}{}", if rule.exact { "exact:" } else { "contains:" }, rule.pattern),
                "group": rule.group.id(),
            })).collect::<Vec<_>>();
            fields.push(format!("audio_rules={}", escape(&json!(rules).to_string())));
        }
        if !self.choices.is_empty() {
            let choices = self.choices.iter().map(|(id, choice)| {
                (id.clone(), json!({"game": choice.game, "included": choice.included}))
            }).collect::<serde_json::Map<_, _>>();
            fields.push(format!("audio_app_choices={}", escape(&json!(choices).to_string())));
        }
        for (key, value) in [
            ("system_audio", self.system_enabled),
            ("communications_audio", self.communications),
            ("system_mute", self.levels.system_mute),
            ("mic_mute", self.levels.mic_mute),
            ("mic_noise_suppression", self.levels.mic_noise_suppression),
            ("mic_auto_sensitivity", self.levels.mic_auto_sensitivity),
            ("game_mute", self.levels.game_mute),
            ("music_mute", self.levels.music_mute),
        ] {
            if let Some(on) = value {
                fields.push(format!("{key}={}", if on { "on" } else { "off" }));
            }
        }
        for (key, value) in [
            ("system_gain", self.levels.system_gain.map(u32::from)),
            ("mic_gain", self.levels.mic_gain.map(u32::from)),
            ("game_gain", self.levels.game_gain.map(u32::from)),
            ("music_gain", self.levels.music_gain.map(u32::from)),
            ("mic_boost_db", self.levels.mic_boost_db.map(u32::from)),
            ("audio_bitrate_kbps", self.bitrate_kbps),
        ] {
            if let Some(n) = value {
                fields.push(format!("{key}={n}"));
            }
        }
        if let Some(db) = self.levels.mic_sensitivity_db {
            fields.push(format!("mic_sensitivity_db={db}"));
        }
        if let Some(codec) = &self.codec {
            fields.push(format!("audio_codec={codec}"));
        }
        if self.output_default {
            fields.push("output_device=default".into());
        }
        if self.input_default {
            fields.push("input_device=default".into());
        }
        fields
    }
}

impl Settings {
    pub(crate) fn capture_audio(&self, launch: &AudioPlan, advanced: bool) -> AudioConfig {
        let mut audio = self.requested_audio(launch);
        if !advanced {
            audio.system_enabled = Some(self.audio.system_enabled.unwrap_or(true));
            audio.mic_enabled = Some(self.mic.unwrap_or(true));
            let mode = if self.audio.mode == Some(AudioMode::Single) { AudioMode::Single } else { AudioMode::Dual };
            audio.set_mode_layout(mode, Separation { game: false, chat: false, music: false, mic: true });
            audio.routing = AudioRouting::Device;
            audio.apps = AppAudioPreferences::default();
            audio.levels.game_gain = None;
            audio.levels.game_mute = None;
            audio.levels.music_gain = None;
            audio.levels.music_mute = None;
        }
        audio
    }

    #[cfg(any(target_os = "linux", windows))]
    pub(crate) fn parse_audio_migration_input(text: &str) -> std::io::Result<Self> {
        let mut input = Self::default();
        // Obsolete layouts are optional conversion evidence. Keep malformed legacy tokens on disk and
        // continue with the valid settings (the strict loader still protects the original 0.3 import).
        let recognized = text.split_ascii_whitespace().filter(|field| {
            let Some((key, value)) = field.split_once('=') else { return true };
            !matches!(key, "audio_mode" | "audio_separate" | "audio_groups" | "audio_routes"
                | "audio_routing" | "app_audio" | windows::ROUTING_KEY) || input.set(key, value).is_ok()
        }).collect::<Vec<_>>();
        if !text.ends_with('\n') && !text.trim().is_empty() {
            return Self::parse_migration_input(text);
        }
        Self::parse_migration_input(&format!("{}\n", recognized.join(" ")))
    }

    pub(crate) fn requested_audio(&self, launch: &AudioPlan) -> AudioConfig {
        let prefs = &self.audio;
        if let Some(mode) = prefs.mode {
            let (system, mic) = match launch {
                AudioPlan::Mixed => (true, false),
                AudioPlan::Tracks(tracks) => (
                    tracks.iter().any(|track| track.role == TrackRole::System),
                    tracks.iter().any(|track| track.role == TrackRole::Microphone),
                ),
            };
            // Explicit exclusions (included=false, app_audio_disabled) stay in force in every mode; separation only
            // decides which track an included app lands on.
            let mut apps = self.app_audio_preferences();
            apps.disabled = prefs.disabled_apps.clone();
            let mut config = AudioConfig {
                system_enabled: Some(prefs.system_enabled.unwrap_or(system)),
                mic_enabled: Some(self.mic.unwrap_or(mic)),
                apps,
                output_device: self.output_device.clone().or_else(|| prefs.output_default.then(String::new)),
                input_device: self.input_device.clone().or_else(|| prefs.input_default.then(String::new)),
                communications: prefs.communications,
                levels: prefs.levels.clone(),
                codec: prefs.codec.clone(),
                bitrate_kbps: prefs.bitrate_kbps,
                ..Default::default()
            };
            config.set_mode_layout(mode, prefs.separate.unwrap_or_default());
            return config;
        }
        self.legacy_requested_audio(launch)
    }

    pub(crate) fn app_audio_preferences(&self) -> AppAudioPreferences {
        AppAudioPreferences {
            rules: self.audio.rules.clone(),
            choices: self.audio.choices.clone(),
            ..Default::default()
        }
    }

    /// Retain launch and legacy IPC behavior for callers without a persisted settings profile.
    pub(crate) fn legacy_requested_audio(&self, launch: &AudioPlan) -> AudioConfig {
        let prefs = &self.audio;
        let mut system_enabled = prefs.system_enabled;
        let mut mic_enabled = self.mic;
        let mut plan = self.audio_plan().unwrap_or_else(|| launch.clone());
        let mut track_names = Vec::new();
        let mut isolate = self.isolate_apps == Some(true);
        // Groups win over the older route/app settings. Track-count limits are enforced by the backend capabilities
        // (reported as an explicit degradation), the structural checks already ran when the setting was stored.
        let compiled = prefs.groups.as_ref().and_then(|groups| groups.compile(u8::MAX).ok());
        let routes = match &compiled {
            Some(compiled) => {
                track_names = compiled.names.clone();
                isolate = compiled.isolate_apps;
                Some(&compiled.tracks)
            }
            None => prefs.routes.as_ref(),
        };
        if let Some(routes) = routes {
            let assigned = |role| routes.iter().any(|track| track.role == role);
            system_enabled = Some(system_enabled.unwrap_or(true) && assigned(TrackRole::System));
            mic_enabled = Some(mic_enabled.unwrap_or(true) && assigned(TrackRole::Microphone));
            plan = AudioPlan::Tracks(routes.clone());
        }
        if let AudioPlan::Tracks(tracks) = &mut plan {
            tracks.retain(|track| match &track.role {
                TrackRole::System => system_enabled != Some(false),
                TrackRole::Microphone => mic_enabled != Some(false),
                TrackRole::Application(app) => !prefs.disabled_apps.iter()
                    .any(|id| id.eq_ignore_ascii_case(&app.0)),
            });
            if compiled.is_some() {
                // Keep the remaining grouped tracks contiguous. In particular,
                // Windows assigns system audio to the first unoccupied slot.
                track_names.retain(|(number, _)| tracks.iter().any(|track| track.number == *number));
                for (index, (old, _)) in track_names.iter_mut().enumerate() {
                    let number = NonZeroU8::new(index as u8 + 1).expect("validated group track count");
                    for track in tracks.iter_mut().filter(|track| track.number == *old) {
                        track.number = number;
                    }
                    *old = number;
                }
                isolate = tracks.iter().any(|track| track.role == TrackRole::System)
                    && tracks.iter().any(|track| matches!(track.role, TrackRole::Application(_)));
            }
        }
        AudioConfig {
            mode: Default::default(),
            separate: Default::default(),
            plan,
            routing: if prefs.routing == AudioRouting::Auto && !self.apps.is_empty() {
                AudioRouting::Legacy
            } else {
                prefs.routing
            },
            apps: AppAudioPreferences {
                rules: prefs.rules.clone(),
                choices: prefs.choices.clone(),
                disabled: prefs.disabled_apps.clone(),
                selected_game: None,
            },
            system_enabled,
            mic_enabled,
            explicit_routes: routes.is_some(),
            isolate_apps: isolate,
            output_device: self.output_device.clone().or_else(|| prefs.output_default.then(String::new)),
            input_device: self.input_device.clone().or_else(|| prefs.input_default.then(String::new)),
            communications: prefs.communications,
            levels: prefs.levels.clone(),
            codec: prefs.codec.clone(),
            bitrate_kbps: prefs.bitrate_kbps,
            track_names,
            windows_routing: if routes.is_none() && self.apps.is_empty() && !prefs.has_routing() {
                prefs.windows_routing.clone()
            } else {
                None
            },
        }
    }

    /// Groups as the UI shows them: the stored set, else the older routes / app list migrated, else the defaults.
    pub fn effective_groups(&self) -> GroupSet {
        if let Some(groups) = &self.audio.groups {
            return groups.clone();
        }
        match &self.audio.routes {
            Some(routes) if !routes.is_empty() => GroupSet::from_routes(routes),
            _ => match self.audio_plan() {
                Some(AudioPlan::Tracks(tracks)) => GroupSet::from_routes(&tracks),
                _ => GroupSet::defaults(),
            },
        }
    }

    pub(crate) fn audio_line(&self) -> String {
        self.fields().split_ascii_whitespace()
            .filter(|field| field.split_once('=').is_some_and(|(key, _)| AUDIO_KEYS.contains(&key)))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Replace only the named tokens in the staged snapshot, retaining other fields and whitespace.
    pub(crate) fn stage_audio_fields(
        path: &std::path::Path, fields: &[(&str, &str)],
    ) -> std::io::Result<StagedSettings> {
        use std::io::{Error, ErrorKind, Read, Write};
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);

        let previous = Snapshot::read(path)?;
        let previous_bytes = previous.as_ref().map(|snapshot| {
            snapshot.require_single_link()?;
            let mut bytes = Vec::new();
            (&snapshot.file).read_to_end(&mut bytes)?;
            Ok::<_, std::io::Error>(bytes)
        }).transpose()?;
        let original = std::str::from_utf8(previous_bytes.as_deref().unwrap_or_default())
            .map_err(|error| Error::new(ErrorKind::InvalidData, error))?;
        let mut remaining: BTreeMap<_, _> = fields.iter().copied().collect();
        let mut updated = String::new();
        for part in original.split_inclusive(|c: char| c.is_ascii_whitespace()) {
            let token = part.trim_end_matches(|c: char| c.is_ascii_whitespace());
            let replacement = token.split_once('=').and_then(|(key, _)| {
                remaining.remove(key).map(|value| (key, value))
            });
            if let Some((key, value)) = replacement {
                updated.push_str(&format!("{key}={value}"));
                updated.push_str(&part[token.len()..]);
            } else {
                updated.push_str(part);
            }
        }
        for (key, value) in remaining {
            if !updated.is_empty() && !updated.ends_with(|c: char| c.is_ascii_whitespace()) {
                updated.push('\n');
            }
            updated.push_str(&format!("{key}={value}\n"));
        }
        let tmp = path.with_extension(format!("tmp{}-audio-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&tmp)?;
        let staged = StagedSettings { tmp, path: path.to_owned(), previous, previous_bytes };
        let result = file.write_all(updated.as_bytes()).and_then(|()| file.sync_all());
        drop(file);
        result?;
        Ok(staged)
    }
}

fn valid_windows_routing(routing: &WindowsAudioRouting) -> bool {
    (1..=6).contains(&routing.microphone_track)
        && (!routing.review_required || (!routing.advanced && !routing.separate_game && routing.routes.is_empty()))
        && routing.routes.iter().all(|route| (1..=6).contains(&route.track)
            && !route.executable.trim().is_empty() && route.executable.encode_utf16().count() <= 260
            && !route.executable.chars().any(|c| c.is_control() || "<>:\"/\\|?*".contains(c)))
        && windows::route_token(routing).len() <= WINDOWS_AUDIO_ROUTING_MAX_TOKEN
}

fn json_setting(value: &str) -> Result<Value, String> {
    let invalid = || "expected a JSON audio setting".to_owned();
    if value.starts_with(['[', '{']) {
        return serde_json::from_str(value).map_err(|_| invalid());
    }
    let decoded = crate::library::decode_token(value).ok_or_else(invalid)?;
    serde_json::from_str(&decoded).map_err(|_| invalid())
}

fn parse_rules(value: Value) -> Result<Vec<AudioRule>, String> {
    let rules = value.as_array().filter(|rules| rules.len() <= 64)
        .ok_or("expected up to 64 classification rules")?;
    rules.iter().map(|rule| {
        let pattern = rule["match"].as_str().ok_or("audio rule needs a match")?;
        let (exact, pattern) = match pattern.strip_prefix("exact:") {
            Some(name) => (true, name),
            None => (false, pattern.strip_prefix("contains:").unwrap_or(pattern)),
        };
        if !valid_name(pattern) {
            return Err("invalid audio rule match".into());
        }
        let group = match rule["group"].as_str().map(str::to_ascii_lowercase).as_deref() {
            Some("game") => AppAudioGroup::Game,
            Some("chat") => AppAudioGroup::Chat,
            Some("music") => AppAudioGroup::Music,
            Some("pc") => AppAudioGroup::Pc,
            _ => return Err("an application rule needs Game, Chat, Music or PC".into()),
        };
        Ok(AudioRule { pattern: pattern.into(), exact, group })
    }).collect()
}

fn parse_choices(value: Value) -> Result<BTreeMap<String, AppAudioChoice>, String> {
    let choices = value.as_object().filter(|choices| choices.len() <= 64)
        .ok_or("expected up to 64 application choices")?;
    let mut names = BTreeSet::new();
    choices.iter().map(|(name, choice)| {
        if !valid_name(name) || !names.insert(name.to_ascii_lowercase()) {
            return Err("invalid or duplicate application choice name".into());
        }
        Ok((name.clone(), AppAudioChoice {
            game: choice["game"].as_bool().ok_or("application choice needs a game flag")?,
            included: choice["included"].as_bool().ok_or("application choice needs an included flag")?,
        }))
    }).collect()
}

fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && name.len() <= 128 && !name.chars().any(char::is_control)
}

fn percent(value: &str) -> Result<u8, String> {
    value.parse::<u8>().ok().filter(|&n| n <= 100).ok_or_else(|| "gain must be 0..=100".into())
}

fn app_id(value: &str) -> Result<String, String> {
    crate::library::decode_token(value)
        .filter(|id| !id.trim().is_empty() && id.len() <= 128
            && !id.chars().any(|c| c.is_control() || c == '|'))
        .ok_or_else(|| "invalid application identity".into())
}

fn disabled_apps(value: &str) -> Result<Vec<String>, String> {
    if value == "-" {
        return Ok(Vec::new());
    }
    let apps = value.split(',').map(app_id).collect::<Result<Vec<_>, _>>()?;
    let unique: BTreeSet<_> = apps.iter().map(|id| id.to_ascii_lowercase()).collect();
    if apps.len() > 12 || unique.len() != apps.len() {
        return Err("expected at most 12 distinct application identities".into());
    }
    Ok(apps)
}

fn parse_routes(value: &str) -> Result<Option<Vec<AudioTrack>>, String> {
    if value == "auto" {
        return Ok(None);
    }
    if value == "-" {
        return Ok(Some(Vec::new()));
    }
    let mut routes = Vec::new();
    let mut has_system = false;
    let mut has_mic = false;
    let mut apps = BTreeSet::new();
    for entry in value.split(',') {
        let (number, source) = entry.split_once('=').ok_or("expected track=source")?;
        let number = number.parse::<NonZeroU8>().ok().filter(|n| n.get() <= 6)
            .ok_or("track must be 1..=6")?;
        let role = match source {
            "system" if !has_system => {
                has_system = true;
                TrackRole::System
            }
            "mic" if !has_mic => {
                has_mic = true;
                TrackRole::Microphone
            }
            "system" | "mic" => return Err("device source appears more than once".into()),
            source => {
                let id = app_id(source.strip_prefix("app:").ok_or("expected system, mic or app:<identity>")?)?;
                if !apps.insert(id.to_ascii_lowercase()) {
                    return Err("application appears more than once".into());
                }
                if apps.len() > 12 {
                    return Err("at most 12 applications".into());
                }
                TrackRole::Application(AppIdentity(id))
            }
        };
        routes.push(AudioTrack { number, role });
    }
    if let Some(system) = routes.iter().find(|route| route.role == TrackRole::System) {
        if routes.iter().filter(|route| route.number == system.number).count() > 1 {
            return Err("the system track is reserved for system audio".into());
        }
    }
    routes.sort_by_key(|route| route.number);
    Ok(Some(routes))
}

pub(crate) fn format_routes(routes: &[AudioTrack]) -> String {
    if routes.is_empty() {
        return "-".into();
    }
    routes.iter().map(|route| {
        let source = match &route.role {
            TrackRole::System => "system".into(),
            TrackRole::Microphone => "mic".into(),
            TrackRole::Application(app) => format!("app:{}", escape(&app.0)),
        };
        format!("{}={source}", route.number)
    }).collect::<Vec<_>>().join(",")
}

fn parse_groups(value: &str) -> Result<Option<GroupSet>, String> { contracts::group_wire::parse(value) }

pub(crate) fn format_groups(set: &GroupSet) -> String { contracts::group_wire::format(set) }

#[cfg(test)]
mod group_tests {
    use super::*;

    #[test]
    fn modes_derive_dense_tracks_and_assign_each_enabled_device_once() {
        use contracts::{planned_tracks, PlannedTrack};
        let mut settings = Settings::default();
        for (key, value) in [
            ("audio_groups", "old,Old,old,ec,app:Discord"),
            ("audio_routes", "5=app:Spotify,6=mic"),
            ("audio_routing", "legacy"),
            ("app_audio", "Zoom+Browser"),
            ("isolate_apps", "on"),
            ("app_audio_disabled", "Discord"),
            ("audio_app_choices", r#"{"An App":{"game":true,"included":false}}"#),
            ("audio_rules", r#"[{"match":"exact:Browser","group":"music"}]"#),
            ("windows_audio_routing", r#"{"separateGame":true}"#),
            ("output_device", "default"),
            ("input_device", "usb-mic"),
            ("mic_gain", "47"),
            ("audio_codec", "opus"),
            ("audio_bitrate_kbps", "128"),
        ] {
            settings.set(key, value).unwrap();
        }
        for mode in AudioMode::ALL {
            settings.set("audio_mode", mode.as_str()).unwrap();
            for mask in 0..16 {
                let separate = Separation { game: mask & 1 != 0, chat: mask & 2 != 0,
                    music: mask & 4 != 0, mic: mask & 8 != 0 };
                settings.set("audio_separate", &separate.format()).unwrap();
                for system in [false, true] {
                    for mic in [false, true] {
                        settings.set("system_audio", if system { "on" } else { "off" }).unwrap();
                        settings.set("mic", if mic { "on" } else { "off" }).unwrap();
                        let config = Settings::parse(&settings.fields()).requested_audio(&AudioPlan::Mixed);
                        let planned = planned_tracks(mode, separate, system, mic);
                        assert_eq!((config.mode, config.separate), (mode, separate));
                        assert_eq!((config.system_enabled, config.mic_enabled), (Some(system), Some(mic)));
                        assert_eq!(config.routing, match mode {
                            AudioMode::Single => AudioRouting::Legacy,
                            AudioMode::Dual => AudioRouting::Static,
                            AudioMode::Groups | AudioMode::Individual => AudioRouting::Dynamic,
                        });
                        assert_eq!(config.track_names.iter().map(|(number, name)| (usize::from(number.get()), name.as_str()))
                            .collect::<Vec<_>>(), planned.iter().enumerate().map(|(i, track)| (i + 1, track.title(mode)))
                            .collect::<Vec<_>>());
                        assert!(!config.isolate_apps && config.windows_routing.is_none());
                        assert_eq!(config.input_device.as_deref(), Some("usb-mic"));
                        assert_eq!(config.output_device.as_deref(), Some(""));
                        assert_eq!(config.levels.mic_gain, Some(47));
                        assert_eq!(config.codec.as_deref(), Some("opus"));
                        assert_eq!(config.bitrate_kbps, Some(128));
                        assert_eq!(config.apps.classify("Browser").0, AppAudioGroup::Music);
                        // Exclusions are independent of mode and separation: excluded apps stay excluded everywhere.
                        assert_eq!(config.apps.classify("An App"), (AppAudioGroup::Game, AppAudioChoice { included: false, game: true }));
                        assert!(!config.apps.classify("Discord").1.included);
                        assert!(!config.apps.classify("Shadowless player").1.included);
                        assert!(config.apps.classify("Zoom").1.included);
                        match config.plan {
                            AudioPlan::Mixed => assert_eq!(mode, AudioMode::Single),
                            AudioPlan::Tracks(tracks) => {
                                assert_ne!(mode, AudioMode::Single);
                                assert_eq!(tracks.len(), usize::from(system) + usize::from(mic));
                                if system {
                                    assert_eq!(tracks[0].role, TrackRole::System);
                                    assert_eq!(tracks[0].number.get(), 1);
                                }
                                if mic {
                                    let track = tracks.last().unwrap();
                                    let bus = if mode == AudioMode::Groups && !separate.mic {
                                        PlannedTrack::Pc
                                    } else {
                                        PlannedTrack::Microphone
                                    };
                                    assert_eq!(track.role, TrackRole::Microphone);
                                    assert_eq!(planned[usize::from(track.number.get() - 1)], bus);
                                }
                            }
                        }
                        if mode == AudioMode::Groups && system {
                            for group in [AppAudioGroup::Game, AppAudioGroup::Chat, AppAudioGroup::Music, AppAudioGroup::Pc] {
                                let track = separate.category_track(group);
                                assert_eq!(planned.iter().filter(|&&planned| planned == track).count(), 1);
                                if track == PlannedTrack::Pc {
                                    assert_eq!(planned[0], track);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn release_uses_device_dual_without_rewriting_saved_preferences() {
        for mode in ["single", "dual", "groups", "individual"] {
            let file = tempfile::NamedTempFile::new().unwrap();
            let mut saved = Settings::default();
            for (key, value) in [
                ("audio_mode", mode), ("audio_separate", "game,chat,music"),
                ("app_audio_disabled", "Discord"), ("audio_routing", "dynamic"),
                ("audio_app_choices", r#"{"Browser":{"included":false,"game":false}}"#),
                ("mic", "on"), ("mic_mute", "on"), ("output_device", "hdmi.monitor"),
            ] {
                saved.set(key, value).unwrap();
            }
            saved.stage(file.path()).unwrap().commit().unwrap();
            let settings = Settings::load(file.path());
            let effective = settings.capture_audio(&AudioPlan::Mixed, contracts::ADVANCED_APP_AUDIO);
            let expected_mode = if mode == "single" { AudioMode::Single } else { AudioMode::Dual };
            let expected_tracks: &[&str] = if mode == "single" { &["Mixed audio"] } else { &["PC", "Microphone"] };
            assert_eq!(effective.mode, expected_mode);
            assert_eq!(effective.routing, AudioRouting::Device);
            assert_eq!(effective.track_names.iter().map(|(_, name)| name.as_str()).collect::<Vec<_>>(),
                expected_tracks);
            if mode == "single" {
                assert_eq!(effective.plan, AudioPlan::Mixed);
            }
            assert_eq!(effective.output_device.as_deref(), Some("hdmi.monitor"));
            assert_eq!(effective.levels.mic_mute, Some(true));
            assert_eq!(effective.apps, AppAudioPreferences::default());
            settings.stage(file.path()).unwrap().commit().unwrap();
            assert_eq!(Settings::load(file.path()), saved);
        }
    }

    #[test]
    fn dynamic_audio_settings_round_trip_without_changing_legacy_routes() {
        let mut settings = Settings::default();
        settings.set("audio_routes", "1=system,2=mic").unwrap();
        let legacy = settings.requested_audio(&AudioPlan::Mixed).plan;
        settings.set("audio_routing", "dynamic").unwrap();
        settings.set("audio_rules", r#"[{"match":"exact:Discord Beta","group":"music"},{"match":"discord","group":"pc"},{"match":"exact:Custom Game","group":"game"}]"#).unwrap();
        settings.set("audio_app_choices", r#"{"My Player":{"game":true,"included":false}}"#).unwrap();
        settings.set("app_audio_disabled", "Zoom").unwrap();
        settings.set("game_gain", "80").unwrap();
        settings.set("music_mute", "on").unwrap();
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), settings.fields()).unwrap();
        let requested = Settings::load(file.path()).requested_audio(&AudioPlan::Mixed);
        assert_eq!(requested, settings.requested_audio(&AudioPlan::Mixed));
        assert_eq!(requested.plan, legacy);
        assert_eq!(requested.apps.classify("discord BETA").0, AppAudioGroup::Music);
        assert_eq!(requested.apps.classify("Discord PTB").0, AppAudioGroup::Pc);
        assert_eq!(requested.apps.classify("TeamSpeak 3").0, AppAudioGroup::Chat);
        assert_eq!(requested.apps.classify("Spotify").0, AppAudioGroup::Music);
        assert_eq!(requested.apps.classify("Custom Game").0, AppAudioGroup::Game);
        assert_eq!(requested.apps.classify("Unknown").0, AppAudioGroup::Pc);
        assert!(!requested.apps.classify("zoom").1.included);
        assert_eq!(requested.apps.classify("my player").1, AppAudioChoice { game: true, included: false });
    }

    #[test]
    fn groups_round_trip_through_the_settings_format_with_awkward_names() {
        let mut set = GroupSet::defaults();
        set.groups[0].members = vec![SourceId::App("Game; the, +sequel".into())];
        set.groups[0].name = "Jogo é 100%".into();
        set.groups[2].individual = true;
        set.groups[2].enabled = false;
        let line = format_groups(&set);
        assert!(!line.contains(' '), "one settings token: {line}");
        assert_eq!(parse_groups(&line).unwrap(), Some(set));
    }

    #[test]
    fn invalid_groups_are_rejected_when_stored() {
        assert!(parse_groups("a,A,a,ec,app:X;b,B,b,ec,app:x").is_err(), "same app in two groups");
        assert!(parse_groups("a,A,a,zz,-").is_err());
        assert!(parse_groups("a,A,a,ec,disk:x").is_err());
        assert_eq!(parse_groups("auto").unwrap(), None);
    }

    #[test]
    fn stored_groups_drive_the_requested_plan_names_and_isolation() {
        use crate::settings::Settings;
        let mut settings = Settings::default();
        settings.set("audio_groups", "game,Game,game,ec,app:Game.exe;chat,Discord,chat,ec,app:Discord;mic,Mic,mic,ec,mic;pc,PC,pc,ec,system").unwrap();
        let requested = settings.requested_audio(&AudioPlan::Mixed);
        let AudioPlan::Tracks(tracks) = &requested.plan else { panic!("tracks") };
        assert_eq!(tracks.iter().map(|t| t.number.get()).collect::<Vec<_>>(), [1, 2, 3, 4]);
        assert_eq!(requested.track_names.iter().map(|(_, n)| n.as_str()).collect::<Vec<_>>(), ["Game", "Discord", "Mic", "PC"]);
        assert!(requested.explicit_routes && requested.isolate_apps);
        let reloaded = {
            let mut copy = Settings::default();
            for field in settings.fields().split_ascii_whitespace() {
                if let Some((k, v)) = field.split_once('=') { let _ = copy.set(k, v); }
            }
            copy
        };
        assert_eq!(reloaded.requested_audio(&AudioPlan::Mixed), requested);
    }

    #[test]
    fn without_groups_the_older_routes_are_shown_as_migrated_groups() {
        use crate::settings::Settings;
        let mut settings = Settings::default();
        settings.set("audio_routes", "1=system,2=app:Game,3=mic").unwrap();
        let groups = settings.effective_groups();
        assert_eq!(groups.groups.iter().map(|g| g.id.as_str()).collect::<Vec<_>>(), ["pc", "track-2", "mic"]);
        assert_eq!(Settings::default().effective_groups(), GroupSet::defaults());
    }

    #[test]
    fn disabled_group_members_leave_no_holes_in_the_requested_tracks() {
        let mut settings = Settings::default();
        settings.set("audio_groups", "game,Game,game,ei,app:Game.exe+app:Disabled.exe;pc,PC,pc,ec,system;mic,Mic,mic,ec,mic").unwrap();
        settings.set("app_audio_disabled", "Disabled.exe").unwrap();
        settings.set("mic", "off").unwrap();
        let audio = settings.requested_audio(&AudioPlan::Mixed);
        assert!(audio.system_slot_matches(6));
        let AudioPlan::Tracks(tracks) = audio.plan else { panic!("expected tracks") };
        assert_eq!(tracks.iter().map(|track| track.number.get()).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(tracks[1].role, TrackRole::System);
        assert_eq!(audio.track_names.iter().map(|(_, name)| name.as_str()).collect::<Vec<_>>(), ["Game.exe", "PC"]);
    }

    #[test]
    fn legacy_noise_suppression_values_migrate_to_bool() {
        let mut settings = Settings::default();
        for (raw, expected_bool, expected_wire) in [
            ("off", false, "mic_noise_suppression=off"),
            ("false", false, "mic_noise_suppression=off"),
            ("0", false, "mic_noise_suppression=off"),
            ("on", true, "mic_noise_suppression=on"),
            ("true", true, "mic_noise_suppression=on"),
            ("standard", true, "mic_noise_suppression=on"),
            ("speex", true, "mic_noise_suppression=on"),
            ("rnnoise", true, "mic_noise_suppression=on"),
        ] {
            settings.set("mic_noise_suppression", raw).unwrap();
            assert_eq!(settings.audio.levels.mic_noise_suppression, Some(expected_bool), "raw={raw}");
            assert!(settings.audio.fields().iter().any(|f| f == expected_wire), "raw={raw}");
        }
        assert!(settings.set("mic_noise_suppression", "bogus").is_err());
    }
}
