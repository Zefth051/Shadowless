use std::{collections::BTreeMap, num::NonZeroU8};
use crate::{planned_tracks, AudioDegradation, AudioMode, AudioPlan, AudioTrack, Capabilities,
    PlannedTrack, Range, Separation, TrackRole};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioCapabilities {
    pub max_tracks: Option<u8>,
    pub per_app: bool,
    /// Whether the recorder confirmed application capture. `per_app` alone cannot tell "no" from "never asked".
    pub app_support: AppAudioSupport,
    pub separate_mic: bool,
    /// Advanced system audio uses the first track unoccupied by enabled stems.
    pub first_free_system_slot: bool,
    pub process_audio_availability: Option<String>,
    pub endpoints: bool,
    pub applications: bool,
    pub catalog_changes: bool,
    pub meters: bool,
    pub live_levels: bool,
    /// Per-role controls actually wired in the current GSR session.
    pub live_gain_roles: Option<LiveGainRoles>,
    pub live_devices: bool,
    pub live_app_choices: bool,
    pub engine_info: Option<crate::EngineInfo>,
    pub codecs: Vec<String>,
    pub bitrate_kbps: Option<Range>,
    pub automatic_bitrate: bool,
}

/// What the capture backend reported about per-application audio.
/// `Unconfirmed` = the recorder is too old to answer or the probe failed: application tracks are still attempted
/// (the original behaviour) and the uncertainty is reported; `Unsupported` = explicitly reported as unavailable.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AppAudioSupport {
    Supported,
    #[default]
    Unconfirmed,
    Unsupported,
}

impl AppAudioSupport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Supported => "supported",
            Self::Unconfirmed => "unconfirmed",
            Self::Unsupported => "unsupported",
        }
    }
}

impl From<Capabilities> for AudioCapabilities {
    fn from(caps: Capabilities) -> Self {
        Self {
            max_tracks: caps.dynamic_audio_tracks,
            live_app_choices: caps.engine_info.as_ref().and_then(crate::EngineInfo::dynamic_tracks).is_some(),
            engine_info: caps.engine_info,
            per_app: caps.per_app_audio,
            app_support: if caps.per_app_audio { AppAudioSupport::Supported } else { AppAudioSupport::Unsupported },
            separate_mic: caps.separate_mic,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AudioEntryKind {
    Output,
    Input,
    Application,
}

impl AudioEntryKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Output => "output",
            Self::Input => "input",
            Self::Application => "application",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioEntry {
    pub kind: AudioEntryKind,
    pub id: String,
    pub label: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioMeter {
    /// An endpoint or application identity from the audio catalog.
    pub kind: AudioEntryKind,
    pub id: String,
    /// Normalized peak in thousandths. 0 is silence, 1000 is full scale.
    pub peak: u16,
}

pub fn parse_mic_noise_suppression(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "off" | "false" | "0" => Some(false),
        "on" | "true" | "1" | "standard" | "speex" | "rnnoise" => Some(true),
        _ => None,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioLevels {
    pub system_gain: Option<u8>,
    pub system_mute: Option<bool>,
    pub mic_gain: Option<u8>,
    pub mic_mute: Option<bool>,
    pub mic_boost_db: Option<u8>,
    pub mic_noise_suppression: Option<bool>,
    pub mic_auto_sensitivity: Option<bool>,
    pub mic_sensitivity_db: Option<i8>,
    pub game_gain: Option<u8>,
    pub game_mute: Option<bool>,
    pub music_gain: Option<u8>,
    pub music_mute: Option<bool>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LiveGainRoles {
    pub system: bool,
    pub mic: bool,
    pub game: bool,
    pub music: bool,
}

impl LiveGainRoles {
    pub fn supports(self, key: &str) -> bool {
        match key {
            "system_gain" | "system_mute" => self.system,
            "mic_gain" | "mic_mute" | "mic_boost_db"
            | "mic_noise_suppression" | "mic_auto_sensitivity" | "mic_sensitivity_db" => self.mic,
            "game_gain" | "game_mute" => self.game,
            "music_gain" | "music_mute" => self.music,
            _ => true,
        }
    }

    pub fn any(self) -> bool {
        self.system || self.mic || self.game || self.music
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AudioRouting {
    #[default]
    Auto,
    Dynamic,
    Static,
    Legacy,
    /// Fixed device tracks, without per-application policy.
    Device,
}

pub const ADVANCED_APP_AUDIO: bool = false;
pub const AUDIO_EXCLUSIONS_ACK_REQUIRED: &str = "AudioExclusionsAcknowledgementRequired";

impl AudioRouting {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Dynamic => "dynamic",
            Self::Static => "static",
            Self::Legacy => "legacy",
            Self::Device => "device",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppAudioChoice {
    pub included: bool,
    pub game: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppAudioGroup {
    Game,
    Chat,
    Music,
    Pc,
}

impl AppAudioGroup {
    pub fn id(self) -> &'static str {
        match self {
            Self::Game => "game",
            Self::Chat => "chat",
            Self::Music => "music",
            Self::Pc => "pc",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioRule {
    pub pattern: String,
    pub exact: bool,
    pub group: AppAudioGroup,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppAudioPreferences {
    pub rules: Vec<AudioRule>,
    pub choices: BTreeMap<String, AppAudioChoice>,
    pub disabled: Vec<String>,
    pub selected_game: Option<String>,
}

impl AppAudioPreferences {
    /// Applications that are never recorded (explicit exclusions plus the own player unless included), deduplicated.
    pub fn excluded_names(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        let own = std::iter::once(OWN_PLAYER_AUDIO_NAME.to_owned());
        for name in own.chain(self.disabled.iter().cloned()).chain(self.choices.keys().cloned()) {
            if !self.classify(&name).1.included && !names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
                names.push(name);
            }
        }
        names
    }

    pub fn classify(&self, name: &str) -> (AppAudioGroup, AppAudioChoice) {
        let lower = name.to_ascii_lowercase();
        let choice = self.choices.iter().find_map(|(id, choice)| {
            id.eq_ignore_ascii_case(name).then_some(*choice)
        });
        let selected = self.selected_game.as_ref().is_some_and(|game| game.eq_ignore_ascii_case(name));
        let allow_game = choice.is_none_or(|choice| choice.game);
        let group = if selected && allow_game {
            AppAudioGroup::Game
        } else {
            self.rules.iter().find(|rule| {
                let pattern = rule.pattern.to_ascii_lowercase();
                (allow_game || rule.group != AppAudioGroup::Game)
                    && if rule.exact { lower == pattern } else { lower.contains(&pattern) }
            }).map_or_else(|| builtin_group(&lower), |rule| rule.group)
        };
        let choice = choice.unwrap_or(AppAudioChoice {
            included: !self.disabled.iter().any(|id| id.eq_ignore_ascii_case(name))
                && !lower.eq_ignore_ascii_case(OWN_PLAYER_AUDIO_NAME),
            game: group == AppAudioGroup::Game,
        });
        let group = if choice.game {
            AppAudioGroup::Game
        } else {
            group
        };
        (group, choice)
    }
}

/// The audio client name of Shadowless's own player (the 0.3 name, so migrated exclusions keep matching).
/// Excluded unless the user explicitly includes it.
pub const OWN_PLAYER_AUDIO_NAME: &str = "Shadowless player";

fn builtin_group(lower: &str) -> AppAudioGroup {
    const CHAT: &[&str] = &["discord", "teamspeak", "microsoft teams", "ms-teams", "zoom", "mumble", "slack", "skype", "vesktop",
        "webrtc voiceengine"];   // libwebrtc's stream name for voice calls (Discord desktop, other Electron voice apps)
    const MUSIC: &[&str] = &["spotify", "mpv", "vlc", "rhythmbox", "strawberry", "tidal", "audacious", "clementine", "foobar2000"];
    if lower == "teams" || CHAT.iter().any(|name| lower.contains(name)) {
        AppAudioGroup::Chat
    } else if MUSIC.iter().any(|name| lower.contains(name)) {
        AppAudioGroup::Music
    } else {
        AppAudioGroup::Pc
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioConfig {
    /// Source of truth for the track layout (0.4.0). `plan`, `routing` and `track_names` are derived from it by Core.
    pub mode: crate::AudioMode,
    /// Groups mode only: categories with their own track; the rest are merged into PC.
    pub separate: crate::Separation,
    pub plan: AudioPlan,
    pub routing: AudioRouting,
    pub apps: AppAudioPreferences,
    pub explicit_routes: bool,
    pub system_enabled: Option<bool>,
    pub mic_enabled: Option<bool>,
    pub isolate_apps: bool,
    /// None leaves the launch default. An empty string explicitly selects the OS default.
    pub output_device: Option<String>,
    pub input_device: Option<String>,
    /// Windows: also record the output for calls when it is another device. None is on.
    pub communications: Option<bool>,
    pub levels: AudioLevels,
    pub codec: Option<String>,
    pub bitrate_kbps: Option<u32>,
    /// Output track number -> title stored in the clip. Empty keeps the backend's own titles.
    pub track_names: Vec<(NonZeroU8, String)>,
    /// Legacy native Windows layout. Core clears it for mode-derived configurations.
    pub windows_routing: Option<WindowsAudioRouting>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsAudioRouting {
    pub advanced: bool,
    pub separate_game: bool,
    pub microphone_track: u8,
    pub routes: Vec<WindowsProcessAudioRoute>,
    /// A legacy record lacked the information needed to restore its routing.
    pub review_required: bool,
}

impl Default for WindowsAudioRouting {
    fn default() -> Self {
        Self { advanced: false, separate_game: false, microphone_track: 1, routes: Vec::new(), review_required: false }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsProcessAudioRoute {
    pub executable: String,
    pub track: u8,
    pub enabled: bool,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            mode: crate::AudioMode::default(),
            separate: crate::Separation::default(),
            plan: AudioPlan::Mixed,
            routing: AudioRouting::Auto,
            apps: AppAudioPreferences::default(),
            explicit_routes: false,
            system_enabled: None,
            mic_enabled: None,
            isolate_apps: false,
            output_device: None,
            input_device: None,
            communications: None,
            levels: AudioLevels::default(),
            codec: None,
            bitrate_kbps: None,
            track_names: Vec::new(),
            windows_routing: None,
        }
    }
}

impl AudioConfig {
    /// Compile the fixed slots and compatibility fields from a recording mode and its enabled sources.
    /// Backends use `mode` and `separate` for runtime application routing.
    pub fn set_mode_layout(&mut self, mode: AudioMode, separate: Separation) {
        let system = self.system_enabled.unwrap_or(true);
        let mic = self.mic_enabled.unwrap_or(false);
        self.mode = mode;
        self.separate = separate;
        self.routing = match mode {
            AudioMode::Single => AudioRouting::Legacy,
            AudioMode::Dual => AudioRouting::Static,
            AudioMode::Groups | AudioMode::Individual => AudioRouting::Dynamic,
        };
        self.isolate_apps = false;
        self.explicit_routes = true;
        self.windows_routing = None;
        self.track_names.clear();
        let mut tracks = Vec::new();
        for (index, track) in planned_tracks(mode, separate, system, mic).into_iter().enumerate() {
            let number = NonZeroU8::new(index as u8 + 1).expect("fixed audio tracks are one-based");
            self.track_names.push((number, track.title(mode).into()));
            if track == PlannedTrack::Pc && system {
                tracks.push(AudioTrack { number, role: TrackRole::System });
            }
            if track == PlannedTrack::Microphone || track == PlannedTrack::Pc && mic
                && mode == AudioMode::Groups && !separate.mic
            {
                tracks.push(AudioTrack { number, role: TrackRole::Microphone });
            }
        }
        self.plan = if mode == AudioMode::Single { AudioPlan::Mixed } else { AudioPlan::Tracks(tracks) };
    }

    pub fn changed_keys(&self, previous: &Self) -> Vec<&'static str> {
        let mut keys = Vec::new();
        macro_rules! changed {
            ($($key:literal => $($field:ident).+),+ $(,)?) => {
                $(if self.$($field).+ != previous.$($field).+ { keys.push($key); })+
            }
        }
        changed!(
            "audio_mode" => mode,
            "audio_separate" => separate,
            "audio_routes" => plan,
            "audio_routing" => routing,
            "audio_rules" => apps.rules,
            "audio_app_choices" => apps.choices,
            "app_audio_disabled" => apps.disabled,
            "system_audio" => system_enabled,
            "mic" => mic_enabled,
            "isolate_apps" => isolate_apps,
            "output_device" => output_device,
            "input_device" => input_device,
            "communications_audio" => communications,
            "system_gain" => levels.system_gain,
            "system_mute" => levels.system_mute,
            "mic_gain" => levels.mic_gain,
            "mic_mute" => levels.mic_mute,
            "mic_boost_db" => levels.mic_boost_db,
            "mic_noise_suppression" => levels.mic_noise_suppression,
            "mic_auto_sensitivity" => levels.mic_auto_sensitivity,
            "mic_sensitivity_db" => levels.mic_sensitivity_db,
            "game_gain" => levels.game_gain,
            "game_mute" => levels.game_mute,
            "music_gain" => levels.music_gain,
            "music_mute" => levels.music_mute,
            "audio_codec" => codec,
            "audio_bitrate_kbps" => bitrate_kbps,
        );
        if (self.explicit_routes != previous.explicit_routes || self.track_names != previous.track_names
            || self.windows_routing != previous.windows_routing) && !keys.contains(&"audio_routes") {
            keys.push("audio_routes");
        }
        keys
    }

    /// Windows advanced audio assigns system audio to the lowest unoccupied slot.
    pub fn system_slot_matches(&self, max: u8) -> bool {
        let AudioPlan::Tracks(tracks) = &self.plan else { return true };
        let Some(system) = tracks.iter().find(|t| t.role == TrackRole::System) else {
            return true;
        };
        first_free_system_slot(tracks, max) == Some(system.number)
    }

    pub fn resolve(&self, caps: &Capabilities, audio_caps: &AudioCapabilities) -> EffectiveAudio {
        let mut config = self.clone();
        let mut fallback = Vec::new();
        let plan = self.plan.resolve(caps);
        let degradation = plan.as_ref().err().map(|d| d.reason);
        if let Some(reason) = degradation {
            fallback.push(match reason {
                AudioDegradation::PerAppUnavailable => audio_caps
                    .process_audio_availability
                    .as_deref()
                    .filter(|reason| *reason != "Available")
                    .unwrap_or("PerAppUnavailable"),
                AudioDegradation::SeparateMicUnavailable => audio_caps
                    .process_audio_availability
                    .as_deref()
                    .filter(|reason| *reason != "Available")
                    .unwrap_or("SeparateMicUnavailable"),
                AudioDegradation::TrackLimit { .. } => "TrackLimit",
            }.into());
        }
        if degradation.is_none() && audio_caps.first_free_system_slot && !audio_caps.per_app
            && matches!(&self.plan, AudioPlan::Tracks(tracks) if !tracks.is_empty())
        {
            fallback.push(audio_caps.process_audio_availability.clone()
                .filter(|reason| reason != "Available")
                .unwrap_or_else(|| "PerAppUnavailable".into()));
        }
        if audio_caps.first_free_system_slot {
            if let AudioPlan::Tracks(tracks) = &mut config.plan {
                let slot = first_free_system_slot(tracks, audio_caps.max_tracks.unwrap_or(6));
                if let Some(index) = tracks.iter().position(|track| track.role == TrackRole::System) {
                    match slot {
                        Some(number) if number != tracks[index].number => {
                            tracks[index].number = number;
                            tracks.sort_by_key(|track| track.number);
                            fallback.push("ReservedSystemSlot".into());
                        }
                        None => {
                            tracks.remove(index);
                            fallback.push("NoFreeSystemTrack".into());
                        }
                        _ => {}
                    }
                }
            }
        }
        if !fallback.is_empty() {
            config.plan = AudioPlan::Mixed;
            // Carry source choices through a downgrade, even when both sources were split.
            if let AudioPlan::Tracks(tracks) = &self.plan {
                config.system_enabled = self.system_enabled.or(Some(
                    tracks.iter().any(|track| track.role == TrackRole::System),
                ));
                config.mic_enabled = self.mic_enabled.or(Some(
                    tracks.iter().any(|track| track.role == TrackRole::Microphone),
                ));
            }
        }
        if config.codec.as_ref().is_some_and(|codec| !audio_caps.codecs.contains(codec)) {
            config.codec = None;
            fallback.push("AudioCodecUnavailable".into());
        }
        if let Some(kbps) = config.bitrate_kbps {
            match audio_caps.bitrate_kbps {
                Some(_) if kbps == 0 && !audio_caps.automatic_bitrate => {
                    config.bitrate_kbps = None;
                    fallback.push("AudioBitrateAdjusted".into());
                }
                Some(range) if kbps != 0 => {
                    let adjusted = range.clamp(kbps);
                    config.bitrate_kbps = Some(adjusted);
                    if kbps != adjusted {
                        fallback.push("AudioBitrateAdjusted".into());
                    }
                }
                Some(_) => {}
                None => {
                    config.bitrate_kbps = None;
                    fallback.push("AudioBitrateUnavailable".into());
                }
            }
        }
        EffectiveAudio { config, fallback, skipped_apps: Vec::new() }
    }
}

fn first_free_system_slot(tracks: &[AudioTrack], max: u8) -> Option<std::num::NonZeroU8> {
    (1..=max).filter_map(std::num::NonZeroU8::new).find(|&number| {
        !tracks.iter().any(|t| t.number == number && t.role != TrackRole::System)
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveAudio {
    pub config: AudioConfig,
    pub fallback: Vec<String>,
    /// Application tracks the user configured that this capture cannot record. They are NOT replaced by system audio
    /// and stay in the stored settings; they come back when support does.
    pub skipped_apps: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioStatus {
    pub effective: Option<Box<EffectiveAudio>>,
    /// Preferences in use for this session and its automatic recovery.
    pub session: Option<Box<AudioConfig>>,
}

#[derive(Debug)]
pub enum AudioApplyError {
    UnsupportedGain(&'static str),
    Backend(crate::BackendError),
    Persist(std::io::Error),
}

pub type AudioCommit = Box<dyn FnOnce() -> std::io::Result<()> + Send>;


#[cfg(test)]
mod classification_tests {
    use super::*;

    #[test]
    fn explicit_non_game_uses_the_first_matching_non_game_rule() {
        let mut prefs = AppAudioPreferences {
            selected_game: Some("Discord Beta".into()),
            rules: [
                (AppAudioGroup::Game, "discord", false),
                (AppAudioGroup::Music, "Discord Beta", true),
                (AppAudioGroup::Chat, "discord", false),
            ].into_iter().map(|(group, pattern, exact)| AudioRule { group, pattern: pattern.into(), exact }).collect(),
            ..Default::default()
        };
        assert_eq!(prefs.classify("discord beta").0, AppAudioGroup::Game);
        assert!(!prefs.classify("shadowless player").1.included, "own player is excluded by default");
        assert_eq!(prefs.excluded_names(), [OWN_PLAYER_AUDIO_NAME]);
        prefs.choices.insert("DISCORD BETA".into(), AppAudioChoice { game: false, included: false });
        assert_eq!(prefs.classify("discord beta"), (AppAudioGroup::Music, AppAudioChoice { game: false, included: false }));
    }

    /// RC9 session A: Discord's call voices arrive as PipeWire stream "WEBRTC VoiceEngine" (libwebrtc's default
    /// name, also used by other Electron voice apps); it landed in PC, so muting PC silenced the call.
    #[test]
    fn webrtc_voice_streams_are_chat() {
        let prefs = AppAudioPreferences::default();
        assert_eq!(prefs.classify("WEBRTC VoiceEngine").0, AppAudioGroup::Chat);
        assert_eq!(prefs.classify("discord").0, AppAudioGroup::Chat);
        assert_eq!(prefs.classify("pw-play").0, AppAudioGroup::Pc);
    }
}
