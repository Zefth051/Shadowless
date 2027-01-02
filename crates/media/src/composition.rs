//! Non-destructive composition model for Quick Editor imported audio clips,
//! and how FFmpeg renders them for the preview and the export.
//!
//! Original recorded audio stays synchronized with the video and is controlled
//! only through the shared mixer. This module manages additional imported audio
//! items (sound effects, music) placed below the video timeline and compiles
//! them into an FFmpeg filtergraph (`atrim`, `volume`, `afade`, `adelay`,
//! `amix`, `alimiter`).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::{process, CancellationToken, MediaError};

/// Maximum linear gain for an imported audio item (200% / +6 dB).
pub const MAX_ITEM_VOLUME: f32 = 2.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompositionError {
    InvalidTrimRange { in_trim_ms: u64, out_trim_ms: u64 },
}

/// One non-destructive imported audio clip placed on the Quick Editor timeline.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportedAudioItem {
    pub id: u64,
    pub source_path: PathBuf,
    /// Start position on the clip timeline (milliseconds from clip 0:00).
    pub timeline_start_ms: u64,
    /// Trim in-point inside `source_path` (milliseconds).
    pub in_trim_ms: u64,
    /// Optional trim out-point inside `source_path` (milliseconds). `None` = full length.
    pub out_trim_ms: Option<u64>,
    /// Linear volume multiplier in `0.0..=2.0` (`1.0` = 100%).
    pub volume: f32,
    pub muted: bool,
    pub fade_in_ms: u64,
    pub fade_out_ms: u64,
}

impl ImportedAudioItem {
    pub fn new(source_path: impl Into<PathBuf>, timeline_start_ms: u64) -> Self {
        Self {
            id: 0,
            source_path: source_path.into(),
            timeline_start_ms,
            in_trim_ms: 0,
            out_trim_ms: None,
            volume: 1.0,
            muted: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
        }
    }

    /// Trimmed duration in milliseconds, if `out_trim_ms` is known.
    pub fn trimmed_duration_ms(&self) -> Option<u64> {
        self.out_trim_ms
            .map(|out| out.saturating_sub(self.in_trim_ms))
    }

    pub fn is_audible(&self) -> bool {
        !self.muted && self.volume > 0.0001
    }
}

/// Non-destructive collection of imported audio items for one Quick Editor session.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AudioComposition {
    next_id: u64,
    items: Vec<ImportedAudioItem>,
}

impl AudioComposition {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            items: Vec::new(),
        }
    }

    pub fn items(&self) -> &[ImportedAudioItem] {
        &self.items
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Add an imported audio item and return its assigned ID.
    pub fn add(&mut self, mut item: ImportedAudioItem) -> Result<u64, CompositionError> {
        if let Some(out) = item.out_trim_ms {
            if out <= item.in_trim_ms {
                return Err(CompositionError::InvalidTrimRange {
                    in_trim_ms: item.in_trim_ms,
                    out_trim_ms: out,
                });
            }
        }
        item.volume = clamp_volume(item.volume);
        let id = self.next_id;
        self.next_id += 1;
        item.id = id;
        self.items.push(item);
        Ok(id)
    }

    pub fn move_item(&mut self, id: u64, timeline_start_ms: u64) -> bool {
        if let Some(item) = self.items.iter_mut().find(|i| i.id == id) {
            item.timeline_start_ms = timeline_start_ms;
            true
        } else {
            false
        }
    }

    pub fn trim_item(
        &mut self,
        id: u64,
        in_trim_ms: u64,
        out_trim_ms: Option<u64>,
    ) -> Result<bool, CompositionError> {
        if let Some(out) = out_trim_ms {
            if out <= in_trim_ms {
                return Err(CompositionError::InvalidTrimRange {
                    in_trim_ms,
                    out_trim_ms: out,
                });
            }
        }
        if let Some(item) = self.items.iter_mut().find(|i| i.id == id) {
            item.in_trim_ms = in_trim_ms;
            item.out_trim_ms = out_trim_ms;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn set_volume(&mut self, id: u64, volume: f32) -> bool {
        if let Some(item) = self.items.iter_mut().find(|i| i.id == id) {
            item.volume = clamp_volume(volume);
            true
        } else {
            false
        }
    }

    pub fn set_muted(&mut self, id: u64, muted: bool) -> bool {
        if let Some(item) = self.items.iter_mut().find(|i| i.id == id) {
            item.muted = muted;
            true
        } else {
            false
        }
    }

    pub fn set_fades(&mut self, id: u64, fade_in_ms: u64, fade_out_ms: u64) -> bool {
        if let Some(item) = self.items.iter_mut().find(|i| i.id == id) {
            item.fade_in_ms = fade_in_ms;
            item.fade_out_ms = fade_out_ms;
            true
        } else {
            false
        }
    }

    pub fn remove(&mut self, id: u64) -> Option<ImportedAudioItem> {
        let idx = self.items.iter().position(|i| i.id == id)?;
        Some(self.items.remove(idx))
    }

    /// Reset volume (100%) and mute (off) on every imported audio item.
    pub fn reset_levels(&mut self) {
        for item in &mut self.items {
            item.volume = 1.0;
            item.muted = false;
        }
    }

    /// Return a copy with every imported item's gain scaled by `master_gain`
    /// (`0.0` mutes all items), preserving the original items' slider values.
    pub fn scaled_by_master(&self, master_gain: f32) -> Self {
        let g = if master_gain.is_finite() { master_gain.max(0.0) } else { 1.0 };
        let mut out = self.clone();
        for item in &mut out.items {
            if g <= 0.0001 {
                item.muted = true;
            } else {
                item.volume *= g;
            }
        }
        out
    }
}

/// Audio and video containers that hold their own data: a renamed playlist must not open other files.
const ADDED_FORMATS: &str = "wav,w64,aiff,flac,mp3,aac,ogg,mov,mp4,m4a,matroska,webm,asf,caf,avi";

/// The items heard inside the cut. An item that is missing or malformed fails the export instead of being left out.
pub(crate) fn audible_between(items: &[ImportedAudioItem], start: Duration, end: Duration) -> Result<Vec<&ImportedAudioItem>, MediaError> {
    let mut heard = Vec::new();
    for item in items.iter().filter(|item| item.is_audible()) {
        if !item.volume.is_finite() || item.out_trim_ms.is_some_and(|out| out <= item.in_trim_ms) {
            return Err(MediaError::Invalid("Added audio has an invalid volume or range"));
        }
        let from = Duration::from_millis(item.timeline_start_ms);
        let to = item.trimmed_duration_ms().map(|length| from.saturating_add(Duration::from_millis(length)));
        if from >= end || to.is_some_and(|to| to <= start) {
            continue;
        }
        if !item.source_path.is_absolute() || !item.source_path.is_file() {
            return Err(MediaError::Invalid("An added audio file is no longer there"));
        }
        heard.push(item);
    }
    Ok(heard)
}

/// Renders the items into one WAV that starts at `start` and ends at `end` (seconds on the clip's timeline). A step of
/// its own: small errors in someone's MP3 are normal, while the export itself stops at the first one.
pub(crate) fn render_added(
    ffmpeg: &Path, items: &[&ImportedAudioItem], start: f64, end: f64, wav: &Path, cancel: &CancellationToken,
) -> Result<(), MediaError> {
    let mut command = Command::new(ffmpeg);
    command.args(["-nostdin", "-hide_banner", "-loglevel", "error"]);
    let (mut graph, mut labels) = (String::new(), String::new());
    for (index, item) in items.iter().enumerate() {
        command.args(["-protocol_whitelist", "file", "-format_whitelist", ADDED_FORMATS, "-vn", "-i"]).arg(&item.source_path);
        // `adelay` leaves no usable timestamps on the silence it adds: count samples, or the cut below drops it.
        graph.push_str(&format!(
            "[{index}:a:0]aformat=sample_rates=48000:channel_layouts=stereo,{},asetpts=N/SR/TB[added{index}];", build_item_filter(item, 0)
        ));
        labels.push_str(&format!("[added{index}]"));
    }
    graph.push_str(&format!(
        "{labels}amix=inputs={}:normalize=0:duration=longest,apad,atrim=start={start:.6}:end={end:.6},asetpts=PTS-STARTPTS,\
         alimiter=limit=0.97:level=0:latency=1[out]", items.len()
    ));
    command.args(["-filter_complex", &graph, "-map", "[out]", "-c:a", "pcm_s16le", "-rf64", "auto", "-f", "wav", "-y"]).arg(wav);
    process::run(command, cancel, Duration::from_secs(300), process::read_probe, || {}).map(drop)
}

/// Deterministic content hash of a composition + recorded gains + clip path/duration
/// so identical preview states reuse the cached WAV without re-rendering.
pub fn composition_preview_hash(
    composition: &AudioComposition,
    source_video: &Path,
    clip_duration_ms: u64,
    recorded_streams: &[(usize, f32)],
) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    let mix = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= b as u64;
            *h = h.wrapping_mul(0x100000001b3);
        }
    };
    mix(&mut h, source_video.to_string_lossy().as_bytes());
    mix(&mut h, &clip_duration_ms.to_le_bytes());
    for &(ord, g) in recorded_streams {
        mix(&mut h, &(ord as u64).to_le_bytes());
        mix(&mut h, &((g * 10_000.0).round() as i32).to_le_bytes());
    }
    for item in composition.items() {
        mix(&mut h, item.source_path.to_string_lossy().as_bytes());
        mix(&mut h, &item.timeline_start_ms.to_le_bytes());
        mix(&mut h, &item.in_trim_ms.to_le_bytes());
        mix(&mut h, &item.out_trim_ms.unwrap_or(u64::MAX).to_le_bytes());
        mix(&mut h, &((item.volume * 10_000.0).round() as i32).to_le_bytes());
        mix(&mut h, &[u8::from(item.muted)]);
        mix(&mut h, &item.fade_in_ms.to_le_bytes());
        mix(&mut h, &item.fade_out_ms.to_le_bytes());
    }
    h
}

/// Shared recorded-stream gain filter (`[0:a:N]volume=G[label]`) used by
/// `build_full_mix_preview_wav_plan`.
pub fn build_recorded_filter(stream_ord: usize, gain: f32, label: &str) -> String {
    format!("[0:a:{stream_ord}]volume={gain:.4}[{label}]")
}

/// Build FFmpeg arguments to pre-render ONE full-mix timeline-aligned WAV
/// (`time 0 == clip time 0`, length == `clip_duration_ms`) containing both the clip's
/// recorded audio streams (each with its effective `SharedMixer` gain) and all audible
/// imported items (`build_item_filter`), mixed via `amix` + `alimiter`.
///
/// Played by mpv as the sole audio track (`audio-files=<wav>`, `aid=<external>`, no
/// `lavfi-complex`) so seek, pause, and speed stay natively synchronized.
pub fn build_full_mix_preview_wav_plan(
    composition: &AudioComposition,
    source_video: &Path,
    clip_duration_ms: u64,
    recorded_streams: &[(usize, f32)],
    output_wav: &Path,
) -> Option<Vec<String>> {
    if clip_duration_ms == 0 {
        return None;
    }
    let active_imported: Vec<&ImportedAudioItem> =
        composition.items().iter().filter(|i| i.is_audible()).collect();
    if active_imported.is_empty() {
        return None;
    }
    let active_recorded: Vec<(usize, f32)> = recorded_streams
        .iter()
        .copied()
        .filter(|(_, g)| *g > 0.0001)
        .collect();

    let mut args = vec![
        "-hide_banner".to_string(),
        "-y".to_string(),
        "-i".to_string(),
        source_video.to_string_lossy().into_owned(),
    ];

    let mut chains = Vec::new();
    let mut labels = Vec::new();
    let mut next_input_idx = 1usize;

    if active_recorded.is_empty() {
        args.push("-f".to_string());
        args.push("lavfi".to_string());
        args.push("-t".to_string());
        args.push(fmt_sec(clip_duration_ms));
        args.push("-i".to_string());
        args.push("anullsrc=r=48000:cl=stereo".to_string());
        chains.push(format!("[{next_input_idx}:a:0]anull[base]"));
        labels.push("[base]".to_string());
        next_input_idx += 1;
    } else {
        for (idx, (stream_ord, gain)) in active_recorded.iter().enumerate() {
            let lbl = format!("rec{idx}");
            chains.push(build_recorded_filter(*stream_ord, *gain, &lbl));
            labels.push(format!("[{lbl}]"));
        }
    }

    for (idx, item) in active_imported.iter().enumerate() {
        let input_idx = next_input_idx + idx;
        args.push("-i".to_string());
        args.push(item.source_path.to_string_lossy().into_owned());
        let lbl = format!("imp{idx}");
        let chain = build_item_filter(item, 0);
        chains.push(format!("[{input_idx}:a:0]{chain}[{lbl}]"));
        labels.push(format!("[{lbl}]"));
    }

    chains.push(format!(
        "{}amix=inputs={}:duration=first:dropout_transition=0:normalize=0,alimiter=limit=0.95:attack=5:release=50[aout]",
        labels.concat(),
        labels.len()
    ));

    args.push("-filter_complex".to_string());
    args.push(chains.join(";"));
    args.push("-map".to_string());
    args.push("[aout]".to_string());
    args.push("-vn".to_string());
    args.push("-t".to_string());
    args.push(fmt_sec(clip_duration_ms));
    args.push("-c:a".to_string());
    args.push("pcm_s16le".to_string());
    args.push("-ar".to_string());
    args.push("48000".to_string());
    args.push("-ac".to_string());
    args.push("2".to_string());
    args.push(output_wav.to_string_lossy().into_owned());
    Some(args)
}

/// Shared per-item audio filter chain (`atrim` -> `asetpts` -> `volume` -> `afade` -> `adelay`)
/// used by both export (`render_added`) and the timeline-aligned previews.
pub fn build_item_filter(item: &ImportedAudioItem, clip_start_ms: u64) -> String {
    let mut filters = Vec::new();
    if item.in_trim_ms > 0 || item.out_trim_ms.is_some() {
        let mut atrim = format!("atrim=start={}", fmt_sec(item.in_trim_ms));
        if let Some(out_ms) = item.out_trim_ms {
            atrim.push_str(&format!(":end={}", fmt_sec(out_ms)));
        }
        filters.push(atrim);
        filters.push("asetpts=PTS-STARTPTS".to_string());
    }
    if (item.volume - 1.0).abs() > 0.0001 {
        filters.push(format!("volume={:.4}", item.volume));
    }
    if item.fade_in_ms > 0 {
        filters.push(format!("afade=t=in:st=0:d={}", fmt_sec(item.fade_in_ms)));
    }
    if item.fade_out_ms > 0 {
        if let Some(dur_ms) = item.trimmed_duration_ms() {
            let start_ms = dur_ms.saturating_sub(item.fade_out_ms);
            filters.push(format!(
                "afade=t=out:st={}:d={}",
                fmt_sec(start_ms),
                fmt_sec(item.fade_out_ms)
            ));
        }
    }
    let delay_ms = item.timeline_start_ms.saturating_sub(clip_start_ms);
    if delay_ms > 0 {
        filters.push(format!("adelay={delay_ms}|{delay_ms}"));
    }
    if filters.is_empty() {
        filters.push("anull".to_string());
    }
    filters.join(",")
}

/// Build FFmpeg arguments to pre-render a single timeline-aligned temporary WAV
/// (`time 0 == clip time 0`, length == `clip_duration_ms`) containing all audible
/// imported audio items. Returns `None` when there are no audible items or duration is 0.
pub fn build_preview_wav_plan(
    composition: &AudioComposition,
    clip_duration_ms: u64,
    output_wav: &Path,
) -> Option<Vec<String>> {
    if clip_duration_ms == 0 {
        return None;
    }
    let active: Vec<&ImportedAudioItem> =
        composition.items().iter().filter(|i| i.is_audible()).collect();
    if active.is_empty() {
        return None;
    }

    let mut args = vec![
        "-hide_banner".to_string(),
        "-y".to_string(),
        "-f".to_string(),
        "lavfi".to_string(),
        "-t".to_string(),
        fmt_sec(clip_duration_ms),
        "-i".to_string(),
        "anullsrc=r=48000:cl=stereo".to_string(),
    ];
    for item in &active {
        args.push("-i".to_string());
        args.push(item.source_path.to_string_lossy().into_owned());
    }

    let mut chains = vec!["[0:a:0]anull[base]".to_string()];
    let mut labels = vec!["[base]".to_string()];
    for (idx, item) in active.iter().enumerate() {
        let input_idx = idx + 1;
        let lbl = format!("imp{idx}");
        let chain = build_item_filter(item, 0);
        chains.push(format!("[{input_idx}:a:0]{chain}[{lbl}]"));
        labels.push(format!("[{lbl}]"));
    }
    chains.push(format!(
        "{}amix=inputs={}:duration=first:dropout_transition=0:normalize=0,alimiter=limit=0.95:attack=5:release=50[aout]",
        labels.concat(),
        labels.len()
    ));

    args.push("-filter_complex".to_string());
    args.push(chains.join(";"));
    args.push("-map".to_string());
    args.push("[aout]".to_string());
    args.push("-c:a".to_string());
    args.push("pcm_s16le".to_string());
    args.push("-ar".to_string());
    args.push("48000".to_string());
    args.push("-ac".to_string());
    args.push("2".to_string());
    args.push(output_wav.to_string_lossy().into_owned());
    Some(args)
}

fn clamp_volume(v: f32) -> f32 {
    if v.is_nan() {
        1.0
    } else {
        v.clamp(0.0, MAX_ITEM_VOLUME)
    }
}

fn fmt_sec(ms: u64) -> String {
    format!("{:.3}", ms as f64 / 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composition_crud_add_move_trim_remove() {
        let mut comp = AudioComposition::new();
        let id = comp
            .add(ImportedAudioItem::new("/tmp/boom.wav", 5_000))
            .unwrap();
        assert_eq!(comp.items().len(), 1);
        assert!(comp.move_item(id, 12_500));
        assert_eq!(comp.items()[0].timeline_start_ms, 12_500);

        assert!(comp.trim_item(id, 500, Some(3_000)).unwrap());
        assert_eq!(comp.items()[0].trimmed_duration_ms(), Some(2_500));

        // Invalid trim range is rejected.
        assert_eq!(
            comp.trim_item(id, 3_000, Some(1_000)),
            Err(CompositionError::InvalidTrimRange {
                in_trim_ms: 3_000,
                out_trim_ms: 1_000
            })
        );

        let removed = comp.remove(id).unwrap();
        assert_eq!(removed.id, id);
        assert!(comp.is_empty());
    }

    #[test]
    fn preview_wav_plan_builds_timeline_aligned_args() {
        let mut comp = AudioComposition::new();
        comp.add(ImportedAudioItem::new("/sfx/a.wav", 5_000)).unwrap();
        comp.add(ImportedAudioItem::new("/sfx/b.wav", 35_000)).unwrap();
        let args = build_preview_wav_plan(&comp, 60_000, Path::new("/tmp/preview.wav"))
            .expect("preview plan");
        assert!(args.windows(2).any(|w| w == ["-t", "60.000"]));
        assert!(args.windows(2).any(|w| w == ["-c:a", "pcm_s16le"]));
        let fc_idx = args.iter().position(|a| a == "-filter_complex").unwrap();
        let fg = &args[fc_idx + 1];
        assert!(fg.contains("[1:a:0]adelay=5000|5000[imp0]"));
        assert!(fg.contains("[2:a:0]adelay=35000|35000[imp1]"));
        assert!(fg.contains("amix=inputs=3:duration=first:dropout_transition=0:normalize=0"));
    }

    #[test]
    fn full_mix_preview_wav_plan_includes_recorded_streams_with_effective_gains() {
        let mut comp = AudioComposition::new();
        comp.add(ImportedAudioItem::new("/sfx/tone.wav", 15_000)).unwrap();
        let args = build_full_mix_preview_wav_plan(
            &comp,
            Path::new("/clips/game.mkv"),
            120_000,
            &[(0, 0.75), (1, 0.0), (2, 1.25)],
            Path::new("/tmp/full_mix.wav"),
        )
        .expect("full-mix preview plan");
        assert!(args.windows(2).any(|w| w == ["-i", "/clips/game.mkv"]));
        assert!(args.windows(2).any(|w| w == ["-t", "120.000"]));
        let fc_idx = args.iter().position(|a| a == "-filter_complex").unwrap();
        let fg = &args[fc_idx + 1];
        assert!(fg.contains("[0:a:0]volume=0.7500[rec0]"));
        assert!(!fg.contains("[0:a:1]"));
        assert!(fg.contains("[0:a:2]volume=1.2500[rec1]"));
        assert!(fg.contains("[1:a:0]adelay=15000|15000[imp0]"));
        assert!(fg.contains("amix=inputs=3:duration=first:dropout_transition=0:normalize=0,alimiter=limit=0.95"));
    }

    #[test]
    fn scaled_by_master_multiplies_imported_items_and_reset_levels_restores_unity() {
        let mut comp = AudioComposition::new();
        let id = comp.add(ImportedAudioItem::new("/sfx/a.wav", 0)).unwrap();
        comp.set_volume(id, 1.2);
        let scaled = comp.scaled_by_master(0.5);
        assert!((scaled.items()[0].volume - 0.6).abs() < 1e-5);
        assert!(!scaled.items()[0].muted);
        // Original item slider remains unchanged.
        assert!((comp.items()[0].volume - 1.2).abs() < 1e-5);

        let muted = comp.scaled_by_master(0.0);
        assert!(muted.items()[0].muted);

        comp.set_muted(id, true);
        comp.reset_levels();
        assert!((comp.items()[0].volume - 1.0).abs() < 1e-5);
        assert!(!comp.items()[0].muted);
    }
}
