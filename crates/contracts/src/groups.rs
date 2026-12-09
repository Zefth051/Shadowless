//! Audio groups: the user-facing routing model. Pure data and pure functions (no I/O, no platform knowledge).
//! A group set compiles to the existing track plan (`AudioTrack` list), so adapters only learn track *names*.
//! Identity (`SourceId`), display name, group membership and output track are separate concepts.
use crate::{AppIdentity, AudioTrack, TrackRole};
use std::collections::BTreeMap;
use std::num::NonZeroU8;

/// Stable identity of a capturable source. Devices stay selected through the existing input/output device
/// settings, so only the two device roles and applications appear here.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum SourceId {
    /// Application audio, by the recorder's application name (matched case-insensitively).
    App(String),
    Microphone,
    /// System audio: everything not captured by another enabled group.
    System,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    /// Stable slug (`game`, `chat`, `music`, `mic`, `pc` or custom). Never shown, never localized.
    pub id: String,
    pub name: String,
    pub icon: String,
    pub enabled: bool,
    /// false: one combined output track for the group; true: one track per member.
    pub individual: bool,
    pub members: Vec<SourceId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupSet {
    pub groups: Vec<Group>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupIssue {
    BadId(String),
    DuplicateId(String),
    EmptyName(String),
    BadApp(String),
    /// A source may belong to one group only (no accidental duplicate capture).
    DuplicateSource { source: SourceId, first: String, second: String },
    /// System audio already contains applications that share its track.
    SystemSharesTrackWithApp { group: String },
    /// More output tracks than the backend supports. Nothing is dropped: the user must regroup.
    TooManyTracks { needed: usize, max: u8 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compiled {
    pub tracks: Vec<AudioTrack>,
    /// Output track number -> title stored in the clip.
    pub names: Vec<(NonZeroU8, String)>,
    /// System track excludes applications captured by other groups.
    pub isolate_apps: bool,
}

pub const MAX_GROUPS: usize = 16;
pub const MAX_APPS_PER_GROUP: usize = 12;

impl GroupSet {
    /// Game, Chat, Music, Mic, PC. Mic and PC carry their built-in sources; the rest start empty.
    pub fn defaults() -> Self {
        let g = |id: &str, name: &str, members: Vec<SourceId>| Group {
            id: id.into(), name: name.into(), icon: id.into(), enabled: true, individual: false, members,
        };
        Self {
            groups: vec![
                g("game", "Game", vec![]),
                g("chat", "Chat", vec![]),
                g("music", "Music", vec![]),
                g("mic", "Microphone", vec![SourceId::Microphone]),
                g("pc", "PC", vec![SourceId::System]),
            ],
        }
    }

    pub fn validate(&self, max_tracks: u8) -> Vec<GroupIssue> {
        let mut issues = Vec::new();
        let mut ids = BTreeMap::new();
        let mut owner: BTreeMap<SourceId, &str> = BTreeMap::new();
        for group in &self.groups {
            let slug_ok = !group.id.is_empty() && group.id.len() <= 32
                && group.id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
            if !slug_ok {
                issues.push(GroupIssue::BadId(group.id.clone()));
            }
            if ids.insert(group.id.as_str(), ()).is_some() {
                issues.push(GroupIssue::DuplicateId(group.id.clone()));
            }
            if group.name.trim().is_empty() || group.name.len() > 64 || group.name.chars().any(|c| c.is_control() || c == '|') {
                issues.push(GroupIssue::EmptyName(group.id.clone()));
            }
            let apps = group.members.iter().filter(|m| matches!(m, SourceId::App(_))).count();
            for member in &group.members {
                if let SourceId::App(app) = member {
                    if app.trim().is_empty() || app.len() > 128 || app.chars().any(|c| c.is_control() || c == '|') || apps > MAX_APPS_PER_GROUP {
                        issues.push(GroupIssue::BadApp(app.clone()));
                    }
                }
                let key = match member {
                    SourceId::App(app) => SourceId::App(app.to_ascii_lowercase()),
                    other => other.clone(),
                };
                if group.enabled {
                    if let Some(first) = owner.insert(key, group.id.as_str()) {
                        issues.push(GroupIssue::DuplicateSource { source: member.clone(), first: first.into(), second: group.id.clone() });
                    }
                }
            }
            if group.enabled && !group.individual && group.members.contains(&SourceId::System) && apps > 0 {
                issues.push(GroupIssue::SystemSharesTrackWithApp { group: group.id.clone() });
            }
        }
        let needed = self.track_count();
        if needed > usize::from(max_tracks) {
            issues.push(GroupIssue::TooManyTracks { needed, max: max_tracks });
        }
        if self.groups.len() > MAX_GROUPS {
            issues.push(GroupIssue::BadId("too many groups".into()));
        }
        issues
    }

    /// Output tracks the enabled, non-empty groups need.
    pub fn track_count(&self) -> usize {
        self.groups.iter().filter(|g| g.enabled && !g.members.is_empty())
            .map(|g| if g.individual { g.members.len() } else { 1 }).sum()
    }

    /// Groups -> track plan. Tracks are numbered 1.. in group order; a configured but inactive source still
    /// gets its (silent) track so numbers and names stay stable. Never drops a source: errors instead.
    pub fn compile(&self, max_tracks: u8) -> Result<Compiled, Vec<GroupIssue>> {
        let issues = self.validate(max_tracks);
        if !issues.is_empty() {
            return Err(issues);
        }
        let (mut tracks, mut names, mut next) = (Vec::new(), Vec::new(), 1u8);
        let role = |m: &SourceId| match m {
            SourceId::App(app) => TrackRole::Application(AppIdentity(app.clone())),
            SourceId::Microphone => TrackRole::Microphone,
            SourceId::System => TrackRole::System,
        };
        let title = |m: &SourceId| match m {
            SourceId::App(app) => app.clone(),
            SourceId::Microphone => "Microphone".into(),
            SourceId::System => "PC".into(),
        };
        for group in self.groups.iter().filter(|g| g.enabled && !g.members.is_empty()) {
            if group.individual {
                for member in &group.members {
                    let number = NonZeroU8::new(next).expect("next starts at 1");
                    tracks.push(AudioTrack { number, role: role(member) });
                    names.push((number, title(member)));
                    next += 1;
                }
            } else {
                let number = NonZeroU8::new(next).expect("next starts at 1");
                tracks.extend(group.members.iter().map(|m| AudioTrack { number, role: role(m) }));
                names.push((number, group.name.clone()));
                next += 1;
            }
        }
        let system_track = tracks.iter().any(|t| t.role == TrackRole::System);
        let apps = tracks.iter().any(|t| matches!(t.role, TrackRole::Application(_)));
        Ok(Compiled { tracks, names, isolate_apps: system_track && apps })
    }

    /// Existing `audio_routes` (track list) -> groups: one group per distinct track number, in track order. System
    /// becomes `pc`, the microphone `mic`, applications a combined group named after them. The compiled plan equals
    /// the old one except that numbers are made contiguous.
    pub fn from_routes(routes: &[AudioTrack]) -> Self {
        let mut numbers: Vec<u8> = routes.iter().map(|t| t.number.get()).collect();
        numbers.sort_unstable();
        numbers.dedup();
        let mut groups = Vec::new();
        for number in numbers {
            let members: Vec<SourceId> = routes.iter().filter(|t| t.number.get() == number).map(|t| match &t.role {
                TrackRole::System => SourceId::System,
                TrackRole::Microphone => SourceId::Microphone,
                TrackRole::Application(app) => SourceId::App(app.0.clone()),
            }).collect();
            let (id, name) = match members.as_slice() {
                [SourceId::System] => ("pc".to_owned(), "PC".to_owned()),
                [SourceId::Microphone] => ("mic".to_owned(), "Microphone".to_owned()),
                _ => {
                    let apps: Vec<String> = members.iter().map(|m| match m {
                        SourceId::App(app) => app.clone(),
                        SourceId::Microphone => "Microphone".into(),
                        SourceId::System => "PC".into(),
                    }).collect();
                    (format!("track-{number}"), apps.join(" + "))
                }
            };
            groups.push(Group { icon: id.clone(), id, name, enabled: true, individual: false, members });
        }
        Self { groups }
    }

    /// Legacy "four tracks" (PC 1, Game 2, Music 3, Microphone 4) -> the default groups with the chosen applications.
    pub fn from_four_tracks(game: &[String], music: &[String]) -> Self {
        let mut set = Self::defaults();
        for group in &mut set.groups {
            match group.id.as_str() {
                "game" => group.members = game.iter().cloned().map(SourceId::App).collect(),
                "music" => group.members = music.iter().cloned().map(SourceId::App).collect(),
                _ => {}
            }
        }
        // Legacy order: PC first, then Game, Music, Microphone. Chat did not exist.
        set.groups.retain(|g| g.id != "chat");
        set.groups.sort_by_key(|g| match g.id.as_str() { "pc" => 0, "game" => 1, "music" => 2, _ => 3 });
        set
    }
}

/// Settings wire format (`audio_groups`): `auto` clears; otherwise `id,name,icon,flags,member+member;...` with every
/// text field `%XX`-escaped, flags `e|d` (enabled/disabled) then `c|i` (combined/individual), members `app:NAME`,
/// `mic` or `system`. Shared by Core (storage) and the UI (editing) so there is one implementation.
pub mod wire {
    use super::{Group, GroupSet, SourceId};

    pub fn escape(text: &str) -> String {
        let mut out = String::new();
        for b in text.bytes() {
            if b.is_ascii_alphanumeric() || b"._-:@".contains(&b) {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out
    }

    pub fn unescape(text: &str) -> Option<String> {
        let bytes = text.as_bytes();
        let (mut out, mut i) = (Vec::new(), 0);
        while i < bytes.len() {
            if bytes[i] == b'%' {
                let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        String::from_utf8(out).ok()
    }

    fn app_id(value: &str) -> Result<String, String> {
        unescape(value)
            .filter(|id| !id.trim().is_empty() && id.len() <= 128 && !id.chars().any(|c| c.is_control() || c == '|'))
            .ok_or_else(|| "invalid application identity".into())
    }

    pub fn parse(value: &str) -> Result<Option<GroupSet>, String> {
        if value == "auto" {
            return Ok(None);
        }
        let text = |s: &str| unescape(s).ok_or_else(|| "bad escape in audio group".to_owned());
        let mut groups = Vec::new();
        for entry in value.split(';').filter(|e| !e.is_empty()) {
            let fields: Vec<&str> = entry.split(',').collect();
            let [id, name, icon, flags, members] = fields.as_slice() else { return Err("expected id,name,icon,flags,members".into()) };
            let (enabled, individual) = match *flags {
                "ec" => (true, false), "ei" => (true, true), "dc" => (false, false), "di" => (false, true),
                _ => return Err("group flags must be ec, ei, dc or di".into()),
            };
            let members = members.split('+').filter(|m| !m.is_empty() && *m != "-").map(|m| match m {
                "mic" => Ok(SourceId::Microphone),
                "system" => Ok(SourceId::System),
                other => other.strip_prefix("app:").ok_or_else(|| "member must be app:NAME, mic or system".to_owned())
                    .and_then(app_id).map(SourceId::App),
            }).collect::<Result<Vec<_>, _>>()?;
            groups.push(Group { id: text(id)?, name: text(name)?, icon: text(icon)?, enabled, individual, members });
        }
        let set = GroupSet { groups };
        // Structural rules only; the per-backend track limit is judged against the capabilities, not here.
        let issues = set.validate(u8::MAX);
        if !issues.is_empty() {
            return Err(format!("invalid audio groups: {issues:?}"));
        }
        Ok(Some(set))
    }

    pub fn format(set: &GroupSet) -> String {
        if set.groups.is_empty() {
            return "-".into();
        }
        set.groups.iter().map(|g: &Group| {
            let members = if g.members.is_empty() { "-".into() } else {
                g.members.iter().map(|m| match m {
                    SourceId::App(app) => format!("app:{}", escape(app)),
                    SourceId::Microphone => "mic".into(),
                    SourceId::System => "system".into(),
                }).collect::<Vec<_>>().join("+")
            };
            format!("{},{},{},{}{},{}", escape(&g.id), escape(&g.name), escape(&g.icon),
                if g.enabled { 'e' } else { 'd' }, if g.individual { 'i' } else { 'c' }, members)
        }).collect::<Vec<_>>().join(";")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str) -> SourceId { SourceId::App(name.into()) }
    fn group(id: &str, individual: bool, members: Vec<SourceId>) -> Group {
        Group { id: id.into(), name: id.to_uppercase(), icon: id.into(), enabled: true, individual, members }
    }
    fn n(v: u8) -> NonZeroU8 { NonZeroU8::new(v).unwrap() }

    #[test]
    fn defaults_compile_to_mic_and_pc_only_and_empty_groups_make_no_track() {
        let compiled = GroupSet::defaults().compile(6).unwrap();
        assert_eq!(compiled.tracks, vec![
            AudioTrack { number: n(1), role: TrackRole::Microphone },
            AudioTrack { number: n(2), role: TrackRole::System },
        ]);
        assert_eq!(compiled.names, vec![(n(1), "Microphone".into()), (n(2), "PC".into())]);
        assert!(!compiled.isolate_apps, "no application is captured elsewhere, nothing to exclude");
    }

    #[test]
    fn combined_group_shares_one_track_individual_group_splits_and_pc_excludes_both() {
        let mut set = GroupSet::defaults();
        set.groups[0].members = vec![app("Game.exe")];
        set.groups[1].members = vec![app("Discord"), app("Teams")];
        set.groups[2].individual = true;
        set.groups[2].members = vec![app("Spotify"), app("mpv")];
        let compiled = set.compile(6).unwrap();
        let by_number = |k: u8| compiled.tracks.iter().filter(|t| t.number == n(k)).map(|t| t.role.clone()).collect::<Vec<_>>();
        assert_eq!(by_number(1), vec![TrackRole::Application(AppIdentity("Game.exe".into()))]);
        assert_eq!(by_number(2).len(), 2, "Discord and Teams share the Chat track");
        assert_eq!(by_number(3), vec![TrackRole::Application(AppIdentity("Spotify".into()))]);
        assert_eq!(by_number(4), vec![TrackRole::Application(AppIdentity("mpv".into()))]);
        assert_eq!(compiled.names.iter().map(|(_, s)| s.as_str()).collect::<Vec<_>>(),
            ["Game", "Chat", "Spotify", "mpv", "Microphone", "PC"]);
        assert!(compiled.isolate_apps, "PC is the remainder: every grouped app is excluded from it");
    }

    #[test]
    fn a_source_cannot_be_captured_by_two_groups_even_with_different_case() {
        let mut set = GroupSet::defaults();
        set.groups[0].members = vec![app("Discord")];
        set.groups[1].members = vec![app("discord")];
        let issues = set.compile(6).unwrap_err();
        assert!(issues.iter().any(|i| matches!(i, GroupIssue::DuplicateSource { first, second, .. } if first == "game" && second == "chat")));
    }

    #[test]
    fn disabled_groups_release_their_sources_and_tracks() {
        let mut set = GroupSet::defaults();
        set.groups[0].members = vec![app("Discord")];
        set.groups[1].members = vec![app("Discord")];
        set.groups[1].enabled = false;
        assert!(set.compile(6).is_ok());
        assert_eq!(set.track_count(), 3);
    }

    #[test]
    fn exceeding_the_backend_limit_is_an_error_never_a_silent_drop() {
        let mut set = GroupSet::defaults();
        set.groups[2].individual = true;
        set.groups[2].members = (0..5).map(|i| app(&format!("a{i}"))).collect();
        assert_eq!(set.track_count(), 7);
        let issues = set.compile(6).unwrap_err();
        assert_eq!(issues, vec![GroupIssue::TooManyTracks { needed: 7, max: 6 }]);
        assert!(set.compile(7).is_ok(), "a backend that verified more tracks accepts the same set");
    }

    #[test]
    fn system_cannot_share_a_combined_track_with_an_application() {
        let mut set = GroupSet::defaults();
        set.groups[4].members = vec![SourceId::System, app("mpv")];
        assert!(set.compile(6).unwrap_err().contains(&GroupIssue::SystemSharesTrackWithApp { group: "pc".into() }));
    }

    #[test]
    fn rejects_bad_ids_names_and_application_identities() {
        let mut set = GroupSet { groups: vec![group("Bad Id", false, vec![app("a|b")]), group("x", false, vec![]), group("x", false, vec![])] };
        set.groups[1].name = " ".into();
        let issues = set.validate(6);
        assert!(issues.contains(&GroupIssue::BadId("Bad Id".into())));
        assert!(issues.contains(&GroupIssue::BadApp("a|b".into())));
        assert!(issues.contains(&GroupIssue::EmptyName("x".into())));
        assert!(issues.contains(&GroupIssue::DuplicateId("x".into())));
    }

    #[test]
    fn legacy_routes_migrate_to_groups_that_compile_back_to_the_same_plan() {
        let route = |number: u8, role: TrackRole| AudioTrack { number: n(number), role };
        let legacy = vec![
            route(1, TrackRole::System),
            route(2, TrackRole::Application(AppIdentity("Game".into()))),
            route(2, TrackRole::Application(AppIdentity("Chat".into()))),
            route(3, TrackRole::Microphone),
        ];
        let compiled = GroupSet::from_routes(&legacy).compile(6).unwrap();
        assert_eq!(compiled.tracks, legacy);
        assert_eq!(compiled.names[1].1, "Game + Chat");
    }

    #[test]
    fn migration_makes_track_numbers_contiguous_and_keeps_order() {
        let legacy = vec![
            AudioTrack { number: n(2), role: TrackRole::Microphone },
            AudioTrack { number: n(5), role: TrackRole::System },
        ];
        let compiled = GroupSet::from_routes(&legacy).compile(6).unwrap();
        assert_eq!(compiled.tracks.iter().map(|t| t.number.get()).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(compiled.tracks[0].role, TrackRole::Microphone);
    }

    #[test]
    fn legacy_four_tracks_keep_their_fixed_numbers() {
        let set = GroupSet::from_four_tracks(&["Game.exe".into()], &["Spotify".into()]);
        let compiled = set.compile(6).unwrap();
        let role_of = |k: u8| compiled.tracks.iter().find(|t| t.number == n(k)).unwrap().role.clone();
        assert_eq!(role_of(1), TrackRole::System);
        assert_eq!(role_of(2), TrackRole::Application(AppIdentity("Game.exe".into())));
        assert_eq!(role_of(3), TrackRole::Application(AppIdentity("Spotify".into())));
        assert_eq!(role_of(4), TrackRole::Microphone);
    }

    #[test]
    fn four_tracks_with_no_apps_assigned_still_yield_pc_and_microphone_only() {
        let compiled = GroupSet::from_four_tracks(&[], &[]).compile(6).unwrap();
        assert_eq!(compiled.tracks.len(), 2);
    }
}
