use super::{escape, parse_flag, Settings};
use contracts::{AppIdentity, AudioConfig, AudioLevels, AudioPlan, AudioTrack, TrackRole};
use std::collections::BTreeSet;
use std::num::NonZeroU8;

pub(crate) const AUDIO_KEYS: &[&str] = &[
    "audio_routes", "system_audio", "mic", "app_audio", "app_audio_disabled", "isolate_apps", "output_device",
    "input_device", "system_gain", "system_mute", "mic_gain", "mic_mute", "mic_boost_db",
    "audio_codec", "audio_bitrate_kbps",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioPreferences {
    pub(crate) routes: Option<Vec<AudioTrack>>,
    pub(crate) system_enabled: Option<bool>,
    pub(crate) disabled_apps: Vec<String>,
    pub(crate) levels: AudioLevels,
    pub(crate) codec: Option<String>,
    pub(crate) bitrate_kbps: Option<u32>,
    pub(crate) output_default: bool,
    pub(crate) input_default: bool,
}

impl AudioPreferences {
    pub(super) fn set(&mut self, key: &str, value: &str) -> Result<bool, String> {
        match key {
            "audio_routes" => self.routes = parse_routes(value)?,
            "system_audio" => self.system_enabled = Some(parse_flag(value)?),
            "app_audio_disabled" => self.disabled_apps = disabled_apps(value)?,
            "system_gain" => self.levels.system_gain = Some(percent(value)?),
            "system_mute" => self.levels.system_mute = Some(parse_flag(value)?),
            "mic_gain" => self.levels.mic_gain = Some(percent(value)?),
            "mic_mute" => self.levels.mic_mute = Some(parse_flag(value)?),
            "mic_boost_db" => {
                self.levels.mic_boost_db = Some(value.parse::<u8>().ok().filter(|&n| n <= 20)
                    .ok_or("mic_boost_db must be 0..=20")?);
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
        if let Some(routes) = &self.routes {
            fields.push(format!("audio_routes={}", format_routes(routes)));
        }
        if !self.disabled_apps.is_empty() {
            fields.push(format!("app_audio_disabled={}", self.disabled_apps.iter()
                .map(|id| escape(id)).collect::<Vec<_>>().join(",")));
        }
        for (key, value) in [
            ("system_audio", self.system_enabled),
            ("system_mute", self.levels.system_mute),
            ("mic_mute", self.levels.mic_mute),
        ] {
            if let Some(on) = value {
                fields.push(format!("{key}={}", if on { "on" } else { "off" }));
            }
        }
        for (key, value) in [
            ("system_gain", self.levels.system_gain.map(u32::from)),
            ("mic_gain", self.levels.mic_gain.map(u32::from)),
            ("mic_boost_db", self.levels.mic_boost_db.map(u32::from)),
            ("audio_bitrate_kbps", self.bitrate_kbps),
        ] {
            if let Some(n) = value {
                fields.push(format!("{key}={n}"));
            }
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
    pub(crate) fn requested_audio(&self, launch: &AudioPlan) -> AudioConfig {
        let prefs = &self.audio;
        let mut system_enabled = prefs.system_enabled;
        let mut mic_enabled = self.mic;
        let mut plan = self.audio_plan().unwrap_or_else(|| launch.clone());
        if let Some(routes) = &prefs.routes {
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
        }
        AudioConfig {
            plan,
            system_enabled,
            mic_enabled,
            explicit_routes: prefs.routes.is_some(),
            isolate_apps: self.isolate_apps == Some(true),
            output_device: self.output_device.clone().or_else(|| prefs.output_default.then(String::new)),
            input_device: self.input_device.clone().or_else(|| prefs.input_default.then(String::new)),
            levels: prefs.levels.clone(),
            codec: prefs.codec.clone(),
            bitrate_kbps: prefs.bitrate_kbps,
        }
    }

    pub(crate) fn audio_line(&self) -> String {
        self.fields().split_ascii_whitespace()
            .filter(|field| field.split_once('=').is_some_and(|(key, _)| AUDIO_KEYS.contains(&key)))
            .collect::<Vec<_>>()
            .join(" ")
    }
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
