use std::{
    fs,
    path::Path,
    process::Command,
    sync::{
        atomic::{AtomicI64, Ordering},
        Arc,
    },
    time::Duration,
};

use crate::{
    audio_layout, chapters, input_options, replace_export, AudioExportMode, AudioLayout,
    CancellationToken, ClipInfo, ExportSettings, LayoutGroup, LayoutStream, MediaError,
    MediaService, StreamInfo, StreamKind,
};
use crate::stems::TIMING_TOLERANCE;

const LIMITER: &str = "alimiter=limit=0.97:level=0:latency=1";

pub(crate) struct AudioExport {
    pub layout: AudioLayout,
    tracks: Vec<OutputTrack>,
    graph: Vec<String>,
}

struct OutputTrack {
    input: u32,
    ordinal: usize,
    language: String,
    channels: u32,
    filter: Option<String>,
    mixed: bool,
}

struct Input<'a> {
    index: u32,
    ordinal: usize,
    info: &'a StreamInfo,
    stream: &'a LayoutStream,
    source_gain: i16,
    group_gain: i16,
}

impl Input<'_> {
    fn total(&self, master: i16) -> i16 {
        (self.source_gain + self.group_gain + master).clamp(-600, 240)
    }
}

impl AudioExport {
    pub fn plan<'a>(
        layout: &'a AudioLayout,
        audio: &[u32],
        selected: &[u32],
        settings: &ExportSettings,
        streams: &'a [StreamInfo],
    ) -> Result<Self, MediaError> {
        let inputs = selected
            .iter()
            .filter_map(|index| {
                let ordinal = audio
                    .iter()
                    .position(|i| i == index)
                    .expect("validated selection");
                let stream = &layout.streams[ordinal];
                if settings.muted_groups.contains(&stream.group_id) {
                    return None;
                }
                let muted = stream
                    .sources
                    .iter()
                    .filter(|source| settings.muted_sources.contains(source))
                    .count();
                if muted != 0 && muted == stream.sources.len() {
                    return None;
                }
                if muted != 0 {
                    return Some(Err(MediaError::Invalid(
                        "Mute all sources in an already mixed track to mute that track",
                    )));
                }
                let source_gain = stream.sources.first().map_or(0, |key| gain(&settings.source_gain_tenths_db, key));
                if stream
                    .sources
                    .iter()
                    .any(|key| gain(&settings.source_gain_tenths_db, key) != source_gain)
                {
                    return Some(Err(MediaError::Invalid(
                        "Sources in an already mixed track must have the same source gain",
                    )));
                }
                Some(Ok(Input {
                    index: *index,
                    ordinal,
                    info: streams
                        .iter()
                        .find(|stream| stream.index == *index)
                        .expect("validated audio stream"),
                    stream,
                    source_gain,
                    group_gain: gain(&settings.group_gain_tenths_db, &stream.group_id),
                }))
            })
            .collect::<Result<Vec<_>, _>>()?;

        let mut plan = Self {
            layout: AudioLayout {
                version: if settings.audio_mode == AudioExportMode::SingleMix { 1 } else { layout.version },
                groups: Vec::new(),
                streams: Vec::new(),
            },
            tracks: Vec::new(),
            graph: Vec::new(),
        };
        let master = settings.master_gain_tenths_db;
        match settings.audio_mode {
            AudioExportMode::Individual => {
                plan.layout.groups = layout
                    .groups
                    .iter()
                    .filter(|group| inputs.iter().any(|input| input.stream.group_id == group.id))
                    .cloned()
                    .collect();
                for input in &inputs {
                    plan.add_track(&input.stream.group_id, &[input], settings);
                }
            }
            AudioExportMode::Grouped => {
                for group in &layout.groups {
                    let members: Vec<_> = inputs
                        .iter()
                        .filter(|input| input.stream.group_id == group.id)
                        .collect();
                    if !members.is_empty() {
                        plan.layout.groups.push(LayoutGroup {
                            individual: false,
                            ..group.clone()
                        });
                        plan.add_track(&group.id, &members, settings);
                    }
                }
            }
            AudioExportMode::SingleMix if !inputs.is_empty() => {
                plan.layout.groups.push(mix_group());
                let members: Vec<_> = inputs.iter().collect();
                if let [input] = members.as_slice() {
                    plan.add_track("mix", &[*input], settings);
                } else {
                    let group_outputs: Vec<_> = layout
                        .groups
                        .iter()
                        .filter_map(|group| {
                            let group_inputs: Vec<_> = members
                                .iter()
                                .copied()
                                .filter(|input| input.stream.group_id == group.id)
                                .collect();
                            (!group_inputs.is_empty())
                                .then(|| plan.group_mix(&group_inputs, master))
                        })
                        .collect();
                    let mixed = mix(&mut plan.graph, &group_outputs, 0.0);
                    plan.add_mixed("mix", &members, mixed, settings);
                }
            }
            AudioExportMode::SingleMix => {}
            AudioExportMode::Streams => {
                unreachable!("stream export uses the existing track settings")
            }
        }
        Ok(plan)
    }

    fn add_track(&mut self, group_id: &str, members: &[&Input<'_>], settings: &ExportSettings) {
        if let [input] = members {
            let total = input.total(settings.master_gain_tenths_db);
            let mut filters = Vec::new();
            if total != 0 {
                filters.push(volume(total));
            }
            if total > 0 && settings.limiter {
                filters.push(LIMITER.into());
            }
            self.add_stream(group_id, members);
            self.tracks.push(OutputTrack {
                input: input.index,
                ordinal: input.ordinal,
                language: language(input.info).into(),
                channels: input.info.channels.unwrap_or(2),
                filter: (!filters.is_empty()).then(|| filters.join(",")),
                mixed: false,
            });
        } else {
            let mixed = self.group_mix(members, settings.master_gain_tenths_db);
            self.add_mixed(group_id, members, mixed, settings);
        }
    }

    fn add_stream(&mut self, group_id: &str, members: &[&Input<'_>]) {
        let sources = members.iter().flat_map(|input| input.stream.sources.iter().cloned()).collect();
        self.layout.streams.push(LayoutStream {
            audio_index: self.tracks.len() as u32,
            group_id: group_id.into(),
            sources: if group_id == "mix" { mixed_sources(sources) } else { sources },
        });
    }

    fn add_mixed(
        &mut self,
        group_id: &str,
        members: &[&Input<'_>],
        mixed: MixInput,
        settings: &ExportSettings,
    ) {
        let gain = settings.master_gain_tenths_db;
        let mut filters = Vec::new();
        if gain != 0 {
            filters.push(volume(gain));
        }
        if settings.limiter {
            filters.push(LIMITER.into());
        }
        if filters.is_empty() {
            filters.push("anull".into());
        }
        self.graph.push(format!(
            "[{}]{}[out{}]",
            mixed.label,
            filters.join(","),
            self.tracks.len()
        ));
        self.add_stream(group_id, members);
        self.tracks.push(OutputTrack {
            input: members[0].index,
            ordinal: members[0].ordinal,
            language: common_language(members.iter().map(|input| input.info)).into(),
            channels: mixed.channels,
            filter: None,
            mixed: true,
        });
    }

    fn group_mix(&mut self, members: &[&Input<'_>], master: i16) -> MixInput {
        let group_gain = members[0].group_gain;
        let labels: Vec<_> = members
            .iter()
            .map(|input| {
                let label = format!("0:a:{}", input.ordinal);
                // Adjust the source stage for saturation while keeping group and master gain applied once.
                MixInput::new(
                    self.apply_gain(label, input.total(master) - group_gain - master),
                    input.info,
                )
            })
            .collect();
        let mut mixed = mix(&mut self.graph, &labels, 0.0);
        mixed.label = self.apply_gain(mixed.label, group_gain);
        mixed
    }

    fn apply_gain(&mut self, label: String, gain: i16) -> String {
        if gain == 0 {
            return label;
        }
        let output = format!("layout{}", self.graph.len());
        self.graph
            .push(format!("[{label}]{}[{output}]", volume(gain)));
        output
    }

    pub fn processed(&self) -> bool {
        self.tracks
            .iter()
            .any(|track| track.mixed || track.filter.is_some())
    }

    pub fn languages(&self) -> impl Iterator<Item = &str> {
        self.tracks.iter().map(|track| track.language.as_str())
    }

    pub fn map(&self, command: &mut Command) {
        if !self.graph.is_empty() {
            command.arg("-filter_complex").arg(self.graph.join(";"));
        }
        for (position, track) in self.tracks.iter().enumerate() {
            let mapping = if track.mixed {
                format!("[out{position}]")
            } else {
                format!("0:a:{}", track.ordinal)
            };
            command.args(["-map", &mapping]);
        }
    }

    pub fn codecs(
        &self,
        command: &mut Command,
        reencode: bool,
        codec: impl Fn(u32) -> &'static str,
    ) {
        command.args(["-c:a", "copy"]);
        for (position, track) in self.tracks.iter().enumerate() {
            if reencode || track.mixed || track.filter.is_some() {
                map_audio_codec(command, position, codec(track.input), track.channels);
            }
            if let Some(filter) = &track.filter {
                command.arg(format!("-filter:a:{position}")).arg(filter);
            }
        }
    }
}

#[derive(Clone)]
struct MixInput {
    label: String,
    rate: u32,
    channels: u32,
    layout: String,
}

impl MixInput {
    fn new(label: String, stream: &StreamInfo) -> Self {
        let channels = stream.channels.unwrap_or(2);
        let layout = stream
            .channel_layout
            .as_deref()
            .filter(|value| {
                !value.is_empty()
                    && value
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b".()+_".contains(&byte))
            })
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{channels}c"));
        Self {
            label,
            rate: stream
                .sample_rate
                .as_deref()
                .and_then(|value| value.parse().ok())
                .filter(|&rate| rate != 0)
                .unwrap_or(48_000),
            channels,
            layout,
        }
    }
}

fn mix(graph: &mut Vec<String>, inputs: &[MixInput], start: f64) -> MixInput {
    if let [input] = inputs {
        return input.clone();
    }
    let widest = inputs
        .iter()
        .max_by_key(|input| (input.channels, input.layout.as_str()))
        .expect("mix has inputs");
    let rate = inputs
        .iter()
        .map(|input| input.rate)
        .max()
        .expect("mix has inputs");
    let first_pts = (start * f64::from(rate)).round() as i64;
    let mut labels = String::new();
    for input in inputs {
        let label = format!("layout{}", graph.len());
        let pan = if input.channels == 1 && widest.channels == 2 {
            "pan=stereo|FL=c0|FR=c0,"
        } else {
            ""
        };
        graph.push(format!(
            "[{}]{pan}aresample={rate}:async=1:first_pts={first_pts},aformat=sample_fmts=fltp:sample_rates={rate}:channel_layouts={}[{label}]",
            input.label, widest.layout
        ));
        labels.push_str(&format!("[{label}]"));
    }
    let label = format!("layout{}", graph.len());
    graph.push(format!(
        "{labels}amix=inputs={}:normalize=0:duration=longest[{label}]",
        inputs.len()
    ));
    MixInput {
        label,
        rate,
        ..widest.clone()
    }
}

impl MediaService {
    /// Mix the verified stems of a committed capture. Each input stream index occurs at most once; audio streams
    /// that no bus lists (excluded applications) are left out of the clip. Empty buses are encoded as silence and
    /// single-stem buses keep their original packets (stream copy). Video is always copied.
    pub fn mix_recording_categories(
        &self,
        source: &Path,
        info: &ClipInfo,
        layout: &AudioLayout,
        inputs: &[Vec<u32>],
        bitrate_kbps: u32,
        cancel: &CancellationToken,
    ) -> Result<(), MediaError> {
        self.mix_recording_categories_with_progress(source, info, layout, inputs, bitrate_kbps, cancel, &mut |_| {})
    }

    /// Like [`Self::mix_recording_categories`], reporting the written fraction (0..0.99) while FFmpeg runs.
    #[allow(clippy::too_many_arguments)]
    pub fn mix_recording_categories_with_progress(
        &self,
        source: &Path,
        info: &ClipInfo,
        layout: &AudioLayout,
        inputs: &[Vec<u32>],
        bitrate_kbps: u32,
        cancel: &CancellationToken,
        progress: &mut dyn FnMut(f64),
    ) -> Result<(), MediaError> {
        let timing_error = MediaError::InvalidSource("Could not verify recording A/V timing");
        let (source, format) = self.resolve(source)?;
        let original = fs::metadata(&source)?;
        let audio: Vec<_> = info
            .streams
            .iter()
            .filter(|stream| stream.kind == StreamKind::Audio)
            .collect();
        let mut assigned: Vec<_> = inputs.iter().flatten().copied().collect();
        assigned.sort_unstable();
        let unique = assigned.windows(2).all(|pair| pair[0] != pair[1]);
        if !unique
            || assigned.iter().any(|index| !audio.iter().any(|track| track.index == *index))
            || inputs.len() != layout.streams.len()
            || AudioLayout::from_tag(&layout.to_tag()).as_ref() != Some(layout)
        {
            return Err(MediaError::InvalidSource("Invalid recording category mix"));
        }
        if inputs.is_empty() {
            return Ok(());
        }
        let reference = *audio
            .first()
            .ok_or(MediaError::InvalidSource("No captured audio streams"))?;
        let codec = reference.codec.as_deref();
        let encoder = match codec {
            Some("aac") => "aac",
            Some("opus") => "libopus",
            _ => {
                return Err(MediaError::InvalidSource(
                    "Recording audio codec cannot be mixed",
                ))
            }
        };
        let encodes = inputs.iter().any(|members| members.len() != 1);
        if audio.iter().any(|stream| stream.codec.as_deref() != codec) || encodes && bitrate_kbps == 0 {
            return Err(MediaError::InvalidSource(
                "Inconsistent recording audio encoding",
            ));
        }
        let video = info
            .streams
            .iter()
            .find(|stream| stream.kind == StreamKind::Video && !stream.is_attached_picture())
            .ok_or(MediaError::InvalidSource("Recording has no video stream"))?;
        let (video_start, video_end) = recording_span(video).ok_or(timing_error)?;
        let timeline_start = info.start_time.min(video_start);
        // The mixed copy coexists with the original until the atomic replace: never fill the disk for it
        // (the original clip is kept with its per-application tracks and the caller tells the user).
        let parent = source.parent().expect("resolved recording has a parent");
        if crate::recovery::free_space(parent)? < original.len().saturating_add(512 << 20) {
            return Err(MediaError::InvalidSource("Not enough free space to combine the audio tracks"));
        }
        let before = self.probe_chapters(&source, format, cancel)?;
        let temporary = tempfile::Builder::new()
            .prefix(".shadowless-categories-")
            .tempfile_in(source.parent().expect("resolved recording has a parent"))?;
        let mut command = Command::new(&self.tools.ffmpeg);
        command.args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-xerror",
            "-copyts",
            "-abort_on",
            "empty_output_stream",
            "-nostats",
            "-stats_period",
            "0.25",
            "-progress",
            "pipe:1",
        ]);
        input_options(&mut command, format);
        command.arg("-i").arg(&source);
        command.args([
            "-map",
            "0",
            "-map",
            "-0:a",
            "-map_metadata",
            "0",
            "-map_chapters",
            "0",
            "-c",
            "copy",
            "-copy_unknown",
            "-avoid_negative_ts",
            "disabled",
        ]);
        for track in before
            .streams
            .iter()
            .filter(|track| before.is_chapter_track(track, format))
        {
            command.args(["-map", &format!("-0:{}", track.index)]);
        }
        if format.input == "mov" {
            command.args(["-write_tmcd", "0", "-movflags", "+faststart"]);
        } else if format.output == "matroska" {
            command.args(["-default_mode", "passthrough"]);
        }
        let mut graph = Vec::new();
        let mut expected_spans = Vec::new();
        let bitrate = format!("{bitrate_kbps}k");
        for (position, members) in inputs.iter().enumerate() {
            let stems: Vec<_> = members
                .iter()
                .map(|index| {
                    audio
                        .iter()
                        .copied()
                        .find(|track| track.index == *index)
                        .expect("verified assignment")
                })
                .collect();
            let spans = stems
                .iter()
                .map(|track| recording_span(track))
                .collect::<Option<Vec<_>>>()
                .ok_or(MediaError::InvalidSource(
                    "Could not verify recording audio timing",
                ))?;
            if let [track] = stems.as_slice() {
                command.args(["-map", &format!("0:{}", track.index)]);
                expected_spans.push(spans[0]);
            } else {
                let label = if stems.is_empty() {
                    let silence = MixInput::new(format!("silence{position}"), reference);
                    graph.push(format!("anullsrc=r={}:cl={},atrim=duration={:.9},asetpts=PTS+{video_start:.9}/TB[{}]",
                        silence.rate, silence.layout, video_end - video_start, silence.label));
                    expected_spans.push((video_start, video_end));
                    silence.label
                } else {
                    let tracks: Vec<_> = stems
                        .iter()
                        .map(|track| MixInput::new(format!("0:{}", track.index), track))
                        .collect();
                    let end = spans
                        .iter()
                        .map(|&(_, end)| end)
                        .fold(f64::NEG_INFINITY, f64::max);
                    let start = spans
                        .iter()
                        .map(|&(start, _)| start)
                        .fold(timeline_start, f64::min);
                    expected_spans.push((start, end));
                    mix(&mut graph, &tracks, start).label
                };
                command.args([
                    "-map",
                    &format!("[{label}]"),
                    &format!("-c:a:{position}"),
                    encoder,
                    &format!("-b:a:{position}"),
                    &bitrate,
                ]);
            }
            command
                .arg(format!("-disposition:a:{position}"))
                .arg(if position == 0 { "default" } else { "0" });
        }
        if !graph.is_empty() {
            command.arg("-filter_complex").arg(graph.join(";"));
        }
        audio_layout::map_layout(&mut command, format, Some(layout));
        command
            .args(["-f", format.output, "-y"])
            .arg(temporary.path());
        let length = ((video_end - video_start) * 1e6).max(1.0);
        let position = Arc::new(AtomicI64::new(0));
        let reported = Arc::clone(&position);
        let mut last = 0.0;
        // Stream copy runs near disk speed; allow an hour plus the recording's own length for slow disks.
        let timeout = Duration::from_secs(3600 + (video_end - video_start).max(0.0) as u64);
        crate::process::run(command, cancel, timeout, move |stdout| crate::process::read_progress(stdout, &reported), || {
            let fraction = (position.load(Ordering::Relaxed) as f64 / length).min(0.99);
            if fraction > last {
                last = fraction;
                progress(fraction);
            }
        })?;

        let after = self.probe_clip(temporary.path(), format, cancel)?;
        let actual_audio: Vec<_> = after
            .streams
            .iter()
            .filter(|stream| stream.kind == StreamKind::Audio)
            .collect();
        let after_video = after
            .streams
            .iter()
            .find(|stream| stream.kind == StreamKind::Video && !stream.is_attached_picture());
        let span_matches = |stream: &StreamInfo, expected: (f64, f64)| {
            recording_span(stream).is_some_and(|(start, end)| {
                (start - expected.0).abs() <= TIMING_TOLERANCE
                    && (end - expected.1).abs() <= TIMING_TOLERANCE
            })
        };
        if after.duration.abs_diff(info.duration).as_secs_f64() > TIMING_TOLERANCE
            || after.audio_layout.as_ref() != Some(layout)
            || !after_video.is_some_and(|stream| {
                stream.codec == video.codec && span_matches(stream, (video_start, video_end))
            })
            || actual_audio.len() != inputs.len()
            || actual_audio
                .into_iter()
                .zip(expected_spans)
                .any(|(stream, span)| {
                    stream.codec.as_deref() != codec || !span_matches(stream, span)
                })
            || !chapters::chapters_match(
                &self
                    .probe_chapters(temporary.path(), format, cancel)?
                    .chapters(),
                &before.chapters(),
            )
        {
            return Err(MediaError::InvalidSource(
                "Recording category mix failed verification",
            ));
        }
        temporary
            .as_file()
            .set_permissions(original.permissions())?;
        temporary.as_file().sync_all()?;
        cancel.check()?;
        let latest = fs::metadata(&source)?;
        if latest.len() != original.len() || latest.modified()? != original.modified()? {
            return Err(MediaError::InvalidSource(
                "Recording changed during category mixing",
            ));
        }
        replace_export(temporary.into_temp_path(), &source)
    }
}

fn recording_span(stream: &StreamInfo) -> Option<(f64, f64)> {
    let start: f64 = stream.start_time.as_deref()?.parse().ok()?;
    let end = if let Some(duration) = stream
        .duration
        .as_deref()
        .and_then(|duration| duration.parse::<f64>().ok())
    {
        start + duration
    } else {
        // Matroska records the last packet's end timestamp, measured from the segment origin.
        let (hours, rest) = stream.tags.duration.as_deref()?.split_once(':')?;
        let (minutes, seconds) = rest.split_once(':')?;
        hours.parse::<f64>().ok()? * 3600.0
            + minutes.parse::<f64>().ok()? * 60.0
            + seconds.parse::<f64>().ok()?
    };
    (start.is_finite() && end.is_finite() && end > start).then_some((start, end))
}

pub(crate) fn map_legacy_mix<'a>(
    command: &mut Command,
    streams: impl Iterator<Item = (usize, &'a StreamInfo)>,
    added: Option<&str>,
    settings: &ExportSettings,
    quick: bool,
) -> u32 {
    let mut graph = Vec::new();
    let inputs: Vec<_> = streams
        .enumerate()
        .map(|(position, (ordinal, stream))| {
            let mut label = format!("0:a:{ordinal}");
            if quick {
                let output = format!("cut{position}");
                graph.push(format!("[{label}]atrim=start=0[{output}]"));
                label = output;
            }
            if let Some(filter) = settings.gain_filter(position) {
                let output = format!("gain{position}");
                graph.push(format!("[{label}]{filter}[{output}]"));
                label = output;
            }
            MixInput::new(label, stream)
        })
        .chain(added.map(|label| MixInput { label: label.to_owned(), rate: 48_000, channels: 2, layout: "stereo".into() }))
        .collect();
    let mut output = mix(&mut graph, &inputs, 0.0);
    if quick || added.is_some() {
        graph.push(format!("[{}]alimiter=limit=0.95:level=false:latency=true[limited]", output.label));
        output.label = "limited".to_owned();
    }
    command
        .arg("-filter_complex")
        .arg(graph.join(";"))
        .arg("-map")
        .arg(format!("[{}]", output.label));
    output.channels
}

pub(crate) fn map_audio_codec(command: &mut Command, position: usize, codec: &str, channels: u32) {
    // Keep the per-channel bitrate consistent. FFmpeg 9.1's AAC encoder
    // can stall at 192 kb/s on mono clips with silent intervals.
    let bitrate = if channels == 1 { "96k" } else { "192k" };
    command
        .arg(format!("-c:a:{position}"))
        .arg(codec)
        .arg(format!("-b:a:{position}"))
        .arg(bitrate);
}

pub(crate) fn map_precise_audio_codec(
    command: &mut Command,
    position: usize,
    source: &StreamInfo,
) -> Result<(), MediaError> {
    let codec = match source.codec.as_deref() {
        Some("opus") => "libopus",
        Some("vorbis") => "libvorbis",
        Some("mp3") => "libmp3lame",
        Some(codec @ ("aac" | "ac3" | "eac3")) => codec,
        Some(codec @ ("alac" | "flac" | "pcm_s16le" | "pcm_s24le" | "pcm_s32le" | "pcm_f32le")) => {
            command.arg(format!("-c:a:{position}")).arg(codec);
            return Ok(());
        }
        _ => return Err(MediaError::Invalid("Precise trim cannot preserve this audio codec")),
    };
    map_audio_codec(command, position, codec, source.channels.unwrap_or(2));
    Ok(())
}

pub(crate) fn language(stream: &StreamInfo) -> &str {
    stream
        .tags
        .language
        .as_deref()
        .filter(|value| value.len() == 3 && value.bytes().all(|byte| byte.is_ascii_lowercase()))
        .unwrap_or("und")
}

pub(crate) fn common_language<'a>(mut streams: impl Iterator<Item = &'a StreamInfo>) -> &'a str {
    let first = streams.next().map_or("und", language);
    if streams.all(|stream| language(stream) == first) {
        first
    } else {
        "und"
    }
}

pub(crate) fn map_audio_metadata(
    command: &mut Command,
    position: usize,
    title: Option<&str>,
    language: &str,
) {
    let selector = format!("-metadata:s:a:{position}");
    if let Some(title) = title {
        command.args([
            &selector,
            &format!("title={title}"),
            &selector,
            &format!("handler_name={title}"),
        ]);
    }
    command
        .args([
            &selector,
            &format!("language={language}"),
            &format!("-disposition:a:{position}"),
        ])
        .arg(if position == 0 {
            "+default"
        } else {
            "-default"
        });
}

pub(crate) fn select_layout(
    layout: &AudioLayout,
    audio: &[u32],
    selected: &[u32],
    merge: bool,
) -> AudioLayout {
    let mut streams: Vec<_> = selected
        .iter()
        .enumerate()
        .map(|(ordinal, index)| {
            let original = audio
                .iter()
                .position(|i| i == index)
                .expect("validated selection");
            LayoutStream {
                audio_index: ordinal as u32,
                ..layout.streams[original].clone()
            }
        })
        .collect();
    let groups = if merge {
        streams = vec![LayoutStream {
            audio_index: 0,
            group_id: "mix".into(),
            sources: mixed_sources(streams
                .into_iter()
                .flat_map(|stream| stream.sources)
                .collect()),
        }];
        vec![mix_group()]
    } else {
        layout
            .groups
            .iter()
            .filter(|group| streams.iter().any(|stream| stream.group_id == group.id))
            .cloned()
            .collect()
    };
    AudioLayout {
        version: if merge { 1 } else { layout.version },
        groups,
        streams,
    }
}

fn mixed_sources(mut sources: Vec<String>) -> Vec<String> {
    if sources.is_empty() {
        sources.push(crate::audio_layout::ANONYMOUS_MIX.into());
    }
    sources
}

fn mix_group() -> LayoutGroup {
    LayoutGroup {
        id: "mix".into(),
        name: "Mix".into(),
        individual: false,
    }
}

fn gain(entries: &[(String, i16)], key: &str) -> i16 {
    entries
        .iter()
        .find_map(|(id, gain)| (id == key).then_some(*gain))
        .unwrap_or(0)
}

fn volume(tenths: i16) -> String {
    format!("volume={:.1}dB", f64::from(tenths) / 10.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_category_buses_survive_export_and_an_empty_mix_gets_a_valid_source() {
        let groups = ["Game", "Chat"].into_iter().map(|title| LayoutGroup::recording_category(title).unwrap())
            .collect::<Vec<_>>();
        let layout = AudioLayout {
            version: AudioLayout::RECORDING_CATEGORIES_VERSION,
            streams: groups.iter().enumerate().map(|(index, group)| LayoutStream {
                audio_index: index as u32, group_id: group.id.clone(), sources: Vec::new(),
            }).collect(),
            groups,
        };
        let streams = [1, 2].map(|index| serde_json::from_value(serde_json::json!({
            "index": index, "codec_type": "audio", "channels": 2,
        })).unwrap());
        for mode in [AudioExportMode::Individual, AudioExportMode::Grouped] {
            let settings = ExportSettings { audio_mode: mode, ..Default::default() };
            let plan = AudioExport::plan(&layout, &[1, 2], &[1, 2], &settings, &streams).unwrap();
            assert_eq!(plan.tracks.len(), 2);
            assert_eq!(plan.layout, layout);
            let muted = ExportSettings { muted_groups: vec![layout.groups[0].id.clone()], ..settings };
            let plan = AudioExport::plan(&layout, &[1, 2], &[1, 2], &muted, &streams).unwrap();
            assert_eq!(plan.tracks.len(), 1);
        }
        let settings = ExportSettings { audio_mode: AudioExportMode::SingleMix, ..Default::default() };
        for mixed in [
            AudioExport::plan(&layout, &[1, 2], &[1, 2], &settings, &streams).unwrap().layout,
            select_layout(&layout, &[1, 2], &[1, 2], true),
        ] {
            assert_eq!(mixed.streams[0].sources, [crate::audio_layout::ANONYMOUS_MIX]);
            assert_eq!(AudioLayout::from_tag(&mixed.to_tag()), Some(mixed));
        }
    }
}
