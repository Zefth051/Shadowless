//! Recording-time audio routing embedded as one container tag.
use std::collections::HashSet;
use std::path::Path;
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::{
    input_options, replace_export, CancellationToken, Format, MediaError, MediaService, ToolPaths,
};

pub(crate) const TAG: &str = "shadowless_audio_layout";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct AudioLayout {
    pub version: u8,
    pub groups: Vec<LayoutGroup>,
    pub streams: Vec<LayoutStream>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct LayoutGroup {
    pub id: String,
    pub name: String,
    pub individual: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct LayoutStream {
    /// Ordinal among audio streams, independent of FFmpeg's absolute stream index.
    pub audio_index: u32,
    pub group_id: String,
    pub sources: Vec<String>,
}

impl AudioLayout {
    pub fn to_tag(&self) -> String {
        let groups = self.groups.iter().map(|group| {
            format!(
                "G:{},{},{}",
                escape(&group.id),
                escape(&group.name),
                if group.individual { 'i' } else { 'c' }
            )
        });
        let streams = self.streams.iter().map(|stream| {
            let sources = stream
                .sources
                .iter()
                .map(|source| escape(source))
                .collect::<Vec<_>>()
                .join("+");
            format!(
                "S:{},{},{}",
                stream.audio_index,
                escape(&stream.group_id),
                sources
            )
        });
        let records = groups.chain(streams).collect::<Vec<_>>().join(";");
        format!("v{};{records};E:{}", self.version, records.len())
    }

    pub fn from_tag(tag: &str) -> Option<Self> {
        // A complete-looking final source in an older tag could be the prefix
        // of a shared stream. Require the writer's end record and byte count.
        let (records, length) = tag.strip_prefix("v1;")?.rsplit_once(";E:")?;
        if length.parse::<usize>().ok()? != records.len() {
            return None;
        }
        let mut layout = Self {
            version: 1,
            groups: Vec::new(),
            streams: Vec::new(),
        };
        if !records.is_empty() {
            for record in records.split(';') {
                if !layout.read_record(record) {
                    return None;
                }
            }
        }
        let mut sources = HashSet::new();
        if layout
            .streams
            .iter()
            .flat_map(|stream| &stream.sources)
            .any(|source| !sources.insert(source.to_ascii_lowercase()))
            || layout.groups.iter().any(|group| {
                let mut streams = layout
                    .streams
                    .iter()
                    .filter(|stream| stream.group_id == group.id);
                match streams.next() {
                    None => true,
                    Some(first) if group.individual => {
                        first.sources.len() != 1 || streams.any(|stream| stream.sources.len() != 1)
                    }
                    Some(_) => streams.next().is_some(),
                }
            })
            || layout.to_tag() != tag
        {
            return None;
        }
        Some(layout)
    }

    fn read_record(&mut self, record: &str) -> bool {
        let Some((kind, fields)) = record.split_once(':') else {
            return false;
        };
        let [a, b, c] = fields.split(',').collect::<Vec<_>>()[..] else {
            return false;
        };
        match kind {
            "G" => {
                let (Some(id), Some(name)) = (unescape(a), unescape(b)) else {
                    return false;
                };
                if id.is_empty()
                    || !id.bytes().all(|byte| {
                        byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-_".contains(&byte)
                    })
                    || name.trim().is_empty()
                    || name.chars().any(char::is_control)
                    || !matches!(c, "i" | "c")
                    || self.groups.iter().any(|group| group.id == id)
                {
                    return false;
                }
                self.groups.push(LayoutGroup {
                    id,
                    name,
                    individual: c == "i",
                });
            }
            "S" => {
                let (Ok(audio_index), Some(group_id), Some(sources)) = (
                    a.parse(),
                    unescape(b),
                    c.split('+').map(unescape).collect::<Option<Vec<_>>>(),
                ) else {
                    return false;
                };
                if audio_index as usize != self.streams.len()
                    || !self.groups.iter().any(|group| group.id == group_id)
                    || !sources.iter().all(|source| source_title(source).is_some())
                {
                    return false;
                }
                self.streams.push(LayoutStream {
                    audio_index,
                    group_id,
                    sources,
                });
            }
            _ => return false,
        }
        true
    }

    pub(crate) fn group(&self, stream: &LayoutStream) -> &LayoutGroup {
        self.groups
            .iter()
            .find(|group| group.id == stream.group_id)
            .expect("validated layout group")
    }

    pub(crate) fn title<'a>(&'a self, stream: &'a LayoutStream) -> &'a str {
        let group = self.group(stream);
        if group.individual && stream.sources.len() == 1 {
            return source_title(&stream.sources[0]).expect("validated layout source");
        }
        &group.name
    }
}

fn source_title(source: &str) -> Option<&str> {
    match source {
        "mic" => Some("Microphone"),
        "system" => Some("PC"),
        key => key
            .strip_prefix("app:")
            .filter(|name| !name.trim().is_empty() && !name.chars().any(char::is_control)),
    }
}

// Same safe alphabet as contracts::group_wire. Media has no capture-contract dependency.
fn escape(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"._-:@".contains(&byte) {
            out.push(char::from(byte));
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn unescape(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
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
    String::from_utf8(out)
        .ok()
        .filter(|text| !text.contains('\0'))
}

pub(crate) fn map_layout(command: &mut Command, format: Format, layout: Option<&AudioLayout>) {
    command.args([
        "-metadata",
        &format!(
            "{TAG}={}",
            layout.map_or_else(String::new, AudioLayout::to_tag)
        ),
    ]);
    if let Some(layout) = layout {
        if format.input == "mov" {
            command.args(["-movflags", "+use_metadata_tags"]);
        }
        for stream in &layout.streams {
            let selector = format!("-metadata:s:a:{}", stream.audio_index);
            let title = layout.title(stream);
            command.args([
                &selector,
                &format!("title={title}"),
                &selector,
                &format!("handler_name={title}"),
            ]);
        }
    }
}

/// Embed the routing of a finalized recording with the default media tools.
pub fn write_audio_layout(path: &Path, layout: &AudioLayout) -> Result<(), MediaError> {
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .ok_or(MediaError::InvalidSource("Invalid recording name"))?;
    MediaService::new(parent, ToolPaths::default())?.write_audio_layout(
        Path::new(name),
        layout,
        &CancellationToken::new(),
    )
}

impl MediaService {
    /// Remux in the same directory and replace only after verifying the new file.
    /// A recording with a different number of audio streams is left alone.
    pub fn write_audio_layout(
        &self,
        source: &Path,
        layout: &AudioLayout,
        cancel: &CancellationToken,
    ) -> Result<(), MediaError> {
        let (source, format) = self.resolve(source)?;
        let original = std::fs::metadata(&source)?;
        if AudioLayout::from_tag(&layout.to_tag()).as_ref() != Some(layout) {
            return Err(MediaError::InvalidSource("Invalid recording audio layout"));
        }
        let before = self.probe_chapters(&source, format, cancel)?;
        if before.audio_count() != layout.streams.len() {
            return Ok(());
        }
        if before.audio_layout_matches(format, layout) {
            return Ok(());
        }
        let parent = source.parent().expect("resolved recording has a parent");
        let temporary = tempfile::Builder::new()
            .prefix(".shadowless-layout-")
            .tempfile_in(parent)?;
        let mut command = Command::new(&self.tools.ffmpeg);
        command.args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-xerror",
            "-copyts",
        ]);
        input_options(&mut command, format);
        command.arg("-i").arg(&source);
        command.args([
            "-map",
            "0",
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
        if format.input == "mov" {
            command.args(["-write_tmcd", "0", "-movflags", "+faststart"]);
        } else if format.output == "matroska" {
            command.args(["-default_mode", "passthrough"]);
        }
        for track in before
            .streams
            .iter()
            .filter(|track| before.is_chapter_track(track, format))
        {
            command.args(["-map", &format!("-0:{}", track.index)]);
        }
        before.map_mp4_track_titles(&mut command, format);
        map_layout(&mut command, format, Some(layout));
        command
            .args(["-f", format.output, "-y"])
            .arg(temporary.path());
        crate::chapters::run_to_file(command, cancel)?;
        let after = self.probe_chapters(temporary.path(), format, cancel)?;
        if !before.preserves_layout_remux(&after, format)?
            || !after.audio_layout_matches(format, layout)
        {
            return Err(MediaError::InvalidSource(
                "Audio layout remux failed verification",
            ));
        }
        temporary
            .as_file()
            .set_permissions(original.permissions())?;
        temporary.as_file().sync_all()?;
        cancel.check()?;
        let latest = std::fs::metadata(&source)?;
        if latest.len() != original.len() || latest.modified()? != original.modified()? {
            return Err(MediaError::InvalidSource(
                "Recording changed during audio layout embedding",
            ));
        }
        replace_export(temporary.into_temp_path(), &source)
    }
}
