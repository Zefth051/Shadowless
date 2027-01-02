//! One-time conversion of the stored 0.3 and early 0.4 track layouts.
use super::{flag, variant, Variant};
use crate::Settings;
use contracts::{
    AppAudioGroup, AppAudioPreferences, AppIdentity, AudioMode, AudioPlan, AudioRouting,
    AudioTrack, GroupSet, Separation, SourceId, TrackRole, WindowsAudioRouting,
};
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ProfileKind {
    Linux,
    Windows,
}

pub(super) struct Conversion {
    pub(super) mode: AudioMode,
    pub(super) separate: Separation,
    pub(super) system: Option<bool>,
    pub(super) mic: Option<bool>,
    pub(super) notices: Vec<&'static str>,
}

impl Conversion {
    fn new(mode: AudioMode) -> Self {
        Self {
            mode,
            separate: Separation::default(),
            system: None,
            mic: None,
            notices: Vec::new(),
        }
    }
}

pub(super) fn convert(
    settings: &Settings,
    platform: ProfileKind,
    legacy: Option<&BTreeMap<String, String>>,
    fresh: bool,
) -> Conversion {
    use AudioMode::*;
    let audio = &settings.audio;
    let mut prefs = settings.app_audio_preferences();
    // Only the built-ins and saved game designations are evidence for migration.
    prefs.rules.clear();
    let route_choices = |tracks: &[AudioTrack]| {
        tracks
            .iter()
            .filter(|track| match &track.role {
                TrackRole::Application(app) => {
                    prefs.classify(&app.0).1.included
                        && !audio
                            .disabled_apps
                            .iter()
                            .any(|id| id.eq_ignore_ascii_case(&app.0))
                }
                TrackRole::System => audio.system_enabled != Some(false),
                TrackRole::Microphone => settings.mic != Some(false),
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    let group_layout = audio.groups.as_ref().and_then(|groups| {
        groups
            .compile(u8::MAX)
            .ok()
            .map(|compiled| from_tracks(&route_choices(&compiled.tracks), Some(groups), &prefs))
    });
    let explicit_layout = group_layout.or_else(|| {
        audio
            .routes
            .as_ref()
            .map(|routes| from_tracks(&route_choices(routes), None, &prefs))
    });
    let native = audio
        .windows_routing
        .as_ref()
        .filter(|_| platform == ProfileKind::Windows && audio.routing == AudioRouting::Auto);
    let linux_override = if platform == ProfileKind::Linux {
        match audio.routing {
            AudioRouting::Dynamic => Some(Individual),
            AudioRouting::Static => Some(Dual),
            _ => None,
        }
    } else {
        None
    };
    let mut conversion = if let Some(mode) = linux_override {
        let mut converted = explicit_layout.unwrap_or_else(|| Conversion::new(mode));
        converted.mode = mode;
        converted
    } else if let Some(layout) = explicit_layout {
        layout
    } else if !settings.apps.is_empty() {
        let Some(AudioPlan::Tracks(tracks)) = settings.audio_plan() else {
            unreachable!("legacy apps have tracks")
        };
        let mut converted = from_tracks(&route_choices(&tracks), None, &prefs);
        // This setting supplied an app map, while device switches remained independent.
        converted.system = None;
        converted.mic = None;
        converted
    } else if let Some(native) = native {
        from_windows(native, settings, &prefs)
    } else if let Some(legacy) = legacy.filter(|_| platform == ProfileKind::Linux) {
        from_linux(legacy, settings, &prefs)
    } else {
        Conversion::new(
            // A new profile starts with the one track that every player and Discord can play.
            if !fresh && platform == ProfileKind::Linux && audio.routing != AudioRouting::Legacy {
                Dual
            } else {
                Single
            },
        )
    };
    if let Some(separate) = audio.separate {
        conversion.separate = separate;
    }
    conversion
}

fn from_tracks(
    tracks: &[AudioTrack],
    groups: Option<&GroupSet>,
    prefs: &AppAudioPreferences,
) -> Conversion {
    let slot = |role| {
        tracks
            .iter()
            .find(|track| track.role == role)
            .map(|track| track.number)
    };
    let pc = slot(TrackRole::System);
    let mic = slot(TrackRole::Microphone);
    let mut slots = BTreeMap::new();
    for track in tracks {
        *slots.entry(track.number).or_insert(0) += 1;
    }
    let apps = tracks
        .iter()
        .filter_map(|track| match &track.role {
            TrackRole::Application(app) => Some((app, track.number)),
            _ => None,
        })
        .collect::<Vec<_>>();
    let canonical = GroupSet::defaults();
    let manual = groups.is_some_and(|groups| {
        groups.groups.iter().any(|group| {
            !canonical
                .groups
                .iter()
                .any(|known| known.id == group.id && known.name == group.name)
                || group
                    .members
                    .iter()
                    .any(|member| matches!(member, SourceId::App(_)))
        })
    });
    let app_cards = groups.is_some_and(|groups| {
        groups
            .groups
            .iter()
            .any(|group| matches!(group.id.as_str(), "game" | "chat" | "music"))
    });
    let split_devices = matches!((pc, mic), (Some(pc), Some(mic)) if pc != mic);
    let mode = if !apps.is_empty() && apps.iter().all(|(_, track)| slots[track] == 1) {
        AudioMode::Individual
    } else if manual || app_cards || !apps.is_empty() {
        AudioMode::Groups
    } else if split_devices {
        AudioMode::Dual
    } else {
        AudioMode::Single
    };
    let mut converted = Conversion::new(mode);
    converted.system = Some(pc.is_some());
    converted.mic = Some(mic.is_some());
    if manual {
        converted.notices.push("Custom audio group names and manual assignments were replaced by automatic categories.");
    } else if !apps.is_empty() || app_cards {
        let mut mask = Separation {
            game: false,
            chat: false,
            music: false,
            mic: mic.is_some_and(|number| slots[&number] == 1),
        };
        for (app, _) in apps.iter().filter(|(_, track)| Some(*track) != pc) {
            match prefs.classify(&app.0).0 {
                AppAudioGroup::Game => mask.game = true,
                AppAudioGroup::Chat => mask.chat = true,
                AppAudioGroup::Music => mask.music = true,
                AppAudioGroup::Pc => {}
            }
        }
        let enabled = |id| {
            groups.and_then(|groups| {
                groups
                    .groups
                    .iter()
                    .find(|group| group.id == id)
                    .map(|group| group.enabled)
            })
        };
        mask.game = enabled("game").unwrap_or(mask.game);
        mask.chat = enabled("chat").unwrap_or(mask.chat);
        mask.music = enabled("music").unwrap_or(mask.music);
        mask.mic = enabled("mic").unwrap_or(mask.mic);
        converted.separate = mask;
    }
    if !manual && !apps.is_empty() {
        converted
            .notices
            .push("Previous manual application assignments were replaced by automatic routing.");
    }
    if slots
        .keys()
        .enumerate()
        .any(|(index, slot)| usize::from(slot.get()) != index + 1)
    {
        converted
            .notices
            .push("Previous audio track numbers were made contiguous.");
    }
    converted
}

fn from_windows(
    native: &WindowsAudioRouting,
    settings: &Settings,
    prefs: &AppAudioPreferences,
) -> Conversion {
    if native.review_required {
        let mut conversion = Conversion::new(AudioMode::Single);
        conversion
            .notices
            .push("The previous Windows audio layout could not be restored. Using mixed audio.");
        return conversion;
    }
    if !native.advanced {
        return if native.separate_game {
            Conversion {
                separate: Separation {
                    game: true,
                    chat: false,
                    music: false,
                    mic: true,
                },
                ..Conversion::new(AudioMode::Groups)
            }
        } else {
            Conversion::new(AudioMode::Single)
        };
    }
    let mut tracks = native
        .routes
        .iter()
        .filter(|route| route.enabled)
        .map(|route| AudioTrack {
            number: route.track.try_into().expect("validated Windows track"),
            role: TrackRole::Application(AppIdentity(route.executable.clone())),
        })
        .collect::<Vec<_>>();
    if settings.mic == Some(true) {
        tracks.push(AudioTrack {
            number: native
                .microphone_track
                .try_into()
                .expect("validated Windows mic track"),
            role: TrackRole::Microphone,
        });
    }
    let system_slot = (1..=6)
        .filter_map(std::num::NonZeroU8::new)
        .find(|number| tracks.iter().all(|track| track.number != *number));
    if let Some(number) = system_slot.filter(|_| settings.audio.system_enabled != Some(false)) {
        tracks.push(AudioTrack {
            number,
            role: TrackRole::System,
        });
    }
    let mut conversion = from_tracks(&tracks, None, prefs);
    // Native advanced routing had no source switches of its own.
    conversion.system = None;
    conversion.mic = None;
    if native.routes.iter().any(|route| !route.enabled) {
        conversion.notices.push(
            "Disabled Windows application assignments were left out of the converted layout.",
        );
    }
    conversion
}

fn from_linux(
    legacy: &BTreeMap<String, String>,
    settings: &Settings,
    prefs: &AppAudioPreferences,
) -> Conversion {
    let value = |key| legacy.get(key).map(String::as_str);
    let enabled = |key| value(key).and_then(flag) == Some("on");
    if enabled("audio/fourTrackMode") {
        return Conversion {
            separate: Separation {
                game: true,
                chat: false,
                music: true,
                mic: true,
            },
            notices: vec![
                "The previous Game and Music selections were replaced by automatic classification.",
            ],
            ..Conversion::new(AudioMode::Groups)
        };
    }
    if enabled("audio/applicationMode") {
        let map = value("audio/applicationTracks")
            .and_then(variant)
            .and_then(|value| {
                let Variant::Map(map) = value else {
                    return None;
                };
                map.values()
                    .all(|value| matches!(value, Variant::Int(track) if (0..=6).contains(track)))
                    .then_some(map)
            });
        if let Some(map) = map {
            let mut tracks = map
                .into_iter()
                .filter_map(|(name, value)| {
                    let Variant::Int(track) = value else {
                        return None;
                    };
                    let number = std::num::NonZeroU8::new(track as u8)?;
                    prefs.classify(&name).1.included.then(|| AudioTrack {
                        number,
                        role: TrackRole::Application(AppIdentity(name)),
                    })
                })
                .collect::<Vec<_>>();
            let legacy_track = |key| {
                value(key)
                    .and_then(|value| value.parse::<u8>().ok())
                    .filter(|&number| number <= 6)
            };
            let pc = legacy_track("audio/pcTrack").unwrap_or(1);
            let microphone_track = legacy_track("audio/microphoneTrack");
            let mic = microphone_track.unwrap_or(2);
            for (enabled, number, role) in [
                (
                    settings.audio.system_enabled != Some(false),
                    pc,
                    TrackRole::System,
                ),
                (
                    settings.mic.unwrap_or(microphone_track.is_some()),
                    mic,
                    TrackRole::Microphone,
                ),
            ] {
                if let Some(number) = std::num::NonZeroU8::new(number).filter(|_| enabled) {
                    tracks.push(AudioTrack { number, role });
                }
            }
            let mut conversion = from_tracks(&tracks, None, prefs);
            conversion.system = legacy_track("audio/pcTrack").map(|track| track != 0);
            conversion.mic = microphone_track.map(|track| track != 0);
            return conversion;
        }
        let mut conversion = Conversion::new(AudioMode::Individual);
        conversion
            .notices
            .push("The previous per-application track map was unavailable.");
        return conversion;
    }
    Conversion::new(
        if value("audio/dynamicApplicationMode").and_then(flag) == Some("off") {
            AudioMode::Dual
        } else {
            AudioMode::Individual
        },
    )
}
