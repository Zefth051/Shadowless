//! Physical audio selections for Quick Editor. Group rows use audio ordinals, while exports and
//! player monitoring use absolute stream indices.
use shadowless_client::{AudioLayout, ExportOptions, LayoutGroup, LayoutStream};

#[derive(Debug)]
pub struct Row {
    pub label: String,
    pub detail: String,
    pub shared: bool,
    pub kind: Kind,
}

#[derive(Debug)]
pub enum Kind {
    Group { open: bool, enabled: bool },
    Track { ordinal: usize, group: Option<usize> },
}

#[derive(Debug, Default)]
pub struct Selection {
    indices: Vec<u32>,
    kept: Vec<bool>,
    parents: Vec<Option<usize>>,
    pub rows: Vec<Row>,
    pub inferred: bool,
}

#[derive(Debug, PartialEq)]
pub struct ExportAudio {
    pub tracks: Option<Vec<u32>>,
    pub options: ExportOptions,
    pub output_count: usize,
}

impl Selection {
    pub fn new(indices: Vec<u32>, titles: &[Option<String>], layout: Option<&AudioLayout>) -> Self {
        let mut selection = Self {
            kept: vec![true; indices.len()],
            parents: vec![None; indices.len()],
            indices,
            rows: Vec::new(),
            inferred: false,
        };
        let inferred = layout.is_none().then(|| infer_layout(titles)).flatten();
        selection.inferred = inferred.is_some();
        if let Some(layout) = layout.or(inferred.as_ref()) {
            for group in &layout.groups {
                let tracks: Vec<_> = layout.streams.iter().filter(|s| {
                    s.group_id == group.id && (s.audio_index as usize) < selection.indices.len()
                }).collect();
                if tracks.is_empty() { continue; }
                let parent = selection.rows.len();
                selection.rows.push(Row {
                    label: group.name.clone(),
                    detail: String::new(),
                    shared: false,
                    kind: Kind::Group { open: true, enabled: true },
                });
                for track in tracks {
                    let ordinal = track.audio_index as usize;
                    let sources = track.sources.iter().map(|s| source_label(s)).collect::<Vec<_>>();
                    selection.parents[ordinal] = Some(parent);
                    selection.rows.push(Row {
                        label: sources.join(" + "), detail: sources.join(", "), shared: sources.len() > 1,
                        kind: Kind::Track { ordinal, group: Some(parent) },
                    });
                }
            }
        }
        for (ordinal, group) in selection.parents.iter().enumerate() {
            if group.is_none() {
                selection.rows.push(Row {
                    label: titles.get(ordinal).and_then(Clone::clone).unwrap_or_default(),
                    detail: String::new(), shared: false,
                    kind: Kind::Track { ordinal, group: None },
                });
            }
        }
        selection
    }

    pub fn toggle_open(&mut self, row: usize) {
        if let Some(Row { kind: Kind::Group { open, .. }, .. }) = self.rows.get_mut(row) {
            *open = !*open;
        }
    }

    pub fn group_counts(&self, group: usize) -> (usize, usize) {
        self.parents.iter().enumerate().filter(|(_, parent)| **parent == Some(group))
            .fold((0, 0), |(on, total), (i, _)| (on + usize::from(self.includes(i)), total + 1))
    }

    pub fn includes(&self, ordinal: usize) -> bool {
        self.kept.get(ordinal).copied().unwrap_or(false) && self.parents[ordinal].is_none_or(|row| {
            matches!(self.rows[row].kind, Kind::Group { enabled: true, .. })
        })
    }

    pub fn toggle(&mut self, row: usize) {
        match self.rows.get(row).map(|r| &r.kind) {
            Some(&Kind::Track { ordinal, group }) => {
                if let Some(group) = group {
                    if let Kind::Group { enabled, .. } = &mut self.rows[group].kind {
                        if !*enabled {
                            *enabled = true;
                            for (i, parent) in self.parents.iter().enumerate() {
                                if *parent == Some(group) { self.kept[i] = false; }
                            }
                        }
                    }
                }
                self.kept[ordinal] = !self.kept[ordinal];
            }
            Some(&Kind::Group { enabled, .. }) => {
                let (on, _) = self.group_counts(row);
                if on == 0 && enabled {
                    for (i, parent) in self.parents.iter().enumerate() {
                        if *parent == Some(row) { self.kept[i] = true; }
                    }
                } else if let Kind::Group { enabled, .. } = &mut self.rows[row].kind {
                    *enabled = !*enabled;
                }
            }
            None => {}
        }
    }

    pub fn export(&self, merge: bool) -> ExportAudio {
        let selected: Vec<_> = self.indices.iter().copied().enumerate()
            .filter_map(|(i, index)| self.includes(i).then_some(index)).collect();
        let merge_audio = merge && selected.len() >= 2;
        ExportAudio {
            output_count: if merge_audio { 1 } else { selected.len() },
            tracks: (selected.len() != self.indices.len()).then_some(selected),
            options: ExportOptions { quick_copy: true, merge_audio, ..Default::default() },
        }
    }

    pub fn dirty_rows(&self) -> Vec<bool> {
        self.kept.iter().map(|on| !on).chain(self.rows.iter().filter_map(|row| {
            match row.kind { Kind::Group { enabled, .. } => Some(!enabled), _ => None }
        })).collect()
    }

    pub fn stream_indices(&self) -> &[u32] {
        &self.indices
    }
}

pub(crate) fn source_label(source: &str) -> String {
    let raw = match source.split_once(':') { Some(("app", name)) => name, _ => source };
    match raw {
        "mic" => "Microphone".to_owned(),
        "system" => "PC audio".to_owned(),
        other => { let mut c = other.chars(); c.next().map_or_else(String::new, |f| f.to_uppercase().chain(c).collect()) }
    }
}

/// The five fixed groups a clip without a recorded group map is sorted into for DISPLAY (the file is never rewritten with this guess).
pub(crate) const FIXED: [(&str, &str); 5] = [("game", "Game"), ("chat", "Chat"), ("music", "Music"), ("mic", "Microphone"), ("pc", "PC")];

/// Group id for a track name written by an older recorder. PC is the fallback, as in Settings.
pub fn infer_group(title: &str) -> &'static str {
    let t = title.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| t.contains(w));
    if has(&["microphone", "mic", "headset"]) { "mic" }
    else if has(&["discord", "teamspeak", "mumble", "chat", "voice", "zoom", "teams"]) { "chat" }
    else if has(&["spotify", "music", "youtube", "player", "vlc", "mpv"]) { "music" }
    else if has(&["game"]) { "game" }
    else { "pc" }
}

/// Guess display groups for clips recorded without a group map.
pub fn infer_layout(titles: &[Option<String>]) -> Option<AudioLayout> {
    if titles.len() < 2 { return None; }
    let streams: Vec<LayoutStream> = titles.iter().enumerate().map(|(i, t)| {
        let name = t.clone().unwrap_or_default();
        let group = infer_group(&name);
        let source = match group { "mic" => "mic".to_owned(), _ if name.is_empty() => format!("track {}", i + 1), _ => name };
        LayoutStream { audio_index: i as u32, group_id: group.to_owned(), sources: vec![source] }
    }).collect();
    let groups = FIXED.iter().map(|(id, name)| LayoutGroup { id: (*id).to_owned(), name: (*name).to_owned(), individual: true }).collect();
    Some(AudioLayout { version: 1, groups, streams })
}

impl Selection {
    /// Pure helper: names of recorded tracks that `self.export(merge)` would drop or merge.
    /// Derived from the exact same `self.includes(ordinal)` state sent to Core; playback mixer
    /// mute/gain never touches `Selection` and therefore never appears here.
    pub fn replace_audio_loss(&self, merge: bool, added: bool) -> Vec<String> {
        let mut loss = Vec::new();
        let mut kept_count = 0usize;
        for row in &self.rows {
            if let Kind::Track { ordinal, .. } = row.kind {
                if self.includes(ordinal) {
                    kept_count += 1;
                } else {
                    let name = if row.label.is_empty() {
                        format!("Track {}", ordinal + 1)
                    } else {
                        row.label.clone()
                    };
                    loss.push(name);
                }
            }
        }
        if merge && kept_count > 1 {
            loss.push("separate tracks (merged into 1)".to_string());
        } else if merge && added && kept_count == 1 {
            loss.push("original audio (mixed with the added audio)".to_string());
        }
        loss
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_mute_alone_has_empty_audio_loss_and_keeps_all_tracks() {
        // Playback mixer mute lives in `SharedMixer`, completely separate from `Selection`.
        let titles = [Some("PC".into()), Some("Microphone".into())];
        let selection = Selection::new(vec![1, 2], &titles, None);
        assert!(selection.replace_audio_loss(false, true).is_empty());
        assert_eq!(selection.export(false).tracks, None);
    }

    #[test]
    fn excluding_track_reports_its_name_in_audio_loss() {
        let titles = [Some("PC".into()), Some("Microphone".into())];
        let mut selection = Selection::new(vec![1, 2], &titles, None);
        let mic_row = selection
            .rows
            .iter()
            .position(|r| matches!(r.kind, Kind::Track { ordinal: 1, .. }))
            .unwrap();
        selection.toggle(mic_row);
        let loss = selection.replace_audio_loss(false, false);
        assert_eq!(loss, vec!["Microphone".to_string()]);
        assert_eq!(selection.export(false).tracks, Some(vec![1]));
    }

    #[test]
    fn merge_audio_reports_merge_in_audio_loss() {
        let titles = [Some("PC".into()), Some("Microphone".into())];
        let selection = Selection::new(vec![1, 2], &titles, None);
        let single = Selection::new(vec![1], &[Some("PC".into())], None);
        assert!(single.replace_audio_loss(true, false).is_empty());
        assert_eq!(single.replace_audio_loss(true, true).len(), 1);
        let loss = selection.replace_audio_loss(true, false);
        assert_eq!(loss, vec!["separate tracks (merged into 1)".to_string()]);
        assert!(selection.export(true).options.merge_audio);
    }

    #[test]
    fn explicit_confirm_is_only_true_when_destructive_confirm_used() {
        let base = ExportOptions { quick_copy: true, ..Default::default() };
        let normal_replace = crate::prepare_export_options(base.clone(), true, false);
        assert!(normal_replace.overwrite);
        assert!(!normal_replace.quick_copy);
        assert!(!normal_replace.confirm_destructive_audio);

        let destructive_replace = crate::prepare_export_options(base, true, true);
        assert!(destructive_replace.overwrite);
        assert!(!destructive_replace.quick_copy);
        assert!(destructive_replace.confirm_destructive_audio);
    }

    #[test]
    fn selection_uses_physical_ids_and_preserves_partial_groups() {
        let titles = [Some("Discord".into()), Some("Chat".into()), Some("Game".into())];
        let mut selection = Selection::new(vec![2, 4, 9], &titles, None);
        assert!(selection.inferred);
        assert_eq!(selection.export(false).tracks, None);
        let chat = selection.rows.iter().position(|r| r.label == "Chat" && matches!(r.kind, Kind::Group { .. })).unwrap();
        selection.toggle(chat + 1);
        assert_eq!(selection.group_counts(chat), (1, 2));
        assert_eq!(selection.export(false).tracks, Some(vec![4, 9]));
        selection.toggle(chat);
        assert_eq!(selection.group_counts(chat), (0, 2));
        assert_eq!(selection.export(true).tracks, Some(vec![9]));
        selection.toggle(chat);
        assert_eq!(selection.group_counts(chat), (1, 2));
        assert_eq!(selection.export(true).tracks, Some(vec![4, 9]));
    }

    #[test]
    fn requests_distinguish_separate_merge_single_and_video_only() {
        let titles = [Some("Game".into()), Some("Mic".into())];
        let recorded = infer_layout(&titles).unwrap();
        let selection = Selection::new(vec![3, 6], &titles, Some(&recorded));
        assert!(!selection.inferred);
        assert_eq!(selection.export(false), ExportAudio {
            tracks: None, options: ExportOptions { quick_copy: true, ..Default::default() }, output_count: 2,
        });
        assert_eq!(selection.export(true), ExportAudio {
            tracks: None, options: ExportOptions { quick_copy: true, merge_audio: true, ..Default::default() }, output_count: 1,
        });

        let mut single = Selection::new(vec![8], &[None], None);
        assert_eq!(single.export(true).output_count, 1);
        assert!(!single.export(true).options.merge_audio);
        single.toggle(0);
        assert_eq!(single.export(true).tracks, Some(vec![]));
        assert_eq!(single.export(true).output_count, 0);
        assert!(!single.export(true).options.merge_audio);
        assert_eq!(Selection::default().export(true).output_count, 0);
    }

    #[test]
    fn one_track_groups_keep_a_header_and_a_track_row() {
        let titles = [Some("Discord".into()), Some("Chat".into()), Some("Game".into())];
        let mut selection = Selection::new(vec![2, 4, 9], &titles, None);
        let group = |s: &Selection, name: &str| s.rows.iter().position(|r| r.label == name && matches!(r.kind, Kind::Group { .. })).unwrap();
        let game = group(&selection, "Game");
        // Groups and tracks stay distinct even with one member: header row, then the track row under it.
        assert!(matches!(selection.rows[game + 1].kind, Kind::Track { ordinal: 2, group: Some(g) } if g == game));
        assert_eq!(selection.group_counts(game), (1, 1));
        // The header toggles the whole group; the track toggles itself and the header follows it.
        selection.toggle(game);
        assert!(!selection.includes(2));
        assert_eq!(selection.export(false).tracks, Some(vec![2, 4]));
        selection.toggle(game);
        selection.toggle(game + 1);
        assert_eq!(selection.group_counts(game), (0, 1));
        assert_eq!(selection.export(false).tracks, Some(vec![2, 4]));
        selection.toggle(game + 1);
        assert_eq!(selection.export(false).tracks, None);
    }
}
