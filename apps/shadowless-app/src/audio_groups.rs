//! Audio groups as the settings page edits them: pure view-model and edit operations over `GroupSet`
//! (no UI, no I/O). Detected sources come from Core; assignments never depend on detection, so a source that is
//! assigned but not running stays in its group, flagged inactive, and keeps its (silent) track.
use shadowless_client::{Group, GroupSet, SourceId, MAX_GROUPS};
use std::collections::HashSet;

/// What the recorder reports right now.
#[derive(Debug, Clone, Default)]
pub struct Detected {
    pub apps: Vec<String>,
    /// The microphone is switched on in settings (it is a device, not a detected application).
    pub mic_on: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberView {
    /// `app:NAME`, `mic` or `system`: the identity, never the label.
    pub key: String,
    pub label: String,
    pub kind: &'static str,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupView {
    pub id: String,
    pub name: String,
    pub icon: String,
    pub enabled: bool,
    pub individual: bool,
    /// Output tracks this group needs in the clip.
    pub tracks: usize,
    pub expanded: bool,
    pub members: Vec<MemberView>,
    /// Detected sources that no group uses yet: the only things that can be added (no free text).
    pub candidates: Vec<(String, String)>,
}

pub fn key_of(source: &SourceId) -> String {
    match source {
        SourceId::App(app) => format!("app:{app}"),
        SourceId::Microphone => "mic".into(),
        SourceId::System => "system".into(),
    }
}

pub fn source_of(key: &str) -> Option<SourceId> {
    match key {
        "mic" => Some(SourceId::Microphone),
        "system" => Some(SourceId::System),
        other => other.strip_prefix("app:").filter(|a| !a.trim().is_empty()).map(|a| SourceId::App(a.to_owned())),
    }
}

fn same_app(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn assigned(set: &GroupSet, source: &SourceId) -> bool {
    set.groups.iter().flat_map(|g| &g.members).any(|m| match (m, source) {
        (SourceId::App(a), SourceId::App(b)) => same_app(a, b),
        (a, b) => a == b,
    })
}

fn group_tracks(group: &Group) -> usize {
    if !group.enabled || group.members.is_empty() { 0 } else if group.individual { group.members.len() } else { 1 }
}

pub fn views(set: &GroupSet, detected: &Detected, expanded: &HashSet<String>) -> Vec<GroupView> {
    let mut candidates: Vec<(String, String)> = detected.apps.iter()
        .map(|a| SourceId::App(a.clone()))
        .chain([SourceId::Microphone, SourceId::System])
        .filter(|s| !assigned(set, s))
        .map(|s| {
            let label = match &s {
                SourceId::App(app) => app.clone(),
                SourceId::Microphone => "Microphone".into(),
                SourceId::System => "PC audio (everything else)".into(),
            };
            (key_of(&s), label)
        })
        .collect();
    candidates.dedup_by(|a, b| a.0.eq_ignore_ascii_case(&b.0));
    set.groups.iter().map(|g| GroupView {
        id: g.id.clone(),
        name: g.name.clone(),
        icon: g.icon.clone(),
        enabled: g.enabled,
        individual: g.individual,
        tracks: group_tracks(g),
        expanded: expanded.contains(&g.id),
        members: g.members.iter().map(|m| MemberView {
            key: key_of(m),
            label: match m {
                SourceId::App(app) => app.clone(),
                SourceId::Microphone => "Microphone".into(),
                SourceId::System => "PC audio".into(),
            },
            kind: match m { SourceId::App(_) => "app", SourceId::Microphone => "mic", SourceId::System => "system" },
            active: match m {
                SourceId::App(app) => detected.apps.iter().any(|a| same_app(a, app)),
                SourceId::Microphone => detected.mic_on,
                SourceId::System => true,
            },
        }).collect(),
        candidates: candidates.clone(),
    }).collect()
}

/// One line for the page: the track budget and why a layout is not acceptable.
pub fn summary(set: &GroupSet, max_tracks: u8) -> (String, String) {
    let needed = set.track_count();
    let line = format!("{needed} of {max_tracks} audio tracks used");
    let issues = set.validate(max_tracks);
    let warning = issues.iter().map(|i| match i {
        shadowless_client::GroupIssue::TooManyTracks { needed, max } =>
            format!("This layout needs {needed} tracks but this recorder supports {max}. Combine groups or turn off separate tracks."),
        shadowless_client::GroupIssue::DuplicateSource { first, second, .. } =>
            format!("One source is in both \"{first}\" and \"{second}\"."),
        shadowless_client::GroupIssue::SystemSharesTrackWithApp { group } =>
            format!("\"{group}\": PC audio and applications cannot share one combined track."),
        other => format!("Invalid audio group layout: {other:?}"),
    }).collect::<Vec<_>>().join(" ");
    (line, warning)
}

fn slug(name: &str, taken: &[Group]) -> String {
    let base: String = name.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect::<String>()
        .trim_matches('-').chars().take(20).collect();
    let base = if base.is_empty() { "group".to_owned() } else { base };
    (1..).map(|n| if n == 1 { base.clone() } else { format!("{base}-{n}") })
        .find(|id| !taken.iter().any(|g| &g.id == id)).expect("endless iterator")
}

/// Applies one user action. Refuses (with a reason) instead of silently dropping or moving anything.
/// Actions: `enable`/`disable`, `combined`/`individual`, `add-member` (arg = key), `remove-member` (arg = key),
/// `add-group` (arg = name), `remove-group`, `rename` (arg = name).
pub fn apply(set: &GroupSet, max_tracks: u8, action: &str, id: &str, arg: &str) -> Result<GroupSet, String> {
    let mut next = set.clone();
    let index = next.groups.iter().position(|g| g.id == id);
    fn group(set: &mut GroupSet, index: Option<usize>) -> Result<&mut Group, String> {
        index.map(|i| &mut set.groups[i]).ok_or_else(|| "Unknown audio group.".to_owned())
    }
    match action {
        "enable" => group(&mut next, index)?.enabled = true,
        "disable" => group(&mut next, index)?.enabled = false,
        "combined" => group(&mut next, index)?.individual = false,
        "individual" => group(&mut next, index)?.individual = true,
        "rename" => {
            let name = arg.trim();
            if name.is_empty() || name.len() > 64 || name.chars().any(|c| c.is_control() || c == '|') {
                return Err("The group name must be 1 to 64 characters.".into());
            }
            group(&mut next, index)?.name = name.to_owned();
        }
        "add-member" => {
            let source = source_of(arg).ok_or("Pick one of the detected sources.")?;
            if assigned(set, &source) {
                return Err("That source already belongs to a group. Remove it there first.".into());
            }
            group(&mut next, index)?.members.push(source);
        }
        "remove-member" => {
            let source = source_of(arg).ok_or("Unknown source.")?;
            group(&mut next, index)?.members.retain(|m| !matches!((m, &source), (SourceId::App(a), SourceId::App(b)) if same_app(a, b)) && m != &source);
        }
        "add-group" => {
            let name = arg.trim();
            if name.is_empty() || name.len() > 64 || name.chars().any(|c| c.is_control() || c == '|') {
                return Err("The group name must be 1 to 64 characters.".into());
            }
            if next.groups.len() >= MAX_GROUPS {
                return Err(format!("At most {MAX_GROUPS} groups."));
            }
            let id = slug(name, &next.groups);
            next.groups.push(Group { id, name: name.to_owned(), icon: "custom".into(), enabled: true, individual: false, members: vec![] });
        }
        "remove-group" => {
            let i = index.ok_or("Unknown audio group.")?;
            next.groups.remove(i);
        }
        _ => return Err("Unknown audio group action.".into()),
    }
    // Structure and the backend's track budget are checked before anything is staged: nothing is trimmed afterwards.
    // A layout that was already invalid (e.g. a stored one after the limit changed) may be edited towards validity:
    // only an edit that adds problems is refused.
    let issues = next.validate(max_tracks);
    if issues.len() > set.validate(max_tracks).len() {
        let (_, warning) = summary(&next, max_tracks);
        return Err(if warning.is_empty() { format!("{:?}", issues[0]) } else { warning });
    }
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detected() -> Detected { Detected { apps: vec!["Zen".into(), "Discord".into(), "Spotify".into()], mic_on: true } }

    #[test]
    fn candidates_exclude_assigned_sources_and_inactive_members_are_flagged() {
        let mut set = GroupSet::defaults();
        set.groups[0].members = vec![SourceId::App("zen".into()), SourceId::App("Gone Game".into())];
        let view = views(&set, &detected(), &HashSet::new());
        let game = &view[0];
        assert_eq!(game.members.iter().map(|m| (m.label.as_str(), m.active)).collect::<Vec<_>>(), [("zen", true), ("Gone Game", false)]);
        let keys: Vec<_> = game.candidates.iter().map(|c| c.0.as_str()).collect();
        assert_eq!(keys, ["app:Discord", "app:Spotify"], "Zen is taken (case-insensitive), mic and PC are in their groups");
        assert_eq!(game.tracks, 1);
        assert!(!game.expanded);
    }

    #[test]
    fn adding_removing_and_moving_never_duplicates_or_drops() {
        let set = GroupSet::defaults();
        let set = apply(&set, 6, "add-member", "chat", "app:Discord").unwrap();
        assert!(apply(&set, 6, "add-member", "music", "app:discord").is_err(), "already in Chat");
        let set = apply(&set, 6, "remove-member", "chat", "app:discord").unwrap();
        assert!(set.groups[1].members.is_empty());
        let set = apply(&set, 6, "add-member", "music", "app:Discord").unwrap();
        assert_eq!(set.groups[2].members, [SourceId::App("Discord".into())]);
    }

    #[test]
    fn the_backend_track_limit_refuses_instead_of_trimming() {
        let mut set = GroupSet::defaults();
        set = apply(&set, 6, "individual", "game", "").unwrap();
        for n in 1..=3 { set = apply(&set, 6, "add-member", "game", &format!("app:A{n}")).unwrap(); }
        // game 3 + mic 1 + pc 1 = 5 tracks; two more individual tracks would reach 7.
        set = apply(&set, 6, "add-member", "game", "app:A4").unwrap();
        let error = apply(&set, 6, "add-member", "game", "app:A5").unwrap_err();
        assert!(error.contains("needs 7 tracks") && error.contains("supports 6"), "{error}");
        assert!(apply(&set, 6, "combined", "game", "").is_ok(), "combining frees tracks");
        assert_eq!(summary(&set, 6).0, "6 of 6 audio tracks used");
    }

    #[test]
    fn custom_groups_get_unique_stable_ids_and_validated_names() {
        let set = GroupSet::defaults();
        let set = apply(&set, 6, "add-group", "", "Stream Mix").unwrap();
        let set = apply(&set, 6, "add-group", "", "Stream Mix").unwrap();
        let ids: Vec<_> = set.groups.iter().map(|g| g.id.as_str()).collect();
        assert!(ids.contains(&"stream-mix") && ids.contains(&"stream-mix-2"));
        assert!(apply(&set, 6, "add-group", "", "  ").is_err());
        let renamed = apply(&set, 6, "rename", "stream-mix", "Chat 2").unwrap();
        assert_eq!(renamed.groups[5].id, "stream-mix", "identity survives a rename");
        assert_eq!(apply(&renamed, 6, "remove-group", "stream-mix-2", "").unwrap().groups.len(), 6);
    }

    #[test]
    fn keys_round_trip_with_awkward_names() {
        for source in [SourceId::App("Game; the, +sequel".into()), SourceId::Microphone, SourceId::System] {
            assert_eq!(source_of(&key_of(&source)), Some(source));
        }
        assert_eq!(source_of("app: "), None);
    }
}
