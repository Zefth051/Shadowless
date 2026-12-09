use super::{
    input_options, markers, process, CancellationToken, Format, Marker, MediaError, MediaService,
    ToolPaths,
};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const GAP: &str = "Shadowless chapter padding";
const PADDING_TAG: &str = "shadowless_chapter_padding";
const REMUX_MARGIN: u64 = 64 * 1024 * 1024;
const TIME_TOLERANCE: f64 = 0.0011;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Chapter {
    pub start: f64,
    pub end: f64,
    pub title: String,
}

#[derive(Deserialize)]
pub(crate) struct ChapterProbe {
    #[serde(default)]
    pub streams: Vec<Track>,
    #[serde(default)]
    chapters: Vec<ProbeChapter>,
    format: ProbeFormat,
    #[serde(skip)]
    chapter_track_ids: Vec<u32>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Track {
    pub index: u32,
    id: Option<String>,
    codec_name: Option<String>,
    codec_type: String,
    codec_tag_string: String,
    duration: Option<String>,
    #[serde(default)]
    tags: BTreeMap<String, String>,
    #[serde(default)]
    disposition: BTreeMap<String, u8>,
}

#[derive(Deserialize)]
struct ProbeFormat {
    duration: Option<String>,
    start_time: Option<String>,
    #[serde(default)]
    tags: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct ProbeChapter {
    start_time: String,
    end_time: String,
    #[serde(default)]
    tags: ChapterTags,
}

#[derive(Default, Deserialize)]
struct ChapterTags {
    #[serde(default, alias = "TITLE")]
    title: String,
}

impl ChapterProbe {
    pub(crate) fn duration(&self) -> Result<f64, MediaError> {
        number(self.format.duration.as_deref())
            .filter(|n| *n > 0.0)
            .ok_or(MediaError::MissingDuration)
    }

    pub(crate) fn chapters(&self) -> Vec<Chapter> {
        let padding: std::collections::HashSet<usize> = self
            .format
            .tags
            .get(PADDING_TAG)
            .into_iter()
            .flat_map(|indices| indices.split(','))
            .filter_map(|index| index.parse().ok())
            .collect();
        self.raw_chapters()
            .enumerate()
            .filter(|(i, c)| c.title != GAP || !padding.contains(i))
            .map(|(_, c)| c)
            .collect()
    }

    fn raw_chapters(&self) -> impl Iterator<Item = Chapter> + '_ {
        self.chapters.iter().filter_map(|c| {
            let start = number(Some(&c.start_time))?;
            let end = number(Some(&c.end_time))?;
            // MOV chapter time is relative to the movie's time origin. Matroska
            // ChapterTimeStart is relative to the segment, even with delayed streams.
            (end >= start && start >= 0.0).then(|| Chapter {
                start,
                end,
                title: c.tags.title.clone(),
            })
        })
    }

    pub(crate) fn is_chapter_track(&self, track: &Track, format: Format) -> bool {
        format.input == "mov"
            && track
                .id
                .as_deref()
                .and_then(|id| u32::from_str_radix(id.strip_prefix("0x")?, 16).ok())
                .is_some_and(|id| self.chapter_track_ids.contains(&id))
    }

    fn media_tracks(&self, format: Format) -> impl Iterator<Item = &Track> + Clone {
        self.streams
            .iter()
            .filter(move |track| !self.is_chapter_track(track, format))
    }

    pub(crate) fn map_mp4_track_titles(&self, command: &mut Command, format: Format) {
        if format.input == "mov" {
            for (index, track) in self.media_tracks(format).enumerate() {
                // MOV can read its track title back as "name", but FFmpeg's muxer takes "title".
                if let Some(name) = track.tags.get("name") {
                    command.args([&format!("-metadata:s:{index}"), &format!("title={name}")]);
                }
            }
        }
    }

    fn preserves_media(&self, after: &Self, format: Format) -> bool {
        let before = self.media_tracks(format);
        let after_tracks = after.media_tracks(format);
        before.clone().count() == after_tracks.clone().count()
            && before.zip(after_tracks).all(|(a, b)| {
                a.codec_type == b.codec_type
                    && a.codec_name == b.codec_name
                    && a.disposition == b.disposition
                    && keeps_tags(&a.tags, &b.tags)
            })
            && keeps_tags(&self.format.tags, &after.format.tags)
    }

    pub(crate) fn audio_count(&self) -> usize {
        self.streams.iter().filter(|track| track.codec_type == "audio").count()
    }

    pub(crate) fn audio_layout_matches(&self, format: Format, layout: &crate::AudioLayout) -> bool {
        let tag = layout.to_tag();
        self.format.tags.iter().any(|(key, value)| key.eq_ignore_ascii_case(crate::audio_layout::TAG) && value == &tag)
            && self.streams.iter().filter(|track| track.codec_type == "audio")
                .zip(&layout.streams).all(|(track, stream)| {
                    let title = layout.title(stream);
                    let has = |key| track.tags.iter().any(|(k, value)| k.eq_ignore_ascii_case(key) && value == title);
                    has("handler_name") && (format.input == "mov" || has("title"))
                })
    }

    pub(crate) fn preserves_layout_remux(&self, after: &Self, format: Format) -> Result<bool, MediaError> {
        let before_tracks = self.media_tracks(format);
        let after_tracks = after.media_tracks(format);
        let same_time = |a: Option<&str>, b: Option<&str>| match (number(a), number(b)) {
            (Some(a), Some(b)) => (a - b).abs() <= TIME_TOLERANCE,
            (None, None) => true,
            _ => false,
        };
        Ok((self.duration()? - after.duration()?).abs() <= TIME_TOLERANCE
            && same_time(self.format.start_time.as_deref(), after.format.start_time.as_deref())
            && chapters_match(&after.chapters(), &self.chapters())
            && chapters_match(
                &after.raw_chapters().collect::<Vec<_>>(),
                &self.raw_chapters().collect::<Vec<_>>(),
            )
            && before_tracks.clone().count() == after_tracks.clone().count()
            && before_tracks.zip(after_tracks).all(|(a, b)| {
                a.codec_type == b.codec_type
                    && a.codec_name == b.codec_name
                    && a.disposition == b.disposition
                    && same_time(a.duration.as_deref(), b.duration.as_deref())
            }))
    }
}

fn keeps_tags(before: &BTreeMap<String, String>, after: &BTreeMap<String, String>) -> bool {
    before.iter().all(|(key, value)| {
        // Container and per-track statistics reflect the newly written mux.
        matches!(
            key.to_ascii_lowercase().as_str(),
            "encoder"
                | "duration"
                | "major_brand"
                | "minor_version"
                | "compatible_brands"
                | PADDING_TAG
        ) || after
            .iter()
            .any(|(new_key, new_value)| key.eq_ignore_ascii_case(new_key) && value == new_value)
    })
}

fn number(text: Option<&str>) -> Option<f64> {
    text?.parse::<f64>().ok().filter(|n| n.is_finite())
}

pub fn embed_chapters(path: &Path, markers: &[Marker]) -> Result<(), MediaError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let service = MediaService::new(parent, ToolPaths::default())?;
    let name = path
        .file_name()
        .ok_or(MediaError::InvalidSource("Expected a recording file"))?;
    service.embed_chapters(Path::new(name), markers, &CancellationToken::new())
}

impl MediaService {
    pub fn chapters(
        &self,
        source: &Path,
        cancel: &CancellationToken,
    ) -> Result<Vec<Marker>, MediaError> {
        let (source, format) = self.resolve(source)?;
        Ok(self
            .probe_chapters(&source, format, cancel)?
            .chapters()
            .into_iter()
            .map(|c| Marker {
                t: c.start,
                label: c.title,
            })
            .collect())
    }

    pub(crate) fn probe_chapters(
        &self,
        source: &Path,
        format: Format,
        cancel: &CancellationToken,
    ) -> Result<ChapterProbe, MediaError> {
        let mut command = Command::new(&self.tools.ffprobe);
        command.args([
            "-v", "error", "-show_chapters", "-show_streams", "-show_format", "-show_entries",
            "format=duration,start_time:stream=index,id,codec_name,codec_type,codec_tag_string,duration:format_tags:stream_tags:stream_disposition:chapter=start_time,end_time:chapter_tags=title",
            "-of", "json",
        ]);
        input_options(&mut command, format);
        command.arg("-i").arg(source);
        let bytes = process::run(
            command,
            cancel,
            Duration::from_secs(15),
            |stdout| process::read_probe_bounded(stdout, 64 * 1024 * 1024),
            || {},
        )?;
        let mut probe: ChapterProbe =
            serde_json::from_slice(&bytes).map_err(MediaError::InvalidProbe)?;
        if format.input == "mov"
            && probe
                .streams
                .iter()
                .any(|track| track.codec_tag_string == "text")
        {
            probe.chapter_track_ids = chapter_track_ids(source)?;
        }
        Ok(probe)
    }

    /// Embed the journal's records in a completed recording. Repeating this call with the
    /// same journal is a no-op. Keep the journal until this call has succeeded.
    pub fn embed_chapters(
        &self,
        source: &Path,
        markers: &[Marker],
        cancel: &CancellationToken,
    ) -> Result<(), MediaError> {
        self.apply_chapters(source, markers, cancel, false)
    }

    /// Recover a journal without overwriting an unrelated chapter set.
    pub fn recover_chapters(
        &self,
        source: &Path,
        markers: &[Marker],
        cancel: &CancellationToken,
    ) -> Result<(), MediaError> {
        self.apply_chapters(source, markers, cancel, true)
    }

    fn apply_chapters(
        &self,
        source: &Path,
        markers: &[Marker],
        cancel: &CancellationToken,
        recovering: bool,
    ) -> Result<(), MediaError> {
        if markers.is_empty() {
            return Ok(());
        }
        if !markers.iter().all(markers::valid) {
            return Err(MediaError::InvalidSource(
                "Invalid marker timestamp or label",
            ));
        }
        let (source, format) = self.resolve(source)?;
        let original = fs::metadata(&source)?;
        let before = self.probe_chapters(&source, format, cancel)?;
        let duration = before.duration()?;
        let rows = journal_chapters(markers, duration, format)?;
        let existing = before.chapters();
        if chapters_match(&existing, &rows) {
            return Ok(());
        }
        if recovering && !existing.is_empty() {
            return Err(MediaError::InvalidSource(
                "Recording already has chapters that differ from its journal",
            ));
        }

        let parent = source.parent().expect("resolved file with parent");
        let candidate = tempfile::Builder::new()
            .prefix(".shadowless-chapters-")
            .tempfile_in(parent)?;
        let edited =
            format.output == "matroska" && edit_matroska(&source, &candidate, &rows, cancel)?;
        if !edited {
            if available_space(parent)? < original.len().saturating_add(REMUX_MARGIN) {
                return Err(io::Error::other(
                    "Chapter remux needs free disk space for the recording plus 64 MiB",
                )
                .into());
            }
            let metadata = metadata_file(&rows, format, || tempfile::NamedTempFile::new_in(parent))?.expect("nonempty chapters");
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
            chapter_input(&mut command, Some(&metadata));
            command.args([
                "-map",
                "0",
                "-map_metadata",
                "0",
                "-c",
                "copy",
                "-copy_unknown",
                "-avoid_negative_ts",
                "disabled",
            ]);
            if format.input == "mov" {
                command.args(["-movflags", "+use_metadata_tags", "-write_tmcd", "0"]);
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
            chapter_map(&mut command, Some(&metadata), format);
            command
                .args(["-f", format.output, "-y"])
                .arg(candidate.path());
            run_to_file(command, cancel)?;
        }
        let after = self.probe_chapters(candidate.path(), format, cancel)?;
        let before_start = number(before.format.start_time.as_deref()).unwrap_or(0.0);
        let after_start = number(after.format.start_time.as_deref()).unwrap_or(0.0);
        // Matroska uses a millisecond packet time base. Permit one tick of rounding.
        if (duration - after.duration()?).abs() > TIME_TOLERANCE
            || (before_start - after_start).abs() > TIME_TOLERANCE
            || !before.preserves_media(&after, format)
            || !chapters_match(&after.chapters(), &rows)
        {
            return Err(io::Error::other(
                "Chapter output changed the media or failed chapter verification",
            )
            .into());
        }
        candidate
            .as_file()
            .set_permissions(original.permissions())?;
        candidate.as_file().sync_all()?;
        cancel.check()?;
        let latest = fs::metadata(&source)?;
        if latest.len() != original.len() || latest.modified()? != original.modified()? {
            return Err(io::Error::other("Recording changed during chapter embedding").into());
        }
        crate::replace_export(candidate.into_temp_path(), &source)?;
        #[cfg(unix)]
        if let Err(err) = File::open(parent).and_then(|dir| dir.sync_all()) {
            // The replacement has already committed. Report only a durability diagnostic.
            eprintln!("Shadowless: could not sync the chapter output directory: {err}");
        }
        Ok(())
    }
}

pub(crate) fn journal_chapters(
    markers: &[Marker],
    duration: f64,
    format: Format,
) -> Result<Vec<Chapter>, MediaError> {
    let mut rows: Vec<_> = markers
        .iter()
        .enumerate()
        .map(|(i, row)| Chapter {
            start: ms(row.t).min(ms(duration)),
            end: ms(duration),
            title: if row.label.is_empty() {
                format!("Marker {}", i + 1)
            } else {
                row.label.replace('\0', "�")
            },
        })
        .collect();
    rows.sort_by(|a, b| a.start.total_cmp(&b.start));
    if format.input == "mov" {
        // QuickTime requires one positive-length sample per chapter. Keep
        // nearby markers distinct even when the millisecond grid collides.
        let duration_ms = (duration * 1000.0).floor() as u64;
        if duration_ms < rows.len() as u64 {
            return Err(MediaError::InvalidSource(
                "Recording is too short for all chapters",
            ));
        }
        let mut last = duration_ms;
        for (index, row) in rows.iter_mut().enumerate().rev() {
            let start = ((row.start * 1000.0).round() as u64).clamp(index as u64, last - 1);
            row.start = start as f64 / 1000.0;
            last = start;
        }
    }
    for i in 1..rows.len() {
        rows[i - 1].end = rows[i].start;
    }
    Ok(rows)
}

// MOV marks chapter tracks with a track reference. A text data stream without
// that reference may carry other metadata and must survive the remux.
fn chapter_track_ids(path: &Path) -> io::Result<Vec<u32>> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let mut ids = Vec::new();
    for movie in atoms(&mut file, 0, len, b"moov")? {
        for track in atoms(&mut file, movie.0, movie.1, b"trak")? {
            for refs in atoms(&mut file, track.0, track.1, b"tref")? {
                for chap in atoms(&mut file, refs.0, refs.1, b"chap")? {
                    if (chap.1 - chap.0) % 4 != 0 || chap.1 - chap.0 > 4096 {
                        return Err(io::Error::other(
                            "Invalid QuickTime chapter track references",
                        ));
                    }
                    file.seek(io::SeekFrom::Start(chap.0))?;
                    for _ in 0..(chap.1 - chap.0) / 4 {
                        let mut id = [0; 4];
                        file.read_exact(&mut id)?;
                        ids.push(u32::from_be_bytes(id));
                    }
                }
            }
        }
    }
    Ok(ids)
}

fn atoms(file: &mut File, mut start: u64, end: u64, name: &[u8; 4]) -> io::Result<Vec<(u64, u64)>> {
    let mut found = Vec::new();
    while end.saturating_sub(start) >= 8 {
        file.seek(io::SeekFrom::Start(start))?;
        let mut header = [0; 8];
        file.read_exact(&mut header)?;
        let (size, header_len) = match u32::from_be_bytes(header[..4].try_into().unwrap()) {
            0 => (end - start, 8),
            1 => {
                let mut size = [0; 8];
                file.read_exact(&mut size)?;
                (u64::from_be_bytes(size), 16)
            }
            size => (u64::from(size), 8),
        };
        if size < header_len || size > end - start {
            return Err(io::Error::other("Invalid QuickTime atom size"));
        }
        if &header[4..] == name {
            found.push((start + header_len, start + size));
        }
        start += size;
    }
    Ok(found)
}

fn chapters_match(actual: &[Chapter], expected: &[Chapter]) -> bool {
    actual.len() == expected.len()
        && actual.iter().zip(expected).all(|(a, b)| {
            (a.start - b.start).abs() <= TIME_TOLERANCE
                && (a.end - b.end).abs() <= TIME_TOLERANCE
                && a.title == b.title
        })
}

fn ms(seconds: f64) -> f64 {
    (seconds * 1000.0).round() / 1000.0
}

pub(crate) struct ChapterMetadata {
    file: tempfile::NamedTempFile,
    padding: String,
}

pub(crate) fn metadata_file(
    rows: &[Chapter],
    format: Format,
    create: impl FnOnce() -> io::Result<tempfile::NamedTempFile>,
) -> io::Result<Option<ChapterMetadata>> {
    if rows.is_empty() {
        return Ok(None);
    }
    let mut file = create()?;
    writeln!(file, ";FFMETADATA1")?;
    let mut last = 0.0;
    let mut padding = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        if format.input == "mov" && ms(row.start) > ms(last) {
            // FFmpeg's QuickTime chapter track otherwise moves the first chapter
            // to zero and stretches preceding chapters across gaps.
            let slot = index + padding.len();
            padding.push(slot.to_string());
            write_chapter(&mut file, last, row.start, GAP)?;
        }
        write_chapter(&mut file, row.start, row.end, &row.title)?;
        last = row.end;
    }
    Ok(Some(ChapterMetadata {
        file,
        padding: padding.join(","),
    }))
}

fn write_chapter(file: &mut impl Write, start: f64, end: f64, title: &str) -> io::Result<()> {
    write!(
        file,
        "[CHAPTER]\nTIMEBASE=1/1000\nSTART={:.0}\nEND={:.0}\ntitle=",
        ms(start) * 1000.0,
        ms(end) * 1000.0
    )?;
    for c in title.chars() {
        if matches!(c, '\\' | '=' | ';' | '#' | '\n' | '\r') {
            write!(file, "\\")?;
        }
        write!(file, "{c}")?;
    }
    writeln!(file)
}

pub(crate) fn chapter_input(command: &mut Command, metadata: Option<&ChapterMetadata>) {
    if let Some(metadata) = metadata {
        command
            .args(["-f", "ffmetadata", "-i"])
            .arg(metadata.file.path());
    }
}

pub(crate) fn chapter_map(
    command: &mut Command,
    metadata: Option<&ChapterMetadata>,
    format: Format,
) {
    command.args(["-map_chapters", if metadata.is_some() { "1" } else { "-1" }]);
    if format.input == "mov" {
        let padding = metadata.map_or("", |meta| meta.padding.as_str());
        if !padding.is_empty() {
            command.args(["-movflags", "+use_metadata_tags"]);
        }
        command.args(["-metadata", &format!("{PADDING_TAG}={padding}")]);
    }
}

pub(crate) fn run_to_file(command: Command, cancel: &CancellationToken) -> Result<(), MediaError> {
    process::run(
        command,
        cancel,
        Duration::from_secs(3600),
        |mut stdout| io::copy(&mut stdout, &mut io::sink()).map(drop),
        || {},
    )
}

#[cfg(target_os = "linux")]
fn edit_matroska(
    source: &Path,
    candidate: &tempfile::NamedTempFile,
    rows: &[Chapter],
    cancel: &CancellationToken,
) -> Result<bool, MediaError> {
    use std::os::fd::AsRawFd;
    let tool = Path::new("mkvpropedit");
    if !std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(tool).is_file()))
    {
        return Ok(false);
    }
    let input = File::open(source)?;
    // FICLONE gives mkvpropedit an independent inode without copying media payload.
    const FICLONE: libc::c_ulong = 0x4004_9409;
    if unsafe { libc::ioctl(candidate.as_file().as_raw_fd(), FICLONE, input.as_raw_fd()) } != 0 {
        return Ok(false);
    }
    let mut xml = tempfile::NamedTempFile::new_in(candidate.path().parent().unwrap())?;
    writeln!(
        xml,
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Chapters><EditionEntry>"
    )?;
    for row in rows {
        let title = row
            .title
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        writeln!(xml, "<ChapterAtom><ChapterTimeStart>{}</ChapterTimeStart><ChapterTimeEnd>{}</ChapterTimeEnd><ChapterDisplay><ChapterString>{title}</ChapterString><ChapterLanguage>und</ChapterLanguage></ChapterDisplay></ChapterAtom>",
            mkv_time(row.start), mkv_time(row.end))?;
    }
    writeln!(xml, "</EditionEntry></Chapters>")?;
    let mut command = Command::new(tool);
    command
        .arg(candidate.path())
        .arg("--chapters")
        .arg(xml.path());
    run_to_file(command, cancel)?;
    Ok(true)
}

#[cfg(target_os = "linux")]
fn mkv_time(seconds: f64) -> String {
    let total = (seconds * 1000.0).round() as u64;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        total / 3600000,
        total / 60000 % 60,
        total / 1000 % 60,
        total % 1000
    )
}

#[cfg(not(target_os = "linux"))]
fn edit_matroska(
    _: &Path,
    _: &tempfile::NamedTempFile,
    _: &[Chapter],
    _: &CancellationToken,
) -> Result<bool, MediaError> {
    Ok(false)
}

#[cfg(unix)]
fn available_space(path: &Path) -> io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let stats = unsafe { stats.assume_init() };
    Ok((stats.f_bavail as u64).saturating_mul(stats.f_frsize as u64))
}

#[cfg(windows)]
fn available_space(path: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free = 0;
    if unsafe {
        GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(free)
}
