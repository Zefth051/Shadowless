//! Shared audio mixer model used by both the Main Player and the Quick Editor.
//!
//! Groups are always presented in the canonical order:
//! `Game`, `Chat`, `Music`, `PC`, `Microphone`.
//!
//! - `Game` and `Microphone` are direct controls (never expandable).
//! - `Chat`, `Music`, and `PC` expand to per-app child rows **only** when
//!   independent streams exist (`individual == true`). A destructively mixed
//!   group never exposes adjustable children.
//! - Effective stream gain is `master * group * child` (or `0.0` if any of
//!   master, group, or child is muted). Group volume and mute never overwrite
//!   child preferences.
//! - Extra gain above 100% (`1.0`, up to `MAX_GAIN = 2.0`) sets `needs_limiter`
//!   so playback and export engage a limiter to avoid clipping.

use std::collections::HashMap;
use shadowless_client::AudioLayout;

/// Maximum per-row and master linear gain (200% / +6 dB).
pub const MAX_GAIN: f32 = 2.0;

/// Canonical group identifiers in display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MixerGroupId {
    Game,
    Chat,
    Music,
    Pc,
    Microphone,
}

impl MixerGroupId {
    pub const ORDER: [Self; 5] = [
        Self::Game,
        Self::Chat,
        Self::Music,
        Self::Pc,
        Self::Microphone,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Game => "game",
            Self::Chat => "chat",
            Self::Music => "music",
            Self::Pc => "pc",
            Self::Microphone => "mic",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Game => "Game",
            Self::Chat => "Chat",
            Self::Music => "Music",
            Self::Pc => "PC",
            Self::Microphone => "Microphone",
        }
    }

    /// Only Chat, Music, and PC may expand to per-app rows when independent streams exist.
    pub fn can_expand(self) -> bool {
        matches!(self, Self::Chat | Self::Music | Self::Pc)
    }

    pub fn from_layout_id(id: &str) -> Option<Self> {
        match id.to_ascii_lowercase().as_str() {
            "game" => Some(Self::Game),
            "chat" => Some(Self::Chat),
            "music" => Some(Self::Music),
            "pc" | "pc-other" | "mixed" | "desktop" | "system" => Some(Self::Pc),
            "mic" | "microphone" => Some(Self::Microphone),
            _ => None,
        }
    }
}

/// Minimal track metadata available from the container / player before layout resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackDescriptor {
    pub ordinal: usize,
    pub title: String,
}

/// Trait for reading a clip's recorded audio layout.
///
/// Until Worker A's final recorded-audio layout format lands, callers can pass
/// `Option<&AudioLayout>` (which implements this trait) or a custom reader; if
/// `None` is returned, [`SharedMixer::from_tracks`] falls back to mapping RC16
/// 2-track and legacy 1-track clips cleanly.
pub trait AudioLayoutSource {
    fn read_layout(&self) -> Option<AudioLayout>;
}

impl AudioLayoutSource for AudioLayout {
    fn read_layout(&self) -> Option<AudioLayout> {
        Some(self.clone())
    }
}

impl AudioLayoutSource for Option<AudioLayout> {
    fn read_layout(&self) -> Option<AudioLayout> {
        self.clone()
    }
}

/// One physical audio stream belonging to a group.
#[derive(Debug, Clone, PartialEq)]
pub struct MixerStream {
    pub ordinal: usize,
    pub label: String,
    pub volume: f32,
    pub muted: bool,
}

/// One canonical mixer group.
#[derive(Debug, Clone, PartialEq)]
pub struct MixerGroup {
    pub id: MixerGroupId,
    pub label: String,
    /// Read-only contributing app names for destructively mixed groups (no sliders).
    pub contributing_apps: Vec<String>,
    pub volume: f32,
    pub muted: bool,
    /// True only when `id.can_expand()` AND the recorded group has independent per-app streams.
    pub expandable: bool,
    pub expanded: bool,
    pub streams: Vec<MixerStream>,
}

/// Flattened row ready to bind to the shared Slint `AudioMixer` component.
#[derive(Debug, Clone, PartialEq)]
pub struct MixerRowView {
    pub id: String,
    pub label: String,
    /// Read-only attribution text for destructive group mixes (e.g. "Discord, TeamSpeak").
    pub detail: String,
    pub is_group: bool,
    pub indented: bool,
    pub expandable: bool,
    pub expanded: bool,
    pub volume: f32,
    pub muted: bool,
    /// True when muted either directly or via an ancestor (group or master).
    pub effectively_muted: bool,
    /// Physical audio stream ordinal for child rows, or `-1` for group rows.
    pub stream_ordinal: i32,
}

/// Serializable per-clip mixer preferences for persistence across clip switches.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SharedMixerPrefs {
    pub master_volume: f32,
    pub master_muted: bool,
    pub groups: HashMap<MixerGroupId, (f32, bool, bool)>,
    pub streams: HashMap<usize, (f32, bool)>,
}

/// Live playback routing instruction for libmpv.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MpvMixRoute {
    /// All streams muted (or no audio streams).
    Silent,
    /// One active stream at unity gain (1.0): direct `aid` selection without filtergraph overhead.
    DirectTrack(i64),
    /// Multi-stream mix or non-unity gain: apply via mpv `lavfi-complex` with limiter when needed.
    LavfiComplex(String),
}

/// Pure-Rust shared mixer state for both Main Player and Quick Editor.
#[derive(Debug, Clone, PartialEq)]
pub struct SharedMixer {
    pub master_volume: f32,
    pub master_muted: bool,
    pub groups: Vec<MixerGroup>,
}

impl Default for SharedMixer {
    fn default() -> Self {
        Self {
            master_volume: 1.0,
            master_muted: false,
            groups: Vec::new(),
        }
    }
}

impl SharedMixer {
    /// Build a mixer from track descriptors and an optional layout source.
    pub fn from_tracks(
        tracks: &[TrackDescriptor],
        layout_source: Option<&dyn AudioLayoutSource>,
    ) -> Self {
        let layout = layout_source.and_then(|s| s.read_layout());
        let groups = match layout.filter(|l| layout_matches_tracks(l, tracks)) {
            Some(l) => build_groups_from_layout(&l, tracks),
            None => build_fallback_groups(tracks),
        };
        Self {
            master_volume: 1.0,
            master_muted: false,
            groups,
        }
    }

    pub fn set_master_volume(&mut self, volume: f32) {
        self.master_volume = clamp_gain(volume);
    }

    pub fn set_master_muted(&mut self, muted: bool) {
        self.master_muted = muted;
    }

    pub fn toggle_master_mute(&mut self) {
        self.master_muted = !self.master_muted;
    }

    /// Effective master multiplier (`0.0` when muted, otherwise `master_volume`).
    pub fn effective_master_gain(&self) -> f32 {
        if self.master_muted { 0.0 } else { self.master_volume }
    }

    /// Reset Master back to 100% and unmuted without altering individual tracks.
    pub fn reset_master(&mut self) {
        self.master_volume = 1.0;
        self.master_muted = false;
    }

    /// Reset a single visible row (group or stream) back to 100% and unmuted without altering Master or other tracks.
    pub fn reset_row(&mut self, row_index: usize) {
        let rows = self.visible_rows();
        let Some(row) = rows.get(row_index) else { return };
        if row.is_group {
            if let Some(id) = MixerGroupId::from_layout_id(&row.id) {
                if let Some(group) = self.groups.iter_mut().find(|g| g.id == id) {
                    group.volume = 1.0;
                    group.muted = false;
                }
            }
        } else if row.stream_ordinal >= 0 {
            let ordinal = row.stream_ordinal as usize;
            for group in &mut self.groups {
                if let Some(stream) = group.streams.iter_mut().find(|s| s.ordinal == ordinal) {
                    stream.volume = 1.0;
                    stream.muted = false;
                    return;
                }
            }
        }
    }

    /// Reset Master, every group, and every stream back to 100% and unmuted.
    pub fn reset(&mut self) {
        self.reset_master();
        for group in &mut self.groups {
            group.volume = 1.0;
            group.muted = false;
            for stream in &mut group.streams {
                stream.volume = 1.0;
                stream.muted = false;
            }
        }
    }

    /// Linear gain of a physical stream BEFORE applying Master (`group * stream`, or `0.0` if muted).
    pub fn track_only_gain(&self, ordinal: usize) -> f32 {
        for group in &self.groups {
            if let Some(stream) = group.streams.iter().find(|s| s.ordinal == ordinal) {
                if group.muted || stream.muted {
                    return 0.0;
                }
                return group.volume * stream.volume;
            }
        }
        0.0
    }

    /// Export gain parameters matching live multiplicative math (`track * master`) via
    /// `ExportOptions` dB fields (`master_gain_tenths_db + track_gain_tenths_db`).
    /// Returns `(master_tenths_db, per_ordinal_track_tenths_db_or_none_if_muted, limiter)`.
    pub fn export_db_gains(&self, track_count: usize) -> (i16, Vec<Option<i16>>, bool) {
        if self.master_muted || self.master_volume <= 0.0001 {
            return (0, vec![None; track_count], false);
        }
        let master_db = linear_to_tenths_db(self.master_volume);
        let mut tracks = Vec::with_capacity(track_count);
        for ord in 0..track_count {
            let track_gain = self.track_only_gain(ord);
            if track_gain <= 0.0001 {
                tracks.push(None);
            } else {
                tracks.push(Some(linear_to_tenths_db(track_gain)));
            }
        }
        let any_changed = master_db != 0 || tracks.iter().any(|g| matches!(g, Some(db) if *db != 0));
        let limiter = any_changed && self.needs_limiter();
        (master_db, tracks, limiter)
    }

    pub fn set_group_volume(&mut self, group_id: MixerGroupId, volume: f32) {
        if let Some(group) = self.groups.iter_mut().find(|g| g.id == group_id) {
            group.volume = clamp_gain(volume);
        }
    }

    pub fn toggle_group_mute(&mut self, group_id: MixerGroupId) {
        if let Some(group) = self.groups.iter_mut().find(|g| g.id == group_id) {
            group.muted = !group.muted;
        }
    }

    pub fn toggle_group_expanded(&mut self, group_id: MixerGroupId) {
        if let Some(group) = self.groups.iter_mut().find(|g| g.id == group_id) {
            if group.expandable {
                group.expanded = !group.expanded;
            }
        }
    }

    pub fn set_stream_volume(&mut self, ordinal: usize, volume: f32) {
        for group in &mut self.groups {
            if let Some(stream) = group.streams.iter_mut().find(|s| s.ordinal == ordinal) {
                stream.volume = clamp_gain(volume);
                return;
            }
        }
    }

    pub fn toggle_stream_mute(&mut self, ordinal: usize) {
        for group in &mut self.groups {
            if let Some(stream) = group.streams.iter_mut().find(|s| s.ordinal == ordinal) {
                stream.muted = !stream.muted;
                return;
            }
        }
    }

    /// Effective linear gain for a physical audio stream: `master * group * child`,
    /// or `0.0` if master, its group, or the stream itself is muted.
    pub fn effective_stream_gain(&self, ordinal: usize) -> f32 {
        if self.master_muted {
            return 0.0;
        }
        for group in &self.groups {
            if let Some(stream) = group.streams.iter().find(|s| s.ordinal == ordinal) {
                if group.muted || stream.muted {
                    return 0.0;
                }
                return self.master_volume * group.volume * stream.volume;
            }
        }
        0.0
    }

    /// Returns `true` when any active stream has effective gain above 1.0 (100%)
    /// or when multiple active streams are mixed together, indicating that a
    /// limiter should be engaged to prevent clipping.
    pub fn needs_limiter(&self) -> bool {
        let mut active_count = 0usize;
        let mut sum_gain = 0.0f32;
        for group in &self.groups {
            for stream in &group.streams {
                let g = self.effective_stream_gain(stream.ordinal);
                if g > 0.0 {
                    if g > 1.0001 {
                        return true;
                    }
                    active_count += 1;
                    sum_gain += g;
                }
            }
        }
        active_count > 1 && sum_gain > 1.0001
    }

    /// Snapshot current mixer state for per-clip persistence.
    pub fn snapshot_prefs(&self) -> SharedMixerPrefs {
        let mut groups = HashMap::new();
        let mut streams = HashMap::new();
        for g in &self.groups {
            groups.insert(g.id, (g.volume, g.muted, g.expanded));
            for s in &g.streams {
                streams.insert(s.ordinal, (s.volume, s.muted));
            }
        }
        SharedMixerPrefs {
            master_volume: self.master_volume,
            master_muted: self.master_muted,
            groups,
            streams,
        }
    }

    /// Restore previously saved per-clip mixer preferences.
    pub fn apply_prefs(&mut self, prefs: &SharedMixerPrefs) {
        if prefs.master_volume > 0.0 || prefs.master_muted {
            self.master_volume = clamp_gain(prefs.master_volume);
            self.master_muted = prefs.master_muted;
        }
        for g in &mut self.groups {
            if let Some(&(vol, muted, expanded)) = prefs.groups.get(&g.id) {
                g.volume = clamp_gain(vol);
                g.muted = muted;
                g.expanded = g.expandable && expanded;
            }
            for s in &mut g.streams {
                if let Some(&(vol, muted)) = prefs.streams.get(&s.ordinal) {
                    s.volume = clamp_gain(vol);
                    s.muted = muted;
                }
            }
        }
    }

    /// Dispatch a UI toggle-expand by visible row index.
    pub fn toggle_row_expand(&mut self, row_index: usize) {
        let rows = self.visible_rows();
        if let Some(row) = rows.get(row_index) {
            if row.is_group {
                if let Some(id) = MixerGroupId::from_layout_id(&row.id) {
                    self.toggle_group_expanded(id);
                }
            }
        }
    }

    /// Dispatch a UI toggle-mute by visible row index.
    pub fn toggle_row_mute(&mut self, row_index: usize) {
        let rows = self.visible_rows();
        if let Some(row) = rows.get(row_index) {
            if row.is_group {
                if let Some(id) = MixerGroupId::from_layout_id(&row.id) {
                    self.toggle_group_mute(id);
                }
            } else if row.stream_ordinal >= 0 {
                self.toggle_stream_mute(row.stream_ordinal as usize);
            }
        }
    }

    /// Dispatch a UI volume change by visible row index.
    pub fn set_row_volume(&mut self, row_index: usize, volume: f32) {
        let rows = self.visible_rows();
        if let Some(row) = rows.get(row_index) {
            if row.is_group {
                if let Some(id) = MixerGroupId::from_layout_id(&row.id) {
                    self.set_group_volume(id, volume);
                }
            } else if row.stream_ordinal >= 0 {
                self.set_stream_volume(row.stream_ordinal as usize, volume);
            }
        }
    }

    /// Build the live libmpv audio routing (`Silent`, `DirectTrack`, or `LavfiComplex`)
    /// given the mpv track IDs (`aid1`, `aid2`, ...) indexed by audio stream ordinal.
    pub fn mpv_route(&self, mpv_track_ids: &[i64]) -> MpvMixRoute {
        let mut active: Vec<(i64, f32)> = Vec::new();
        for (ordinal, &aid) in mpv_track_ids.iter().enumerate() {
            let gain = self.effective_stream_gain(ordinal);
            if gain > 0.0001 {
                active.push((aid, gain));
            }
        }
        if active.is_empty() {
            return MpvMixRoute::Silent;
        }
        if active.len() == 1 && (active[0].1 - 1.0).abs() < 0.001 {
            return MpvMixRoute::DirectTrack(active[0].0);
        }
        let mut chains = Vec::with_capacity(active.len() + 1);
        let mut labels = Vec::with_capacity(active.len());
        for (i, &(aid, gain)) in active.iter().enumerate() {
            let lbl = format!("[m{i}]");
            chains.push(format!("[aid{aid}]volume={gain:.4}{lbl}"));
            labels.push(lbl);
        }
        let limiter = if self.needs_limiter() {
            ",alimiter=limit=0.95:attack=5:release=50"
        } else {
            ""
        };
        if active.len() == 1 {
            chains.push(format!("{}anull{limiter}[ao]", labels[0]));
        } else {
            chains.push(format!(
                "{}amix=inputs={}:duration=longest:dropout_transition=0:normalize=0{limiter}[ao]",
                labels.concat(),
                active.len()
            ));
        }
        MpvMixRoute::LavfiComplex(chains.join(";"))
    }

    /// Flattened list of visible rows in canonical group order.
    pub fn visible_rows(&self) -> Vec<MixerRowView> {
        let mut rows = Vec::new();
        for group in &self.groups {
            let group_eff_muted = self.master_muted || group.muted;
            let detail = if !group.expandable && !group.contributing_apps.is_empty() {
                group.contributing_apps.join(", ")
            } else {
                String::new()
            };
            rows.push(MixerRowView {
                id: group.id.id().to_string(),
                label: group.label.clone(),
                detail,
                is_group: true,
                indented: false,
                expandable: group.expandable,
                expanded: group.expanded,
                volume: group.volume,
                muted: group.muted,
                effectively_muted: group_eff_muted,
                stream_ordinal: -1,
            });
            if group.expandable && group.expanded {
                for stream in &group.streams {
                    rows.push(MixerRowView {
                        id: format!("{}:{}", group.id.id(), stream.ordinal),
                        label: stream.label.clone(),
                        detail: String::new(),
                        is_group: false,
                        indented: true,
                        expandable: false,
                        expanded: false,
                        volume: stream.volume,
                        muted: stream.muted,
                        effectively_muted: group_eff_muted || stream.muted,
                        stream_ordinal: stream.ordinal as i32,
                    });
                }
            }
        }
        rows
    }
}

fn clamp_gain(v: f32) -> f32 {
    if v.is_nan() {
        1.0
    } else {
        v.clamp(0.0, MAX_GAIN)
    }
}

fn layout_matches_tracks(layout: &AudioLayout, tracks: &[TrackDescriptor]) -> bool {
    layout.streams.len() == tracks.len()
        && layout
            .streams
            .iter()
            .enumerate()
            .all(|(i, s)| s.audio_index as usize == i)
}

fn format_source_key(key: &str) -> Option<String> {
    if key.starts_with("off:") {
        return None;
    }
    if let Some(app) = key.strip_prefix("app:") {
        return Some(app.to_string());
    }
    match key {
        "system" => Some("PC".to_string()),
        "mic" => Some("Microphone".to_string()),
        "unknown mixed sources" => Some("PC (other)".to_string()),
        "" => None,
        other => Some(other.to_string()),
    }
}

fn build_groups_from_layout(layout: &AudioLayout, tracks: &[TrackDescriptor]) -> Vec<MixerGroup> {
    let mut groups = Vec::new();
    for canonical in MixerGroupId::ORDER {
        let matching_lgs: Vec<_> = layout
            .groups
            .iter()
            .filter(|g| MixerGroupId::from_layout_id(&g.id) == Some(canonical))
            .collect();
        if matching_lgs.is_empty() {
            continue;
        }

        let mut streams = Vec::new();
        let mut contributing_apps = Vec::new();
        let mut any_individual = false;

        for lg in &matching_lgs {
            if lg.individual && layout.version == 1 {
                any_individual = true;
            }
            for s in layout.streams.iter().filter(|s| s.group_id == lg.id) {
                let ordinal = s.audio_index as usize;
                let formatted: Vec<String> = s
                    .sources
                    .iter()
                    .filter_map(|src| format_source_key(src))
                    .collect();
                if !lg.individual || layout.version >= 2 {
                    for app in &formatted {
                        if app != canonical.label() && !contributing_apps.contains(app) {
                            contributing_apps.push(app.clone());
                        }
                    }
                }
                let label = if !formatted.is_empty() {
                    formatted.join(" + ")
                } else {
                    tracks
                        .get(ordinal)
                        .map(|t| t.title.clone())
                        .filter(|t| !t.is_empty())
                        .unwrap_or_else(|| format!("Track {}", ordinal + 1))
                };
                streams.push(MixerStream {
                    ordinal,
                    label,
                    volume: 1.0,
                    muted: false,
                });
            }
        }

        if streams.is_empty() {
            continue;
        }

        // Strict expandability rule (MIXER_INTERFACE_041.md):
        // Only Chat, Music, and PC may expand, and ONLY when v1 `individual == true`
        // AND there are independent per-app streams (never for v2/destructive mixes or RC16 Dual `system`).
        let has_app_stems = streams.iter().any(|s| s.label != canonical.label());
        let expandable = canonical.can_expand() && any_individual && has_app_stems;
        groups.push(MixerGroup {
            id: canonical,
            // A clip recorded as one track has the microphone in it too: "PC" would be wrong.
            label: if matching_lgs.iter().all(|lg| lg.id == "mixed") { "Mixed audio" } else { canonical.label() }.to_string(),
            contributing_apps,
            volume: 1.0,
            muted: false,
            expandable,
            expanded: false,
            streams,
        });
    }
    groups
}

/// Fallback mapping when no `AudioLayout` tag is present:
/// - Legacy 1-track clip -> `PC` (non-expandable)
/// - RC16 2-track clip -> `PC` + `Microphone` (both non-expandable)
/// - Multi-track clip -> classify by title when possible, otherwise `PC` (non-expandable)
fn build_fallback_groups(tracks: &[TrackDescriptor]) -> Vec<MixerGroup> {
    if tracks.is_empty() {
        return Vec::new();
    }
    if tracks.len() == 1 {
        let t = &tracks[0];
        let id = classify_track_title(&t.title).unwrap_or(MixerGroupId::Pc);
        return vec![MixerGroup {
            id,
            label: id.label().to_string(),
            contributing_apps: Vec::new(),
            volume: 1.0,
            muted: false,
            expandable: false,
            expanded: false,
            streams: vec![MixerStream {
                ordinal: t.ordinal,
                label: if t.title.is_empty() {
                    id.label().to_string()
                } else {
                    t.title.clone()
                },
                volume: 1.0,
                muted: false,
            }],
        }];
    }

    if tracks.len() == 2 {
        let first_id = classify_track_title(&tracks[0].title).unwrap_or(MixerGroupId::Pc);
        let second_id = classify_track_title(&tracks[1].title).unwrap_or(MixerGroupId::Microphone);
        if first_id != second_id {
            let mut pairs = vec![(first_id, &tracks[0]), (second_id, &tracks[1])];
            pairs.sort_by_key(|(id, _)| {
                MixerGroupId::ORDER
                    .iter()
                    .position(|c| c == id)
                    .unwrap_or(usize::MAX)
            });
            return pairs
                .into_iter()
                .map(|(id, t)| {
                    let contributing_apps = if !t.title.is_empty()
                        && !t.title.eq_ignore_ascii_case(id.label())
                    {
                        vec![t.title.clone()]
                    } else {
                        Vec::new()
                    };
                    MixerGroup {
                        id,
                        label: id.label().to_string(),
                        contributing_apps,
                        volume: 1.0,
                        muted: false,
                        expandable: false,
                        expanded: false,
                        streams: vec![MixerStream {
                            ordinal: t.ordinal,
                            label: if t.title.is_empty() {
                                id.label().to_string()
                            } else {
                                t.title.clone()
                            },
                            volume: 1.0,
                            muted: false,
                        }],
                    }
                })
                .collect();
        }
    }

    let mut buckets: [Vec<MixerStream>; 5] = Default::default();
    for t in tracks {
        let id = classify_track_title(&t.title).unwrap_or(MixerGroupId::Pc);
        let idx = MixerGroupId::ORDER
            .iter()
            .position(|&c| c == id)
            .unwrap_or(3);
        buckets[idx].push(MixerStream {
            ordinal: t.ordinal,
            label: if t.title.is_empty() {
                format!("Track {}", t.ordinal + 1)
            } else {
                t.title.clone()
            },
            volume: 1.0,
            muted: false,
        });
    }

    let mut groups = Vec::new();
    for (idx, streams) in buckets.into_iter().enumerate() {
        if streams.is_empty() {
            continue;
        }
        let id = MixerGroupId::ORDER[idx];
        groups.push(MixerGroup {
            id,
            label: id.label().to_string(),
            contributing_apps: Vec::new(),
            volume: 1.0,
            muted: false,
            // Without an explicit layout tag, we do not know whether tracks are independent per-app streams.
            expandable: false,
            expanded: false,
            streams,
        });
    }
    groups
}

fn classify_track_title(title: &str) -> Option<MixerGroupId> {
    let lower = title.to_ascii_lowercase();
    if lower.contains("mic") || lower.contains("microphone") {
        Some(MixerGroupId::Microphone)
    } else if lower.contains("game") {
        Some(MixerGroupId::Game)
    } else if lower.contains("chat") || lower.contains("discord") || lower.contains("voice") {
        Some(MixerGroupId::Chat)
    } else if lower.contains("music") || lower.contains("spotify") {
        Some(MixerGroupId::Music)
    } else if lower.contains("pc")
        || lower.contains("desktop")
        || lower.contains("system")
        || lower.contains("all audio")
    {
        Some(MixerGroupId::Pc)
    } else {
        None
    }
}

/// Pure coordinate mapping for G1 Compose lane drag:
/// converts an absolute pointer X coordinate into a clamped timeline position in ms,
/// independent of window width and free of accumulated delta drift.
#[allow(dead_code)]
pub fn map_drag_pointer_to_ms(
    pointer_x: f32,
    lane_x: f32,
    lane_width: f32,
    grab_offset_px: f32,
    duration_ms: f32,
) -> f32 {
    if lane_width <= 0.0 || duration_ms <= 0.0 {
        return 0.0;
    }
    let target_x = (pointer_x - lane_x) - grab_offset_px;
    ((target_x / lane_width) * duration_ms).clamp(0.0, duration_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use shadowless_client::{LayoutGroup, LayoutStream};

    #[test]
    fn drag_pointer_mapping_is_exact_across_window_widths() {
        // 120 s clip at 800 px, 1280 px, and 1920 px lane widths.
        for lane_w in [800.0_f32, 1280.0, 1920.0] {
            let lane_x = 24.0;
            let grab_offset = 30.0;
            // Pointer positioned so target_x == lane_w * 0.25 -> 30_000 ms.
            let pointer_x = lane_x + lane_w * 0.25 + grab_offset;
            let ms = map_drag_pointer_to_ms(pointer_x, lane_x, lane_w, grab_offset, 120_000.0);
            assert!((ms - 30_000.0).abs() < 0.01, "lane_w={lane_w} got {ms}");
            // Clamps cleanly at 0 and duration_ms.
            assert_eq!(map_drag_pointer_to_ms(0.0, lane_x, lane_w, grab_offset, 120_000.0), 0.0);
            assert_eq!(map_drag_pointer_to_ms(lane_x + lane_w * 2.0, lane_x, lane_w, grab_offset, 120_000.0), 120_000.0);
        }
    }

    fn tracks(titles: &[&str]) -> Vec<TrackDescriptor> {
        titles
            .iter()
            .enumerate()
            .map(|(ordinal, &t)| TrackDescriptor {
                ordinal,
                title: t.to_string(),
            })
            .collect()
    }

    #[test]
    fn a_clip_recorded_as_one_track_is_one_mixed_row() {
        let layout = AudioLayout {
            version: 1,
            groups: vec![LayoutGroup { id: "mixed".into(), name: "Mixed audio".into(), individual: false }],
            streams: vec![LayoutStream { audio_index: 0, group_id: "mixed".into(), sources: vec!["system".into(), "mic".into()] }],
        };
        let mixer = SharedMixer::from_tracks(&tracks(&[""]), Some(&layout));
        let rows = mixer.visible_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].label, "Mixed audio");
        assert!(!rows[0].expandable);
    }

    #[test]
    fn rc16_two_track_clip_maps_to_pc_and_microphone_non_expandable() {
        let t = tracks(&["Desktop Audio", "Microphone"]);
        let mixer = SharedMixer::from_tracks(&t, None);
        let rows = mixer.visible_rows();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].label, "PC");
        assert!(!rows[0].expandable);
        assert_eq!(rows[1].label, "Microphone");
        assert!(!rows[1].expandable);
    }

    #[test]
    fn legacy_single_track_clip_maps_to_pc_without_children() {
        let t = tracks(&[""]);
        let mixer = SharedMixer::from_tracks(&t, None);
        let rows = mixer.visible_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].label, "PC");
        assert!(!rows[0].expandable);
    }

    #[test]
    fn hypothetical_per_app_layout_orders_groups_and_only_expands_independent_groups() {
        let layout = AudioLayout {
            version: 1,
            groups: vec![
                LayoutGroup { id: "mic".into(), name: "Microphone".into(), individual: true },
                LayoutGroup { id: "pc".into(), name: "PC".into(), individual: false },
                LayoutGroup { id: "music".into(), name: "Music".into(), individual: true },
                LayoutGroup { id: "chat".into(), name: "Chat".into(), individual: true },
                LayoutGroup { id: "game".into(), name: "Game".into(), individual: true },
            ],
            streams: vec![
                LayoutStream { audio_index: 0, group_id: "game".into(), sources: vec!["app:Counter-Strike 2".into()] },
                LayoutStream { audio_index: 1, group_id: "chat".into(), sources: vec!["app:Discord".into()] },
                LayoutStream { audio_index: 2, group_id: "chat".into(), sources: vec!["app:TeamSpeak".into()] },
                LayoutStream { audio_index: 3, group_id: "music".into(), sources: vec!["app:Spotify".into()] },
                LayoutStream { audio_index: 4, group_id: "pc".into(), sources: vec!["app:Browser".into(), "system".into()] },
                LayoutStream { audio_index: 5, group_id: "mic".into(), sources: vec!["mic".into()] },
            ],
        };
        let t = tracks(&["", "", "", "", "", ""]);
        let mut mixer = SharedMixer::from_tracks(&t, Some(&layout));

        let rows = mixer.visible_rows();
        let labels: Vec<&str> = rows.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(labels, vec!["Game", "Chat", "Music", "PC", "Microphone"]);

        // Game & Microphone are direct (never expandable even if layout says individual=true).
        assert!(!rows[0].expandable);
        assert!(!rows[4].expandable);
        // Chat & Music have individual=true -> expandable.
        assert!(rows[1].expandable);
        assert!(rows[2].expandable);
        // PC is destructively mixed (individual=false) -> NEVER expandable.
        assert!(!rows[3].expandable);

        // Expanding Chat reveals Discord and TeamSpeak; trying to expand PC does nothing.
        mixer.toggle_group_expanded(MixerGroupId::Chat);
        mixer.toggle_group_expanded(MixerGroupId::Pc);
        let expanded_labels: Vec<&str> = mixer
            .visible_rows()
            .into_iter()
            .map(|r| r.label)
            .collect::<Vec<_>>()
            .leak()
            .iter()
            .map(|s| s.as_str())
            .collect();
        assert_eq!(
            expanded_labels,
            vec!["Game", "Chat", "Discord", "TeamSpeak", "Music", "PC", "Microphone"]
        );
    }

    #[test]
    fn gain_math_multiplies_master_group_and_child_without_overwriting_child() {
        let layout = AudioLayout {
            version: 1,
            groups: vec![LayoutGroup {
                id: "chat".into(),
                name: "Chat".into(),
                individual: true,
            }],
            streams: vec![LayoutStream {
                audio_index: 0,
                group_id: "chat".into(),
                sources: vec!["app:Discord".into()],
            }],
        };
        let t = tracks(&["Discord"]);
        let mut mixer = SharedMixer::from_tracks(&t, Some(&layout));

        mixer.set_master_volume(0.8);
        mixer.set_group_volume(MixerGroupId::Chat, 0.5);
        mixer.set_stream_volume(0, 1.5);

        // Child retains its own 1.5 value; effective = 0.8 * 0.5 * 1.5 = 0.6.
        assert!((mixer.groups[0].streams[0].volume - 1.5).abs() < 1e-5);
        assert!((mixer.effective_stream_gain(0) - 0.6).abs() < 1e-5);
        assert!(!mixer.needs_limiter());

        // Boosting master to 1.5 makes effective = 1.5 * 0.5 * 1.5 = 1.125 > 1.0 -> limiter engaged.
        mixer.set_master_volume(1.5);
        assert!((mixer.effective_stream_gain(0) - 1.125).abs() < 1e-5);
        assert!(mixer.needs_limiter());
    }

    #[test]
    fn mute_inheritance_preserves_child_mute_state() {
        let layout = AudioLayout {
            version: 1,
            groups: vec![LayoutGroup {
                id: "chat".into(),
                name: "Chat".into(),
                individual: true,
            }],
            streams: vec![
                LayoutStream { audio_index: 0, group_id: "chat".into(), sources: vec!["app:Discord".into()] },
                LayoutStream { audio_index: 1, group_id: "chat".into(), sources: vec!["app:TeamSpeak".into()] },
            ],
        };
        let t = tracks(&["Discord", "TeamSpeak"]);
        let mut mixer = SharedMixer::from_tracks(&t, Some(&layout));

        // Mute TeamSpeak individually, then mute the whole Chat group.
        mixer.toggle_stream_mute(1);
        mixer.toggle_group_mute(MixerGroupId::Chat);
        assert_eq!(mixer.effective_stream_gain(0), 0.0);
        assert_eq!(mixer.effective_stream_gain(1), 0.0);

        // Unmuting Chat restores Discord (unmuted) while keeping TeamSpeak muted.
        mixer.toggle_group_mute(MixerGroupId::Chat);
        assert!((mixer.effective_stream_gain(0) - 1.0).abs() < 1e-5);
        assert_eq!(mixer.effective_stream_gain(1), 0.0);
        assert!(mixer.groups[0].streams[1].muted);
    }

    #[test]
    fn v2_destructive_groups_show_contributing_apps_read_only_without_sliders() {
        let layout = AudioLayout {
            version: 2,
            groups: vec![
                LayoutGroup { id: "pc".into(), name: "PC".into(), individual: false },
                LayoutGroup { id: "chat".into(), name: "Chat".into(), individual: false },
            ],
            streams: vec![
                LayoutStream { audio_index: 0, group_id: "pc".into(), sources: vec!["system".into()] },
                LayoutStream {
                    audio_index: 1,
                    group_id: "chat".into(),
                    sources: vec!["app:Discord".into(), "app:TeamSpeak".into()],
                },
            ],
        };
        let t = tracks(&["PC", "Chat"]);
        let mixer = SharedMixer::from_tracks(&t, Some(&layout));
        let rows = mixer.visible_rows();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].label, "Chat");
        assert!(!rows[0].expandable);
        assert_eq!(rows[0].detail, "Discord, TeamSpeak");
        assert_eq!(rows[1].label, "PC");
        assert!(!rows[1].expandable);
    }

    #[test]
    fn two_track_pc_other_and_microphone_without_tag_maps_to_pc_and_microphone() {
        let t = tracks(&["PC (other)", "Microphone"]);
        let mixer = SharedMixer::from_tracks(&t, None);
        let rows = mixer.visible_rows();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].label, "PC");
        assert_eq!(rows[0].detail, "PC (other)");
        assert!(!rows[0].expandable);
        assert_eq!(rows[1].label, "Microphone");
        assert_eq!(rows[1].detail, "");
        assert!(!rows[1].expandable);
    }

    #[test]
    fn mpv_route_and_prefs_round_trip() {
        let t = tracks(&["PC", "Microphone"]);
        let mut mixer = SharedMixer::from_tracks(&t, None);
        mixer.set_group_volume(MixerGroupId::Pc, 1.5);
        mixer.set_group_volume(MixerGroupId::Microphone, 0.5);

        let route = mixer.mpv_route(&[1, 2]);
        match route {
            MpvMixRoute::LavfiComplex(fg) => {
                assert!(fg.contains("[aid1]volume=1.5000[m0]"));
                assert!(fg.contains("[aid2]volume=0.5000[m1]"));
                assert!(fg.contains("amix=inputs=2"));
                assert!(fg.contains("alimiter=limit=0.95"));
            }
            other => panic!("expected LavfiComplex, got {other:?}"),
        }

        let prefs = mixer.snapshot_prefs();
        let mut restored = SharedMixer::from_tracks(&t, None);
        restored.apply_prefs(&prefs);
        assert!((restored.effective_stream_gain(0) - 1.5).abs() < 1e-5);
        assert!((restored.effective_stream_gain(1) - 0.5).abs() < 1e-5);
    }

    #[test]
    fn master_scales_tracks_multiplicatively_in_live_and_export_and_reset_restores_unity() {
        let t = tracks(&["PC", "Microphone"]);
        let mut mixer = SharedMixer::from_tracks(&t, None);
        mixer.set_group_volume(MixerGroupId::Pc, 1.2);
        mixer.set_group_volume(MixerGroupId::Microphone, 0.8);
        mixer.set_master_volume(0.5);

        // Individual group sliders remain untouched while effective gains multiply by Master.
        let rows = mixer.visible_rows();
        assert!((rows[0].volume - 1.2).abs() < 1e-5);
        assert!((rows[1].volume - 0.8).abs() < 1e-5);
        assert!((mixer.effective_stream_gain(0) - 0.6).abs() < 1e-5);
        assert!((mixer.effective_stream_gain(1) - 0.4).abs() < 1e-5);

        // Export dB sum matches live multiplicative gain (`track * master`) within 0.1 dB.
        let (master_db, track_dbs, limiter) = mixer.export_db_gains(2);
        assert_eq!(master_db, -60); // 0.5 -> -6.0 dB
        assert_eq!(track_dbs, vec![Some(16), Some(-19)]); // 1.2 -> +1.6 dB, 0.8 -> -1.9 dB
        assert!(!limiter);
        let pc_linear = 10.0f32.powf((master_db + track_dbs[0].unwrap()) as f32 / 200.0);
        let mic_linear = 10.0f32.powf((master_db + track_dbs[1].unwrap()) as f32 / 200.0);
        assert!((pc_linear - 0.6).abs() < 0.01, "pc_linear={pc_linear}");
        assert!((mic_linear - 0.4).abs() < 0.01, "mic_linear={mic_linear}");

        // Independent per-bar resets only touch their own bar.
        mixer.toggle_master_mute();
        mixer.toggle_group_mute(MixerGroupId::Pc);
        mixer.reset_row(0); // PC only
        assert!(mixer.master_muted);
        assert!((mixer.master_volume - 0.5).abs() < 1e-5);
        assert!((mixer.visible_rows()[0].volume - 1.0).abs() < 1e-5);
        assert!(!mixer.visible_rows()[0].muted);
        assert!((mixer.visible_rows()[1].volume - 0.8).abs() < 1e-5);

        mixer.reset_master(); // Master only
        assert!(!mixer.master_muted);
        assert!((mixer.master_volume - 1.0).abs() < 1e-5);
        assert!((mixer.visible_rows()[1].volume - 0.8).abs() < 1e-5);

        // Reset restores Master + all groups/streams to 100% and unmuted (0 dB export).
        mixer.reset();
        assert!((mixer.master_volume - 1.0).abs() < 1e-5);
        assert!(!mixer.master_muted);
        assert!((mixer.effective_stream_gain(0) - 1.0).abs() < 1e-5);
        assert!((mixer.effective_stream_gain(1) - 1.0).abs() < 1e-5);
        assert_eq!(mixer.export_db_gains(2), (0, vec![Some(0), Some(0)], false));
    }
}

/// Convert linear gain (`> 0.0`, up to `2.0`) to tenths of a dB within `crates/media`'s
/// accepted range (`-300..=+120`, i.e. `-30.0..=+12.0 dB`). Unity (`~1.0`) maps to `0`.
pub fn linear_to_tenths_db(gain: f32) -> i16 {
    if !gain.is_finite() || (gain - 1.0).abs() < 0.005 {
        return 0;
    }
    let db10 = (20.0 * gain.max(0.0001).log10() * 10.0).round();
    db10.clamp(-300.0, 120.0) as i16
}
