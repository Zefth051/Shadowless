//! Quick Editor audio panel model: recorded groups over recorded streams, taken ONLY from the layout stored in the
//! clip at recording time (never rebuilt from the current routing settings).
use shadowless_client::{AudioExportMode, AudioLayout};

#[derive(Debug, Clone, PartialEq)]
pub enum Kind { Group { id: String }, Stream { group: usize, sources: Vec<String> } }

#[derive(Debug, Clone, PartialEq)]
pub struct Row { pub kind: Kind, pub label: String, pub detail: String, pub open: bool, pub mute: bool, pub gain: i32 }

#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    pub mode: AudioExportMode,
    pub group_gain: Vec<(String, i16)>,
    pub source_gain: Vec<(String, i16)>,
    pub muted_groups: Vec<String>,
    pub muted_sources: Vec<String>,
}

fn nice(source: &str) -> String {
    match source.split_once(':') { Some(("app", name)) => name.to_owned(), _ => source.to_owned() }
}

/// Groups that own at least one stream, each followed by its streams. Groups start collapsed.
pub fn build(layout: &AudioLayout) -> Vec<Row> {
    let mut rows = Vec::new();
    for group in &layout.groups {
        let streams: Vec<_> = layout.streams.iter().filter(|s| s.group_id == group.id).collect();
        if streams.is_empty() { continue; }
        let at = rows.len();
        rows.push(Row { kind: Kind::Group { id: group.id.clone() }, label: group.name.clone(),
            detail: format!("{} stream{}", streams.len(), if streams.len() == 1 { "" } else { "s" }), open: false, mute: false, gain: 0 });
        for s in streams {
            let names: Vec<String> = s.sources.iter().map(|x| nice(x)).collect();
            let mixed = s.sources.len() > 1;
            rows.push(Row { kind: Kind::Stream { group: at, sources: s.sources.clone() },
                label: if mixed { format!("{} (one shared stream)", names.join(" + ")) } else { names.join("") },
                detail: String::new(), open: false, mute: false, gain: 0 });
        }
    }
    rows
}

pub fn visible(rows: &[Row], index: usize) -> bool {
    match &rows[index].kind { Kind::Group { .. } => true, Kind::Stream { group, .. } => rows[*group].open }
}

pub fn plan(rows: &[Row], mode: AudioExportMode) -> Plan {
    let mut p = Plan { mode, ..Plan::default() };
    for row in rows {
        let gain = row.gain.clamp(-300, 120) as i16;
        match &row.kind {
            Kind::Group { id } => {
                if row.mute { p.muted_groups.push(id.clone()); } else if gain != 0 { p.group_gain.push((id.clone(), gain)); }
            }
            // An already mixed stream shares one gain/mute across all its sources (media requires equal gains).
            Kind::Stream { sources, .. } => for s in sources {
                if row.mute { p.muted_sources.push(s.clone()); } else if gain != 0 { p.source_gain.push((s.clone(), gain)); }
            },
        }
    }
    p
}

/// Number of audio tracks the export will contain.
pub fn output_tracks(rows: &[Row], mode: AudioExportMode) -> usize {
    let live = |i: usize| -> bool {
        !rows[i].mute && match &rows[i].kind { Kind::Stream { group, .. } => !rows[*group].mute, _ => false }
    };
    let streams = (0..rows.len()).filter(|&i| live(i)).count();
    match mode {
        AudioExportMode::Individual | AudioExportMode::Streams => streams,
        AudioExportMode::SingleMix => usize::from(streams > 0),
        AudioExportMode::Grouped => rows.iter().enumerate().filter(|(_, r)| matches!(r.kind, Kind::Group { .. }))
            .filter(|(g, _)| (0..rows.len()).any(|i| live(i) && matches!(&rows[i].kind, Kind::Stream { group, .. } if group == g))).count(),
    }
}

/// True when the layout has streams that were recorded already mixed.
pub fn has_shared(rows: &[Row]) -> bool {
    rows.iter().any(|r| matches!(&r.kind, Kind::Stream { sources, .. } if sources.len() > 1))
}

pub const SHARED_NOTE: &str = "Streams marked \"one shared stream\" were recorded already mixed, so their sources can not be separated: gain and mute apply to the whole stream, and the names are informational.";

/// Binds a destructive-Replace confirmation to the clip revision and the exact export plan it was given for.
pub fn plan_signature(clip: &str, generation: u64, plan: &Plan) -> String {
    format!("{clip}|{generation}|{plan:?}")
}

/// What the destructive-Replace confirmation means right now.
pub fn ack_valid(acked: Option<&str>, current: &str) -> bool { acked == Some(current) }

/// Conservative advisory, never a measurement (no peak analysis is run): sums of several streams or any boost may clip.
/// `legacy_merge` = As recorded with the merge option over that many kept tracks.
pub fn clipping_advisory(rows: &[Row], mode: AudioExportMode, master: i32, limiter: bool, legacy_merge: usize) -> Option<&'static str> {
    if limiter { return None; }
    let live = |i: usize| -> bool { !rows[i].mute && match &rows[i].kind { Kind::Stream { group, .. } => !rows[*group].mute, _ => false } };
    let boost = master > 0 || rows.iter().any(|r| !r.mute && r.gain > 0);
    let live_in_group = |g: usize| (0..rows.len()).filter(|&i| live(i) && matches!(&rows[i].kind, Kind::Stream { group, .. } if *group == g)).count();
    let summed = match mode {
        AudioExportMode::Streams => legacy_merge >= 2,
        AudioExportMode::SingleMix => (0..rows.len()).filter(|&i| live(i)).count() >= 2,
        AudioExportMode::Grouped => rows.iter().enumerate().any(|(g, r)| matches!(r.kind, Kind::Group { .. }) && live_in_group(g) >= 2),
        AudioExportMode::Individual => false,
    };
    if boost {
        Some("Boosting can clip. Turn on Prevent clipping, or lower the gain.")
    } else if summed {
        Some("Several streams are summed into one track and may clip when loud at the same time. Prevent clipping is a safe option. This is a general warning, not a measurement.")
    } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shadowless_client::{LayoutGroup, LayoutStream};

    fn layout() -> AudioLayout {
        AudioLayout { version: 1,
            groups: vec![
                LayoutGroup { id: "game".into(), name: "Game".into(), individual: true },
                LayoutGroup { id: "chat".into(), name: "Chat".into(), individual: false },
                LayoutGroup { id: "empty".into(), name: "Empty".into(), individual: true }],
            streams: vec![
                LayoutStream { audio_index: 0, group_id: "game".into(), sources: vec!["app:celeste".into()] },
                LayoutStream { audio_index: 1, group_id: "game".into(), sources: vec!["system".into()] },
                LayoutStream { audio_index: 2, group_id: "chat".into(), sources: vec!["app:discord".into(), "mic".into()] }] }
    }

    #[test]
    fn groups_start_collapsed_and_mixed_streams_are_not_individual() {
        let rows = build(&layout());
        assert_eq!(rows.len(), 5); // empty group hidden
        assert!(rows.iter().all(|r| !r.open));
        assert!(!visible(&rows, 1) && visible(&rows, 0));
        assert_eq!(rows[4].label, "discord + mic (one shared stream)");
    }

    #[test]
    fn plan_and_track_counts_follow_the_mode_and_mutes() {
        let mut rows = build(&layout());
        assert_eq!(output_tracks(&rows, AudioExportMode::Grouped), 2);
        assert_eq!(output_tracks(&rows, AudioExportMode::Individual), 3);
        assert_eq!(output_tracks(&rows, AudioExportMode::SingleMix), 1);
        rows[2].mute = true; // system
        rows[1].gain = 30;   // celeste +3 dB
        rows[0].gain = -20;  // game group -2 dB
        let p = plan(&rows, AudioExportMode::Grouped);
        assert_eq!(p.muted_sources, vec!["system".to_string()]);
        assert_eq!(p.source_gain, vec![("app:celeste".to_string(), 30)]);
        assert_eq!(p.group_gain, vec![("game".to_string(), -20)]);
        assert_eq!(output_tracks(&rows, AudioExportMode::Individual), 2);
        rows[0].mute = true;
        assert_eq!(output_tracks(&rows, AudioExportMode::Grouped), 1);
    }

    #[test]
    fn mixed_stream_shares_gain_across_sources_and_advisory_is_conservative() {
        let mut rows = build(&layout());
        assert!(has_shared(&rows));
        rows[4].gain = 50;
        assert_eq!(plan(&rows, AudioExportMode::Individual).source_gain.len(), 2);
        assert!(clipping_advisory(&rows, AudioExportMode::Individual, 0, false, 0).unwrap().contains("Boosting"));
        assert!(clipping_advisory(&rows, AudioExportMode::Individual, 0, true, 0).is_none());
        rows[4].gain = 0;
        // Individual keeps streams apart at 0 dB: nothing to warn about.
        assert!(clipping_advisory(&rows, AudioExportMode::Individual, 0, false, 0).is_none());
        // Zero-gain sums still warn: single mix of three streams, a group with two live streams, a legacy merge.
        assert!(clipping_advisory(&rows, AudioExportMode::SingleMix, 0, false, 0).unwrap().contains("summed"));
        assert!(clipping_advisory(&rows, AudioExportMode::Grouped, 0, false, 0).unwrap().contains("summed"));
        assert!(clipping_advisory(&rows, AudioExportMode::Streams, 0, false, 2).is_some());
        assert!(clipping_advisory(&rows, AudioExportMode::Streams, 0, false, 1).is_none());
        // Muting leaves a single live stream per group: no sum remains.
        rows[2].mute = true;
        assert!(clipping_advisory(&rows, AudioExportMode::Grouped, 0, false, 0).is_none());
        assert!(clipping_advisory(&rows, AudioExportMode::Individual, 10, false, 0).is_some());
    }

    #[test]
    fn acknowledgement_is_bound_to_clip_revision_and_plan() {
        let mut rows = build(&layout());
        let sig = |rows: &[Row], mode, generation| plan_signature("a.mp4", generation, &plan(rows, mode));
        let acked = sig(&rows, AudioExportMode::Grouped, 1);
        assert!(ack_valid(Some(&acked), &sig(&rows, AudioExportMode::Grouped, 1)));
        assert!(!ack_valid(None, &acked));
        assert!(!ack_valid(Some(&acked), &sig(&rows, AudioExportMode::SingleMix, 1)), "other profile");
        assert!(!ack_valid(Some(&acked), &sig(&rows, AudioExportMode::Grouped, 2)), "clip reopened or replaced");
        rows[2].mute = true;
        assert!(!ack_valid(Some(&acked), &sig(&rows, AudioExportMode::Grouped, 1)), "source inclusion changed");
        rows[2].mute = false;
        rows[0].gain = 10;
        assert!(!ack_valid(Some(&acked), &sig(&rows, AudioExportMode::Grouped, 1)), "group gain changed");
        assert_ne!(plan_signature("a.mp4", 1, &Plan::default()), plan_signature("b.mp4", 1, &Plan::default()));
    }
}
