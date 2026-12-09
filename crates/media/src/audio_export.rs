use std::process::Command;

use crate::{
    AudioExportMode, AudioLayout, ExportSettings, LayoutGroup, LayoutStream, MediaError, StreamInfo,
};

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
                if muted == stream.sources.len() {
                    return None;
                }
                if muted != 0 {
                    return Some(Err(MediaError::Invalid(
                        "Mute all sources in an already mixed track to mute that track",
                    )));
                }
                let source_gain = gain(&settings.source_gain_tenths_db, &stream.sources[0]);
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
                version: 1,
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
                    let mixed = mix(&mut plan.graph, &group_outputs);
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
        self.layout.streams.push(LayoutStream {
            audio_index: self.tracks.len() as u32,
            group_id: group_id.into(),
            sources: members
                .iter()
                .flat_map(|input| input.stream.sources.iter().cloned())
                .collect(),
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
        let mut mixed = mix(&mut self.graph, &labels);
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

fn mix(graph: &mut Vec<String>, inputs: &[MixInput]) -> MixInput {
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
    let mut labels = String::new();
    for input in inputs {
        let label = format!("layout{}", graph.len());
        let pan = if input.channels == 1 && widest.channels == 2 {
            "pan=stereo|FL=c0|FR=c0,"
        } else {
            ""
        };
        graph.push(format!(
            "[{}]{pan}aresample={rate}:async=1:first_pts=0,aformat=sample_fmts=fltp:sample_rates={rate}:channel_layouts={}[{label}]",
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

pub(crate) fn map_legacy_mix<'a>(
    command: &mut Command,
    streams: impl Iterator<Item = (usize, &'a StreamInfo)>,
    settings: &ExportSettings,
) -> u32 {
    let mut graph = Vec::new();
    let inputs: Vec<_> = streams
        .enumerate()
        .map(|(position, (ordinal, stream))| {
            let mut label = format!("0:a:{ordinal}");
            if let Some(filter) = settings.gain_filter(position) {
                let output = format!("gain{position}");
                graph.push(format!("[{label}]{filter}[{output}]"));
                label = output;
            }
            MixInput::new(label, stream)
        })
        .collect();
    let output = mix(&mut graph, &inputs);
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
            sources: streams
                .into_iter()
                .flat_map(|stream| stream.sources)
                .collect(),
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
        version: 1,
        groups,
        streams,
    }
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
