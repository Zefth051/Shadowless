use super::{escape, parse_flag, Settings};
use contracts::{AppIdentity, AudioConfig, AudioLevels, AudioPlan, AudioTrack, GroupSet, TrackRole};
#[cfg(test)]
use contracts::SourceId;
use std::collections::BTreeSet;
use std::num::NonZeroU8;

pub(crate) const AUDIO_KEYS: &[&str] = &[
    "audio_routes", "audio_groups", "system_audio", "mic", "app_audio", "app_audio_disabled", "isolate_apps", "output_device",
    "input_device", "system_gain", "system_mute", "mic_gain", "mic_mute", "mic_boost_db",
    "audio_codec", "audio_bitrate_kbps",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioPreferences {
    pub(crate) routes: Option<Vec<AudioTrack>>,
    /// User-facing routing (groups). When present it replaces `routes`/`app_audio` at capture time.
    pub(crate) groups: Option<GroupSet>,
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
            "audio_groups" => self.groups = parse_groups(value)?,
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
        if let Some(groups) = &self.groups {
            fields.push(format!("audio_groups={}", format_groups(groups)));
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
            plan,
            system_enabled,
            mic_enabled,
            explicit_routes: routes.is_some(),
            isolate_apps: isolate,
            output_device: self.output_device.clone().or_else(|| prefs.output_default.then(String::new)),
            input_device: self.input_device.clone().or_else(|| prefs.input_default.then(String::new)),
            levels: prefs.levels.clone(),
            codec: prefs.codec.clone(),
            bitrate_kbps: prefs.bitrate_kbps,
            track_names,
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
}
