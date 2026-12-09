use std::num::NonZeroU8;
use crate::{AudioDegradation, AudioPlan, AudioTrack, Capabilities, Range, TrackRole};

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
    pub live_devices: bool,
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioLevels {
    pub system_gain: Option<u8>,
    pub system_mute: Option<bool>,
    pub mic_gain: Option<u8>,
    pub mic_mute: Option<bool>,
    pub mic_boost_db: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioConfig {
    pub plan: AudioPlan,
    pub explicit_routes: bool,
    pub system_enabled: Option<bool>,
    pub mic_enabled: Option<bool>,
    pub isolate_apps: bool,
    /// None leaves the launch default. An empty string explicitly selects the OS default.
    pub output_device: Option<String>,
    pub input_device: Option<String>,
    pub levels: AudioLevels,
    pub codec: Option<String>,
    pub bitrate_kbps: Option<u32>,
    /// Output track number -> title stored in the clip. Empty keeps the backend's own titles.
    pub track_names: Vec<(NonZeroU8, String)>,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            plan: AudioPlan::Mixed,
            explicit_routes: false,
            system_enabled: None,
            mic_enabled: None,
            isolate_apps: false,
            output_device: None,
            input_device: None,
            levels: AudioLevels::default(),
            codec: None,
            bitrate_kbps: None,
            track_names: Vec::new(),
        }
    }
}

impl AudioConfig {
    pub fn changed_keys(&self, previous: &Self) -> Vec<&'static str> {
        let mut keys = Vec::new();
        macro_rules! changed {
            ($($key:literal => $($field:ident).+),+ $(,)?) => {
                $(if self.$($field).+ != previous.$($field).+ { keys.push($key); })+
            }
        }
        changed!(
            "audio_routes" => plan,
            "system_audio" => system_enabled,
            "mic" => mic_enabled,
            "isolate_apps" => isolate_apps,
            "output_device" => output_device,
            "input_device" => input_device,
            "system_gain" => levels.system_gain,
            "system_mute" => levels.system_mute,
            "mic_gain" => levels.mic_gain,
            "mic_mute" => levels.mic_mute,
            "mic_boost_db" => levels.mic_boost_db,
            "audio_codec" => codec,
            "audio_bitrate_kbps" => bitrate_kbps,
        );
        if (self.explicit_routes != previous.explicit_routes || self.track_names != previous.track_names) && !keys.contains(&"audio_routes") {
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
    Backend(crate::BackendError),
    Persist(std::io::Error),
}

pub type AudioCommit = Box<dyn FnOnce() -> std::io::Result<()> + Send>;

