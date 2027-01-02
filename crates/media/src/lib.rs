//! Blocking, cancellable clip analysis and stream-copy export for Core workers.
//!
//! The tools and clips directory are configured by the host. The directory and
//! its ancestors must be under the user's control while the service is running.

mod audio_export;
mod audio_layout;
mod chapters;
mod edit_list;
mod markers;
mod process;
mod staging;
mod video_export;
pub mod composition;
pub mod recovery;
pub mod stems;

pub use audio_layout::{write_audio_layout, AudioLayout, LayoutGroup, LayoutStream};
pub use chapters::embed_chapters;
pub use markers::{append_marker, marker_sidecar_path, read_markers, write_markers, Marker, MarkerFormat, MAX_MARKER_LABEL_BYTES};

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub use process::CancellationToken;
use staging::{Artifact, Staging};

/// Remove managed export stages whose owning process no longer holds their lease.
/// Call for the clips directory and each clip subdirectory used by the host.
pub fn sweep_export_staging(directory: &Path) -> io::Result<()> {
    staging::sweep(directory)
}

#[derive(Debug, Clone)]
pub struct ToolPaths {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
}

impl Default for ToolPaths {
    fn default() -> Self {
        let bundled = |name: &str| {
            let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|dir| dir.join(&file)))
                .filter(|path| path.is_file())
                .unwrap_or_else(|| file.into())
        };
        Self {
            ffmpeg: bundled("ffmpeg"),
            ffprobe: bundled("ffprobe"),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct StreamInfo {
    /// Absolute FFmpeg input stream index, also used by [`AudioSelection::Keep`].
    pub index: u32,
    #[serde(rename = "codec_type")]
    pub kind: StreamKind,
    #[serde(rename = "codec_name")]
    pub codec: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub channels: Option<u32>,
    sample_rate: Option<String>,
    channel_layout: Option<String>,
    pub avg_frame_rate: Option<String>,
    /// bits per second as FFprobe prints it; absent for some containers.
    pub bit_rate: Option<String>,
    #[serde(default)]
    tags: StreamTags,
    #[serde(default)]
    disposition: Disposition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    layout_title: Option<String>,
    /// Container timing of this stream (seconds, FFprobe strings); a track of an app that joined mid-clip starts late.
    #[serde(default, skip_serializing)]
    start_time: Option<String>,
    #[serde(default, skip_serializing)]
    duration: Option<String>,
}

impl StreamInfo {
    pub fn title(&self) -> Option<&str> {
        let handler = self.tags.handler_name.as_deref().filter(|name| {
            !name.eq_ignore_ascii_case("SoundHandler") && !name.eq_ignore_ascii_case("AudioHandler")
        });
        [
            self.layout_title.as_deref(),
            self.tags.title.as_deref(),
            self.tags.name.as_deref(),
            handler,
        ]
        .into_iter()
        .flatten()
        .find(|name| !name.trim().is_empty())
    }

    pub fn is_attached_picture(&self) -> bool {
        self.disposition.attached_pic != 0
    }

    /// False only when the container says this stream has no packets in `[from, to)` (absolute seconds).
    /// Unknown timing counts as overlapping, so nothing is dropped on a guess.
    fn overlaps(&self, from: f64, to: f64) -> bool {
        let parse = |v: &Option<String>| v.as_deref().and_then(|v| v.parse::<f64>().ok()).filter(|v| v.is_finite());
        let start = parse(&self.start_time);
        let after = start.is_some_and(|start| start >= to);
        let before = start.zip(parse(&self.duration)).is_some_and(|(start, length)| start + length <= from);
        !(after || before)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamKind {
    Video,
    Audio,
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
struct StreamTags {
    #[serde(alias = "TITLE")]
    title: Option<String>,
    name: Option<String>,
    #[serde(alias = "HANDLER_NAME")]
    handler_name: Option<String>,
    #[serde(alias = "LANGUAGE")]
    language: Option<String>,
    #[serde(default, alias = "DURATION", skip_serializing)]
    duration: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
struct Disposition {
    #[serde(default)]
    attached_pic: u8,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ClipInfo {
    pub duration: Duration,
    pub streams: Vec<StreamInfo>,
    #[serde(default)]
    pub audio_layout: Option<AudioLayout>,
    #[serde(skip)]
    start_time: f64,
    #[serde(skip)]
    bit_rate: Option<u64>,
}

/// What the output-settings popup needs to label "Current · …" options.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VideoInfo {
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub bitrate_kbps: Option<u32>,
    pub fps: Option<u32>,
}

impl ClipInfo {
    /// The first real video stream (a cover picture does not count).
    pub fn video(&self) -> Option<VideoInfo> {
        let v = self.streams.iter().find(|s| s.kind == StreamKind::Video && !s.is_attached_picture())?;
        let fps = v.avg_frame_rate.as_deref().and_then(|r| {
            let (n, d) = r.split_once('/')?;
            let (n, d) = (n.parse::<f64>().ok()?, d.parse::<f64>().ok()?);
            (d > 0.0 && n > 0.0).then(|| (n / d).round() as u32)
        });
        Some(VideoInfo {
            codec: v.codec.clone().unwrap_or_default(),
            width: v.width?,
            height: v.height?,
            bitrate_kbps: v.bit_rate.as_deref().and_then(|b| b.parse::<u64>().ok()).map(|b| (b / 1000) as u32),
            fps,
        })
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub enum AudioSelection<'a> {
    #[default]
    All,
    /// Copies the listed streams in order. An empty list exports video only.
    Keep(&'a [u32]),
}

/// Fast copies streams (cut on the preceding keyframe, no quality loss). Precise re-encodes
/// video so the cut lands on the requested frame and re-encodes audio for accurate seeking.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TrimMode {
    #[default]
    Fast,
    Precise,
    /// Copy-only Quick Editor cut. MOV/MP4 hides decode preroll in an edit list.
    /// Other containers use the keyframe start already displayed in the editor.
    QuickCopy,
}

#[derive(Debug, Clone, Copy)]
pub struct TrimRequest<'a> {
    pub mode: TrimMode,
    /// Absolute path under the clips directory, or a path relative to it.
    pub source: &'a Path,
    pub start: Duration,
    pub end: Duration,
    pub audio: AudioSelection<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    Hevc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCodec {
    Aac,
    Opus,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum AudioExportMode {
    #[default]
    Streams,
    Grouped,
    Individual,
    SingleMix,
}

impl AudioExportMode {
    pub fn destroys_sources(self) -> bool {
        matches!(self, Self::Grouped | Self::SingleMix)
    }
}

/// The output-settings popup. Defaults keep the original streams (copied in Fast mode).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExportSettings {
    pub video_codec: Option<VideoCodec>,
    pub audio_codec: Option<AudioCodec>,
    /// Scale down to at most this height, never up; width follows the aspect ratio.
    pub max_height: Option<u32>,
    pub video_kbps: Option<u32>,
    /// Export gain in tenths of a dB (0 = unchanged). Applied to every selected audio track on top of its own gain.
    pub master_gain_tenths_db: i16,
    /// Per-track gain in tenths of a dB, aligned with the SELECTED audio streams in output order; missing = 0.
    pub track_gain_tenths_db: Vec<i16>,
    /// Peak limiter after the gain, on the tracks that were changed only. Other tracks are never filtered.
    pub limiter: bool,
    pub audio_mode: AudioExportMode,
    pub group_gain_tenths_db: Vec<(String, i16)>,
    pub source_gain_tenths_db: Vec<(String, i16)>,
    pub muted_groups: Vec<String>,
    pub muted_sources: Vec<String>,
    pub confirm_destructive_audio: bool,
    /// Compose: audio files placed on the clip's timeline. They become one more track, or part of the merged one.
    pub added_audio: Vec<composition::ImportedAudioItem>,
}

pub const GAIN_MIN_TENTHS_DB: i16 = -300;
pub const GAIN_MAX_TENTHS_DB: i16 = 120;

impl ExportSettings {
    pub fn destroys_sources(&self) -> bool {
        self.audio_mode.destroys_sources()
    }

    /// Total gain (master + track) for the selected track at `position`, in tenths of a dB.
    pub fn gain_tenths_db(&self, position: usize) -> i16 {
        self.master_gain_tenths_db.saturating_add(self.track_gain_tenths_db.get(position).copied().unwrap_or(0))
    }

    /// Nothing that needs the video or the audio codecs changed; gains and added audio only touch their own tracks.
    fn keeps_streams(&self) -> bool {
        Self { master_gain_tenths_db: 0, track_gain_tenths_db: Vec::new(), limiter: false, added_audio: Vec::new(), ..self.clone() }
            == Self::default()
    }

    fn gain_filter(&self, position: usize) -> Option<String> {
        let tenths = self.gain_tenths_db(position);
        (tenths != 0).then(|| {
            let mut filter = format!("volume={:.1}dB", f64::from(tenths) / 10.0);
            if self.limiter {
                filter.push_str(",alimiter=limit=0.97:level=0:latency=1");
            }
            filter
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Destination {
    /// A new `<name>_trimmed` sibling; the original is never touched.
    #[default]
    NewFile,
    /// Replace the original after verification and retain it in the recovery store.
    Overwrite,
}

#[derive(Debug, Clone, Copy)]
pub struct ExportRequest<'a> {
    pub trim: TrimRequest<'a>,
    /// Mix the selected audio tracks into one (needs at least two; re-encodes audio).
    pub merge_audio: bool,
    pub settings: &'a ExportSettings,
    pub destination: Destination,
}

#[derive(Debug)]
pub enum MediaError {
    /// The original is open elsewhere (Windows sharing violation) and could not be replaced; nothing changed.
    InUse,
    Cancelled,
    Invalid(&'static str),
    InvalidSource(&'static str),
    InvalidRange,
    InvalidAudioStream(u32),
    InvalidProbe(serde_json::Error),
    MissingDuration,
    NoVideo,
    EmptyExport,
    InvalidExport,
    InsufficientSpace { needed: u64, available: u64 },
    Incompatible(&'static str),
    InvalidTool(PathBuf),
    StartTool {
        tool: PathBuf,
        source: io::Error,
    },
    ToolFailed {
        tool: PathBuf,
        status: ExitStatus,
        stderr: String,
    },
    TimedOut(PathBuf),
    Io(io::Error),
}

impl fmt::Display for MediaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("Media operation cancelled"),
            Self::InUse => f.write_str("The original clip is in use and cannot be replaced; it was not changed"),
            Self::Invalid(reason) | Self::InvalidSource(reason) => f.write_str(reason),
            Self::InvalidRange => {
                f.write_str("Trim range must be within the clip and at least one microsecond long")
            }
            Self::InvalidAudioStream(index) => {
                write!(f, "Invalid or repeated audio stream {index}")
            }
            Self::InvalidProbe(error) => write!(f, "Invalid FFprobe metadata: {error}"),
            Self::MissingDuration => f.write_str("Clip duration is unavailable"),
            Self::NoVideo => f.write_str("Clip has no video stream"),
            Self::EmptyExport => f.write_str("FFmpeg produced an empty clip"),
            Self::InvalidExport => f.write_str("The exported clip has an unexpected duration or stream layout"),
            Self::InsufficientSpace { needed, available } => recovery::InsufficientSpace {
                needed: *needed, available: *available,
            }.fmt(f),
            Self::Incompatible(reason) => write!(f, "Clips cannot be joined without re-encoding: {reason}"),
            Self::InvalidTool(tool) => {
                write!(f, "Expected a native executable: {}", tool.display())
            }
            Self::StartTool { tool, source } => {
                write!(f, "Could not start {}: {source}", tool.display())
            }
            Self::ToolFailed {
                tool,
                status,
                stderr,
            } => write!(f, "{} failed ({status}): {stderr}", tool.display()),
            Self::TimedOut(tool) => write!(f, "{} timed out", tool.display()),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for MediaError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) | Self::StartTool { source: error, .. } => Some(error),
            Self::InvalidProbe(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for MediaError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Keeps the newest `keep` pictures of a thumbnail cache (best effort).
fn prune_cache(dir: &Path, keep: usize) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut files: Vec<_> = entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "jpg" || x == "png"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    if files.len() > keep {
        files.sort();
        for (_, path) in files.drain(..files.len() - keep) {
            let _ = fs::remove_file(path);
        }
    }
}

#[derive(Debug, Clone)]
pub struct MediaService {
    clips_dir: PathBuf,
    tools: ToolPaths,
    recovery: Option<recovery::RecoveryStore>,
    #[cfg(test)]
    forced_video_encoder: Option<video_export::VideoEncoder>,
}

impl MediaService {
    pub fn new(clips_dir: impl AsRef<Path>, tools: ToolPaths) -> Result<Self, MediaError> {
        let clips_dir = fs::canonicalize(clips_dir)?;
        if !clips_dir.is_dir() {
            return Err(MediaError::InvalidSource("Clips path is not a directory"));
        }
        Ok(Self {
            clips_dir, tools, recovery: None,
            #[cfg(test)]
            forced_video_encoder: None,
        })
    }

    pub fn with_recovery(mut self, store: recovery::RecoveryStore) -> Self {
        self.recovery = Some(store);
        self
    }

    /// Reads duration and stream metadata from a clip in the configured directory.
    pub fn probe(&self, source: &Path, cancel: &CancellationToken) -> Result<ClipInfo, MediaError> {
        cancel.check()?;
        let (source, format) = self.resolve(source)?;
        self.probe_clip(&source, format, cancel)
    }

    /// Playback-relative video keyframe timestamps for the Quick Editor.
    pub fn keyframes_ms(&self, source: &Path, cancel: &CancellationToken) -> Result<Vec<u64>, MediaError> {
        let (source, format) = self.resolve(source)?;
        let info = self.probe_clip(&source, format, cancel)?;
        let video = info.streams.iter()
            .find(|s| s.kind == StreamKind::Video && !s.is_attached_picture())
            .ok_or(MediaError::NoVideo)?;
        let mut command = Command::new(&self.tools.ffprobe);
        command.args(["-v", "error", "-select_streams", &video.index.to_string(),
            "-skip_frame", "nokey", "-show_entries", "frame=best_effort_timestamp_time",
            "-of", "csv=p=0"]);
        input_options(&mut command, format);
        command.arg("-i").arg(source);
        let output = process::run(command, cancel, Duration::from_secs(45), process::read_probe, || {})?;
        let mut keys: Vec<_> = String::from_utf8_lossy(&output).lines()
            .filter_map(|line| line.split(',').next()?.parse::<f64>().ok())
            .filter(|pts| pts.is_finite())
            .map(|pts| ((pts - info.start_time) * 1000.0).max(0.0).round() as u64)
            .collect();
        keys.sort_unstable();
        keys.dedup();
        Ok(keys)
    }

    /// One JPEG frame of `source` at `at`, scaled to `width` pixels, generated on demand and cached
    /// in `cache_dir` (keyed by the clip's identity, size and modification time, so edits or a
    /// replaced file never reuse a stale picture). Returns the cached file.
    pub fn thumbnail(
        &self,
        source: &Path,
        at: Duration,
        width: u32,
        cache_dir: &Path,
        cancel: &CancellationToken,
    ) -> Result<PathBuf, MediaError> {
        cancel.check()?;
        let (path, format) = self.resolve(source)?;
        self.thumbnail_of(&path, format, at, width, cache_dir, cancel)
    }

    /// Duration and a picture (10 % in) of a stored recovery version, for the history panel. `data` is the store's own
    /// regular `<id>.clip` file (see `RecoveryStore::preview_source`); `name` only supplies the container type. Read-only.
    pub fn recovery_preview(
        &self,
        data: &Path,
        name: &str,
        cache_dir: &Path,
        cancel: &CancellationToken,
    ) -> Result<(Duration, PathBuf), MediaError> {
        cancel.check()?;
        let format = Format::for_path(Path::new(name))?;
        let duration = self.probe_clip(data, format, cancel)?.duration;
        let picture = self.thumbnail_of(data, format, duration / 10, 96, cache_dir, cancel)?;
        Ok((duration, picture))
    }

    fn thumbnail_of(
        &self,
        path: &Path,
        format: Format,
        at: Duration,
        width: u32,
        cache_dir: &Path,
        cancel: &CancellationToken,
    ) -> Result<PathBuf, MediaError> {
        use std::hash::{Hash, Hasher};
        let meta = fs::metadata(path)?;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (path, meta.len(), meta.modified().ok(), at.as_millis(), width).hash(&mut hasher);
        fs::create_dir_all(cache_dir)?;
        let target = cache_dir.join(format!("{:016x}.jpg", hasher.finish()));
        if target.metadata().is_ok_and(|m| m.len() > 0) {
            return Ok(target);
        }
        let temporary = tempfile::Builder::new().prefix(".thumb-").suffix(".jpg").tempfile_in(cache_dir)?.into_temp_path();
        let mut command = Command::new(&self.tools.ffmpeg);
        command.args(["-nostdin", "-hide_banner", "-loglevel", "error", "-nostats", "-ss"]).arg(format!("{}us", at.as_micros()));
        input_options(&mut command, format);
        command
            .arg("-i")
            .arg(path)
            .args(["-frames:v", "1", "-an", "-vf"])
            .arg(format!("scale={}:-2", width.clamp(16, 1280)))
            .args(["-q:v", "5", "-y"])
            .arg(&temporary);
        process::run(command, cancel, Duration::from_secs(20), |_| Ok(()), || {})?;
        if temporary.metadata().map_or(true, |m| m.len() == 0) {
            return Err(MediaError::EmptyExport);
        }
        temporary.persist(&target).map_err(|e| MediaError::Io(e.error))?;
        prune_cache(cache_dir, 400);
        Ok(target)
    }

    /// A PNG of one audio track's waveform (`width` x `height`), generated on demand and cached like thumbnails.
    pub fn waveform(
        &self,
        source: &Path,
        audio_stream: u32,
        width: u32,
        height: u32,
        cache_dir: &Path,
        cancel: &CancellationToken,
    ) -> Result<PathBuf, MediaError> {
        use std::hash::{Hash, Hasher};
        cancel.check()?;
        let (path, format) = self.resolve(source)?;
        let info = self.probe_clip(&path, format, cancel)?;
        if !info.streams.iter().any(|s| s.kind == StreamKind::Audio && s.index == audio_stream) {
            return Err(MediaError::InvalidAudioStream(audio_stream));
        }
        let (width, height) = (width.clamp(64, 4096), height.clamp(16, 512));
        let meta = fs::metadata(&path)?;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (&path, meta.len(), meta.modified().ok(), audio_stream, width, height).hash(&mut hasher);
        fs::create_dir_all(cache_dir)?;
        let target = cache_dir.join(format!("wave-{:016x}.png", hasher.finish()));
        if target.metadata().is_ok_and(|m| m.len() > 0) {
            return Ok(target);
        }
        let temporary = tempfile::Builder::new().prefix(".wave-").suffix(".png").tempfile_in(cache_dir)?.into_temp_path();
        let mut command = Command::new(&self.tools.ffmpeg);
        command.args(["-nostdin", "-hide_banner", "-loglevel", "error", "-nostats"]);
        input_options(&mut command, format);
        command
            .arg("-i")
            .arg(&path)
            .arg("-filter_complex")
            .arg(format!("[0:{audio_stream}]aformat=channel_layouts=mono,showwavespic=s={width}x{height}:colors=0xB69AF7[w]"))
            .args(["-map", "[w]", "-frames:v", "1", "-y"])
            .arg(&temporary);
        process::run(command, cancel, Duration::from_secs(60), |_| Ok(()), || {})?;
        if temporary.metadata().map_or(true, |m| m.len() == 0) {
            return Err(MediaError::EmptyExport);
        }
        temporary.persist(&target).map_err(|e| MediaError::Io(e.error))?;
        prune_cache(cache_dir, 400);
        Ok(target)
    }

    /// Copies the first video stream and selected audio into a new sibling file
    /// in the source container.
    /// Stream copy can include preroll from the preceding keyframe. Progress is
    /// monotonic from 0 to 1, with 1 emitted after the output is published.
    /// The progress callback runs inline on the calling thread and should return promptly.
    pub fn trim(
        &self,
        request: TrimRequest<'_>,
        cancel: &CancellationToken,
        progress: impl FnMut(f64),
    ) -> Result<PathBuf, MediaError> {
        let settings = ExportSettings::default();
        self.export(
            ExportRequest { trim: request, merge_audio: false, settings: &settings, destination: Destination::NewFile },
            cancel,
            progress,
        )
    }

    /// `trim` plus the original editor's export options: output settings (codecs, height, bitrate), mixing the selected
    /// tracks into one, and replacing the original. Everything is written to a temporary file next to the source first;
    /// the original is only replaced once that file is complete and flushed, so any failure or cancellation leaves it intact.
    pub fn export(
        &self,
        full: ExportRequest<'_>,
        cancel: &CancellationToken,
        mut progress: impl FnMut(f64),
    ) -> Result<PathBuf, MediaError> {
        let request = full.trim;
        let settings = full.settings;
        cancel.check()?;
        if full.destination == Destination::Overwrite && settings.destroys_sources()
            && !settings.confirm_destructive_audio
        {
            return Err(MediaError::Invalid("Confirm destructive audio export before replacing the original"));
        }
        let start = request.start.as_micros();
        let length = request.end.saturating_sub(request.start).as_micros();
        if length == 0 || request.end.as_micros() > i64::MAX as u128 {
            return Err(MediaError::InvalidRange);
        }
        let (source, format) = self.resolve(request.source)?;
        let quick = request.mode == TrimMode::QuickCopy;
        let edit_list = quick && format.input == "mov";
        if quick && (full.destination != Destination::NewFile || !settings.keeps_streams()) {
            return Err(MediaError::Invalid("Quick Editor only saves a stream-copy export"));
        }
        if full.destination == Destination::Overwrite && marker_sidecar_path(&source).exists() {
            return Err(MediaError::InvalidSource("Recording chapters are awaiting finalization"));
        }
        let info = self.probe_clip(&source, format, cancel)?;
        if request.end > info.duration {
            return Err(MediaError::InvalidRange);
        }
        let video = info
            .streams
            .iter()
            .find(|stream| stream.kind == StreamKind::Video && !stream.is_attached_picture())
            .ok_or(MediaError::NoVideo)?;
        let audio: Vec<_> = info
            .streams
            .iter()
            .filter(|s| s.kind == StreamKind::Audio)
            .map(|s| s.index)
            .collect();
        let expected_first_packet = if quick && !edit_list && !request.start.is_zero() {
            let target = info.start_time + request.start.as_secs_f64();
            let (pts, hash) = self.first_key_packet(&source, format, &video.index.to_string(), target + 0.000_501, cancel)?;
            if (pts - target).abs() > 0.001 {
                return Err(MediaError::Invalid("The displayed keyframe is no longer available"));
            }
            Some(hash)
        } else {
            None
        };
        let chosen = match request.audio {
            AudioSelection::All => audio.as_slice(),
            AudioSelection::Keep(indices) => {
                for (offset, index) in indices.iter().enumerate() {
                    if !audio.contains(index) || indices[..offset].contains(index) {
                        return Err(MediaError::InvalidAudioStream(*index));
                    }
                }
                indices
            }
        };
        // A track with no packets inside the cut (an app that joined after it or left before it) would make FFmpeg
        // fail with "Empty output stream"; it is left out of this export.
        let (from, to) = (info.start_time + request.start.as_secs_f64(), info.start_time + request.end.as_secs_f64());
        let keep: Vec<bool> = chosen.iter()
            .map(|index| info.streams.iter().find(|s| s.index == *index).is_none_or(|s| s.overlaps(from, to)))
            .collect();
        let selected: Vec<u32> = chosen.iter().zip(&keep).filter(|(_, keep)| **keep).map(|(index, _)| *index).collect();
        let selected = selected.as_slice();
        // Per-track gains are positional over the selection: drop the left-out tracks' entries with them (entries past the
        // selection are kept, so an over-long list is still rejected below).
        let adjusted;
        let settings = if keep.contains(&false) && !settings.track_gain_tenths_db.is_empty() {
            let gains = settings.track_gain_tenths_db.iter().enumerate()
                .filter(|(position, _)| keep.get(*position).copied().unwrap_or(true))
                .map(|(_, gain)| *gain)
                .collect();
            adjusted = ExportSettings { track_gain_tenths_db: gains, ..settings.clone() };
            &adjusted
        } else {
            settings
        };

        let added = composition::audible_between(&settings.added_audio, request.start, request.end)?;
        let has_added = !added.is_empty();
        // Added audio outside the cut leaves nothing to mix a single track with.
        let merge_audio = full.merge_audio && (settings.added_audio.is_empty() || selected.len() + usize::from(has_added) >= 2);
        let added_track = has_added && !merge_audio;

        let reencode_video = request.mode == TrimMode::Precise
            || settings.video_codec.is_some()
            || settings.max_height.is_some()
            || settings.video_kbps.is_some();
        // Accurate input seeking discards decoder preroll. A copied audio stream
        // would retain it alongside the accurately cut video.
        let reencode_audio = request.mode == TrimMode::Precise || settings.audio_codec.is_some()
            || merge_audio || (reencode_video && start != 0);
        let in_range = |g: i16| (GAIN_MIN_TENTHS_DB..=GAIN_MAX_TENTHS_DB).contains(&g);
        let grouped = if settings.audio_mode == AudioExportMode::Streams {
            if !in_range(settings.master_gain_tenths_db)
                || !settings.track_gain_tenths_db.iter().copied().all(in_range)
                || settings.track_gain_tenths_db.len() > selected.len()
            {
                return Err(MediaError::InvalidSource("Audio gain must be between -30 and +12 dB for each selected track"));
            }
            None
        } else {
            if full.merge_audio || !settings.track_gain_tenths_db.is_empty() || !settings.added_audio.is_empty() {
                return Err(MediaError::Invalid("Legacy audio merge, track gains and added audio require Streams mode"));
            }
            if !in_range(settings.master_gain_tenths_db)
                || !settings.group_gain_tenths_db.iter().chain(&settings.source_gain_tenths_db).all(|(_, gain)| in_range(*gain))
            {
                return Err(MediaError::Invalid("Master, group, and source gains must each be between -30 and +12 dB"));
            }
            let layout = info.audio_layout.as_ref()
                .ok_or(MediaError::Invalid("This clip has no recording audio layout"))?;
            Some(audio_export::AudioExport::plan(layout, &audio, selected, settings, &info.streams)?)
        };
        let any_gain = grouped.as_ref().map_or_else(
            || (0..selected.len()).any(|i| settings.gain_filter(i).is_some()),
            audio_export::AudioExport::processed,
        );
        if format.output == "webm" && grouped.is_none() && any_gain {
            return Err(MediaError::Incompatible("WebM exports keep the original audio"));
        }
        if merge_audio && !has_added && selected.len() < 2 {
            return Err(MediaError::InvalidSource("Merging audio needs at least two selected tracks"));
        }
        if format.output == "webm" && (settings.video_codec.is_some() || settings.audio_codec.is_some()) {
            return Err(MediaError::Incompatible("WebM exports keep the original codecs"));
        }
        if settings.max_height.is_some_and(|h| h < 16) || settings.video_kbps == Some(0) {
            return Err(MediaError::InvalidSource("Output height must be at least 16 and bitrate positive"));
        }
        let encoder = reencode_video.then(|| video_export::VideoEncoder::for_export(
            &self.tools.ffmpeg, format.output, settings.video_codec, cancel,
        )).transpose()?;
        #[cfg(test)]
        let encoder = encoder.map(|encoder| self.forced_video_encoder.unwrap_or(encoder));
        let openh264_bps = encoder.and_then(|encoder| encoder.openh264_bitrate(
            settings, video.height.unwrap_or(0), video.bit_rate.as_deref(), info.bit_rate,
        ));

        let copy_only = !reencode_video && !reencode_audio && !any_gain && !has_added;
        let needs_copy_cut = !quick && !reencode_video && !copy_only;
        let default_store;
        // A layout cannot describe added audio: those exports keep plain track titles instead.
        let selected_layout = if grouped.is_none() && !has_added {
            info.audio_layout.as_ref().map(|layout| audio_export::select_layout(layout, &audio, selected, merge_audio))
        } else {
            None
        };
        let output_layout = grouped.as_ref().map(|plan| &plan.layout).or(selected_layout.as_ref());
        let expected_audio = output_layout.map_or(if merge_audio { 1 } else { selected.len() + usize::from(added_track) }, |layout| layout.streams.len());
        let replacement = if full.destination == Destination::Overwrite {
            let store = match &self.recovery {
                Some(store) => store,
                None => {
                    default_store = recovery::RecoveryStore::new(&self.clips_dir, None, Default::default())?;
                    &default_store
                }
            };
            let source_bytes = fs::metadata(&source)?.len();
            let mut estimate = recovery::export_estimate(
                source_bytes, request.end - request.start,
                openh264_bps.map(|bps| bps.div_ceil(1000) as u32).or(settings.video_kbps),
                reencode_video, (reencode_audio || any_gain || has_added).then_some(expected_audio),
            );
            if needs_copy_cut {
                estimate = estimate.saturating_add(source_bytes);
            }
            Some(store.begin_replace(&source, estimate)?)
        } else {
            None
        };
        let parent = source.parent().expect("resolved clip has a parent");
        let staging = Staging::new(parent)?;
        progress(0.0);
        // Accurate seeking acts on decoded streams only. First establish the
        // packet-aligned cut for all streams, then process audio on that timeline.
        let cut = if needs_copy_cut {
            let cut = staging.create(Artifact::Origin)?;
            self.copy_cut(&source, format, video.index, request.start, length, cut.path(), cancel)?;
            Some(cut)
        } else {
            None
        };
        let end_s = request.end.as_secs_f64();
        let journal = read_markers(&source);
        let rows = if journal.is_empty() {
            self.probe_chapters(&source, format, cancel)?.chapters()
        } else {
            chapters::journal_chapters(&journal, info.duration.as_secs_f64(), format)?
        };
        // Stream copy starts at the keyframe before `start` and the output timeline begins there (preroll is not
        // hidden), so chapters are rebased against that measured origin; re-encoded video starts exactly at `start`.
        // Skipped (no extra ffmpeg run) when there are no chapters or added audio to place.
        let start_s = if (rows.is_empty() && !has_added) || reencode_video || quick {
            request.start.as_secs_f64()
        } else {
            let origin = if let Some(cut) = &cut {
                self.copy_origin(&source, format, video.index, info.start_time, request.start, cut.path(), cancel)
            } else {
                let sample = staging.create(Artifact::Origin)?;
                self.copy_cut(&source, format, video.index, request.start, length.min(300_000), sample.path(), cancel)?;
                self.copy_origin(&source, format, video.index, info.start_time, request.start, sample.path(), cancel)
            };
            origin?
        };
        let rows: Vec<_> = rows.into_iter()
            .filter(|row| row.start >= request.start.as_secs_f64() && row.start <= end_s)
            .map(|row| chapters::Chapter {
                start: row.start - start_s,
                end: row.end.min(end_s) - start_s,
                title: row.title,
            })
            .collect();
        let metadata = chapters::metadata_file(&rows, format, || staging.create(Artifact::Metadata))?;
        let added_wav = if has_added {
            let wav = staging.create(Artifact::Added)?;
            composition::render_added(&self.tools.ffmpeg, &added, start_s, end_s, wav.path(), cancel)?;
            Some(wav)
        } else {
            None
        };
        let new_file = if replacement.is_none() {
            Some(staging.create(Artifact::Output)?.into_temp_path())
        } else {
            None
        };
        let temporary = match &replacement {
            Some(replacement) => replacement.path(),
            None => new_file.as_deref().expect("new-file export has a temporary path"),
        };
        let mut command = Command::new(&self.tools.ffmpeg);
        command
            .args([
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostats",
                "-xerror",
                "-progress",
                "pipe:1",
                "-abort_on",
                "empty_output_stream",
            ]);
        if cut.is_some() {
            command.arg("-copyts");
        } else {
            // The non-MOV keyframe timestamp was displayed in whole milliseconds.
            let seek = if expected_first_packet.is_some() { start + 501 } else { start };
            command.arg("-ss").arg(format!("{seek}us"));
            if quick {
                command.arg("-noaccurate_seek");
            }
        }
        input_options(&mut command, format);
        // `-t` on the INPUT limits what is read; as an output option ffmpeg would also drop every chapter that starts
        // after it, which loses chapters when a stream copy keeps keyframe preroll (output timeline is longer than `-t`).
        if copy_only || quick {
            command.arg("-t").arg(format!("{length}us"));
        }
        command.arg("-i").arg(cut.as_ref().map_or(source.as_path(), |cut| cut.path()));
        chapters::chapter_input(&mut command, metadata.as_ref());
        let added_input = added_wav.as_ref().map(|wav| {
            command.args(["-f", "wav", "-i"]).arg(wav.path());
            format!("{}:a:0", 1 + usize::from(metadata.is_some()))
        });
        chapters::chapter_map(&mut command, metadata.as_ref(), format);
        audio_layout::map_layout(&mut command, format, output_layout);
        if reencode_video {
            command.arg("-t").arg(format!("{length}us"));
        }
        command
            .arg("-map")
            .arg(if cut.is_some() { "0:v:0".into() } else { format!("0:{}", video.index) });
        let audio_ordinal = |index: u32| audio.iter().position(|&input| input == index).expect("validated audio stream");
        let audio_stream = |index: u32| info.streams.iter().find(|track| track.index == index).expect("validated audio stream");
        let mut mix_channels = None;
        if let Some(plan) = &grouped {
            plan.map(&mut command);
        } else if merge_audio {
            let inputs = selected.iter().map(|&index| (audio_ordinal(index), audio_stream(index)));
            mix_channels = Some(audio_export::map_legacy_mix(&mut command, inputs, added_input.as_deref(), settings, quick));
        } else {
            for &index in selected {
                command.arg("-map").arg(format!("0:a:{}", audio_ordinal(index)));
            }
            if let Some(input) = &added_input {
                command.args(["-map", input]);
            }
        }
        if copy_only {
            command.args(["-c", "copy"]);
        } else {
            if let Some(encoder) = encoder {
                encoder.add_args(&mut command, format.output, settings, openh264_bps);
            } else {
                command.args(["-c:v", "copy"]);
            }
            if let Some(plan) = &grouped {
                plan.codecs(&mut command, reencode_audio, |index| {
                    let source_codec = info.streams.iter().find(|s| s.index == index).and_then(|s| s.codec.as_deref());
                    let opus = format.output == "webm" || settings.audio_codec == Some(AudioCodec::Opus)
                        || (!reencode_audio && source_codec == Some("opus"));
                    if opus { "libopus" } else { "aac" }
                });
            } else if reencode_audio {
                let opus = format.output == "webm" || settings.audio_codec == Some(AudioCodec::Opus);
                let codec = if opus { "libopus" } else { "aac" };
                if let Some(channels) = mix_channels {
                    audio_export::map_audio_codec(&mut command, 0, codec, channels);
                } else {
                    for (position, &index) in selected.iter().enumerate() {
                        let source = audio_stream(index);
                        if request.mode == TrimMode::Precise && settings.audio_codec.is_none() {
                            audio_export::map_precise_audio_codec(&mut command, position, source)?;
                        } else {
                            audio_export::map_audio_codec(&mut command, position, codec, source.channels.unwrap_or(2));
                        }
                        if let Some(filter) = settings.gain_filter(position) {
                            command.arg(format!("-filter:a:{position}")).arg(filter);
                        }
                    }
                }
            } else {
                // Only the changed tracks are re-encoded (in the codec they already use); the rest stay stream copies.
                command.args(["-c:a", "copy"]);
                for (position, filter) in (0..selected.len()).filter_map(|p| settings.gain_filter(p).map(|f| (p, f))) {
                    let source_codec = info.streams.iter().find(|s| s.index == selected[position]).and_then(|s| s.codec.as_deref());
                    let opus = settings.audio_codec == Some(AudioCodec::Opus) || (settings.audio_codec.is_none() && source_codec == Some("opus"));
                    audio_export::map_audio_codec(&mut command, position, if opus { "libopus" } else { "aac" },
                        audio_stream(selected[position]).channels.unwrap_or(2));
                    // A keyframe copy reads some audio from before the cut; copied tracks leave it out by other means.
                    let filter = if quick { format!("atrim=start=0,{filter}") } else { filter };
                    command.arg(format!("-filter:a:{position}")).arg(filter);
                }
            }
            if added_track {
                let opus = format.output == "webm" || settings.audio_codec == Some(AudioCodec::Opus);
                audio_export::map_audio_codec(&mut command, selected.len(), if opus { "libopus" } else { "aac" }, 2);
            }
        }
        if expected_first_packet.is_some() {
            // Matroska input seeks can back up another GOP for decoder delay.
            // Drop earlier packets by PTS, then verify the first retained keyframe.
            let drop_preroll = "noise=drop='lt(pts*tb,-0.0011)'";
            command.args(["-bsf:v", drop_preroll]);
            if !merge_audio {
                for position in (0..selected.len()).filter(|&position| settings.gain_filter(position).is_none()) {
                    command.arg(format!("-bsf:a:{position}")).arg(drop_preroll);
                }
            }
        }
        if format.input == "matroska" {
            command.args(["-default_mode", "passthrough"]);
        }
        if let Some(plan) = &grouped {
            for (position, language) in plan.languages().enumerate() {
                audio_export::map_audio_metadata(&mut command, position, None, language);
            }
        } else if merge_audio {
            let language = audio_export::common_language(selected.iter().map(|&index| audio_stream(index)));
            audio_export::map_audio_metadata(&mut command, 0, Some("Mix"), language);
        } else {
            for (position, &index) in selected.iter().enumerate() {
                let stream = audio_stream(index);
                let title = if output_layout.is_none() { stream.title() } else { None };
                audio_export::map_audio_metadata(&mut command, position, title, audio_export::language(stream));
            }
            if added_track {
                audio_export::map_audio_metadata(&mut command, selected.len(), Some("Added audio"), "und");
            }
        }
        // The copy cut already has a playback timeline. Keep its video
        // PTS and chapter positions when the audio encoder adds priming.
        // MOV edit lists hide encoder priming and video reorder delay while keeping the requested playback origin.
        let precise_mov = request.mode == TrimMode::Precise && format.input == "mov";
        command.args(["-avoid_negative_ts", if cut.is_some() || edit_list || precise_mov { "disabled" } else { "make_zero" }]);
        if format.input == "mov" {
            command.args(["-movflags", "+faststart"]);
            if edit_list {
                command.args(["-use_editlist", "1"]);
            }
        }
        command.args(["-f", format.output, "-y"]).arg(temporary);

        let position = Arc::new(AtomicI64::new(0));
        let reported = Arc::clone(&position);
        let mut last = 0.0;
        process::run(
            command,
            cancel,
            Duration::from_secs(300),
            move |stdout| process::read_progress(stdout, &reported),
            || {
                let fraction = (position.load(Ordering::Relaxed) as f64 / length as f64).min(0.99);
                if fraction > last {
                    last = fraction;
                    progress(fraction);
                }
            },
        )?;
        if edit_list {
            edit_list::cap_duration(temporary, request.end - request.start)?;
        }
        if fs::metadata(temporary)?.len() == 0 {
            return Err(MediaError::EmptyExport);
        }
        if let Some(hash) = expected_first_packet {
            let (_, actual) = self.first_key_packet(temporary, format, "v:0", 0.0, cancel)?;
            if actual != hash {
                return Err(MediaError::Invalid("The copy did not start at the displayed keyframe"));
            }
        }
        if quick || replacement.is_some() || output_layout.is_some() {
            let output = self.probe_clip(temporary, format, cancel)?;
            if quick {
                let audio_count = output.streams.iter().filter(|s| s.kind == StreamKind::Audio).count();
                if output.video().is_none() || audio_count != expected_audio {
                    return Err(MediaError::Invalid("The trimmed copy is missing selected streams"));
                }
            }
            if output_layout.is_some() && output.audio_layout.as_ref() != output_layout {
                return Err(MediaError::InvalidSource("Export audio layout failed verification"));
            }
            if replacement.is_some() {
                recovery::verify_export(&output, expected_audio, request.end - request.start, info.duration, reencode_video)?;
            }
        }
        let destination = if let Some(replacement) = replacement {
            replacement.publish(cancel)?
        } else {
            publish(new_file.expect("new-file export has a temporary path"), &source, "_trimmed", cancel)?
        };
        progress(1.0);
        Ok(destination)
    }

    /// Joins clips of the same container, codecs, size and track layout: video is copied,
    /// audio is re-encoded to AAC (clip boundaries rarely align across audio packets, which breaks a pure copy) without
    /// re-encoding into a new `<first>_merged` sibling. Originals are never touched.
    pub fn merge(
        &self,
        sources: &[&Path],
        cancel: &CancellationToken,
        mut progress: impl FnMut(f64),
    ) -> Result<PathBuf, MediaError> {
        cancel.check()?;
        if sources.len() < 2 || sources.len() > 16 {
            return Err(MediaError::InvalidSource("Merge needs 2 to 16 clips"));
        }
        let mut resolved = Vec::new();
        let mut layout: Option<(String, Vec<(StreamKind, Option<String>, Option<u32>, Option<u32>, Option<u32>)>)> = None;
        let mut audio_layout = None;
        let mut total = Duration::ZERO;
        let mut rows = Vec::new();
        let mut chapter_tracks = Vec::new();
        for source in sources {
            let (path, format) = self.resolve(source)?;
            let info = self.probe_clip(&path, format, cancel)?;
            let key: Vec<_> = info
                .streams
                .iter()
                .filter(|s| !s.is_attached_picture() && s.kind != StreamKind::Other)
                .map(|s| (s.kind, s.codec.clone(), s.width, s.height, s.channels))
                .collect();
            match &layout {
                None => layout = Some((format.output.to_string(), key)),
                Some((out, first)) => {
                    if *out != format.output {
                        return Err(MediaError::Incompatible("different containers"));
                    }
                    if *first != key {
                        return Err(MediaError::Incompatible("different codecs, size or tracks"));
                    }
                }
            }
            let journal = read_markers(&path);
            let chapter_probe = self.probe_chapters(&path, format, cancel)?;
            if resolved.is_empty() {
                audio_layout = info.audio_layout;
                chapter_tracks = chapter_probe.streams.iter()
                    .filter(|track| chapter_probe.is_chapter_track(track, format))
                    .map(|track| track.index)
                    .collect();
            } else if audio_layout != info.audio_layout {
                audio_layout = None;
            }
            let offset = total.as_secs_f64();
            let duration = info.duration.as_secs_f64();
            let source_rows = if journal.is_empty() {
                chapter_probe.chapters()
            } else {
                chapters::journal_chapters(&journal, duration, format)?
            };
            rows.extend(source_rows.into_iter()
                .filter(|row| row.start <= duration)
                .map(|row| chapters::Chapter {
                    start: row.start + offset,
                    end: row.end.min(duration) + offset,
                    title: row.title,
                }));
            total += info.duration;
            resolved.push((path, format, info.duration));
        }
        let format = resolved[0].1;
        let first = resolved[0].0.clone();
        let parent = first.parent().expect("resolved clip has a parent");
        let staging = Staging::new(parent)?;
        let mut list = staging.create(Artifact::Concat)?;
        for (path, _, duration) in &resolved {
            let text = path.to_str().ok_or(MediaError::InvalidSource("Clip path is not UTF-8"))?;
            if text.contains(['\n', '\r']) {
                return Err(MediaError::InvalidSource("Clip name contains a line break"));
            }
            use std::io::Write as _;
            writeln!(list, "file '{}'", text.replace('\'', "'\\''"))?;
            writeln!(list, "duration {}us", duration.as_micros())?;
        }
        let metadata = chapters::metadata_file(&rows, format, || staging.create(Artifact::Metadata))?;
        let temporary = staging.create(Artifact::Output)?.into_temp_path();
        let mut command = Command::new(&self.tools.ffmpeg);
        command
            .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-nostats", "-xerror", "-progress", "pipe:1", "-protocol_whitelist", "file", "-f", "concat", "-safe", "0", "-fflags", "+genpts+igndts", "-i"])
            .arg(list.path());
        chapters::chapter_input(&mut command, metadata.as_ref());
        chapters::chapter_map(&mut command, metadata.as_ref(), format);
        audio_layout::map_layout(&mut command, format, audio_layout.as_ref());
        command.args(["-map", "0"]);
        for index in chapter_tracks {
            command.args(["-map", &format!("-0:{index}")]);
        }
        command.args(["-c:v", "copy", "-c:a", "aac", "-b:a", "192k", "-avoid_negative_ts", "make_zero"]);
        if format.input == "mov" {
            command.args(["-movflags", "+faststart"]);
        }
        command.args(["-f", format.output, "-y"]).arg(&temporary);
        progress(0.0);
        let length = total.as_micros().max(1) as f64;
        let position = Arc::new(AtomicI64::new(0));
        let reported = Arc::clone(&position);
        let mut last = 0.0;
        process::run(
            command,
            cancel,
            Duration::from_secs(600),
            move |stdout| process::read_progress(stdout, &reported),
            || {
                let fraction = (position.load(Ordering::Relaxed) as f64 / length).min(0.99);
                if fraction > last {
                    last = fraction;
                    progress(fraction);
                }
            },
        )?;
        drop(list);
        if fs::metadata(&temporary)?.len() == 0 {
            return Err(MediaError::EmptyExport);
        }
        let destination = publish(temporary, &first, "_merged", cancel)?;
        progress(1.0);
        Ok(destination)
    }

    /// Establish a packet-aligned interval before any decoding or filtering.
    fn copy_cut(
        &self, source: &Path, format: Format, video: u32, start: Duration,
        length_us: u128, output: &Path, cancel: &CancellationToken,
    ) -> Result<(), MediaError> {
        let mut command = Command::new(&self.tools.ffmpeg);
        command.args(["-nostdin", "-hide_banner", "-loglevel", "error", "-xerror", "-y", "-ss"])
            .arg(format!("{}us", start.as_micros()))
            .arg("-t").arg(format!("{length_us}us"));
        input_options(&mut command, format);
        command.arg("-i").arg(source)
            .arg("-map").arg(format!("0:{video}"))
            .args(["-map", "0:a?", "-map_chapters", "-1", "-c", "copy", "-avoid_negative_ts", "make_zero",
                "-f", format.output]).arg(output);
        process::run(command, cancel, Duration::from_secs(300), process::read_probe, || {})?;
        Ok(())
    }

    /// Match the first copied video packet to its source PTS, including the
    /// demuxer's start time and the muxer's decode-timestamp shift.
    fn copy_origin(
        &self, source: &Path, format: Format, video: u32, source_start: f64,
        start: Duration, cut: &Path, cancel: &CancellationToken,
    ) -> Result<f64, MediaError> {
        #[derive(Deserialize)]
        struct Packets { packets: Vec<Packet> }
        #[derive(Deserialize)]
        struct Packet { pts_time: Option<String> }

        let first_pts = |path: &Path, selector: &str, interval: &str| -> Result<f64, MediaError> {
            let mut command = Command::new(&self.tools.ffprobe);
            command.args(["-v", "error", "-select_streams", selector, "-show_entries", "packet=pts_time",
                "-read_intervals", interval, "-of", "json"]);
            input_options(&mut command, format);
            command.arg("-i").arg(path);
            let output = process::run(command, cancel, Duration::from_secs(15), process::read_probe, || {})?;
            let parsed: Packets = serde_json::from_slice(&output).map_err(MediaError::InvalidProbe)?;
            parsed.packets.first().and_then(|packet| packet.pts_time.as_deref())
                .and_then(|pts| pts.parse::<f64>().ok()).filter(|pts| pts.is_finite())
                .ok_or(MediaError::InvalidSource("Cannot locate copied video on the chapter timeline"))
        };
        let target = source_start + start.as_secs_f64();
        let source_pts = first_pts(source, &video.to_string(), &format!("{target:.6}%+#1"))?;
        let cut_pts = first_pts(cut, "v:0", "%+#1")?;
        Ok(source_pts - source_start - cut_pts)
    }

    /// Read the keyframe the demuxer actually seeks to, including its packet identity.
    fn first_key_packet(
        &self, path: &Path, format: Format, stream: &str, at: f64, cancel: &CancellationToken,
    ) -> Result<(f64, String), MediaError> {
        #[derive(Deserialize)]
        struct Packets { packets: Vec<Packet> }
        #[derive(Deserialize)]
        struct Packet { pts_time: String, flags: String, data_hash: String }

        let mut command = Command::new(&self.tools.ffprobe);
        command.args(["-v", "error", "-select_streams", stream, "-show_entries",
            "packet=pts_time,flags,data_hash", "-show_data_hash", "sha256", "-of", "json"]);
        let interval = if at == 0.0 { "%+#1".to_owned() } else { format!("{at:.6}%+#1") };
        command.args(["-read_intervals", &interval]);
        input_options(&mut command, format);
        command.arg("-i").arg(path);
        let output = process::run(command, cancel, Duration::from_secs(15), process::read_probe, || {})?;
        let parsed: Packets = serde_json::from_slice(&output).map_err(MediaError::InvalidProbe)?;
        let video = parsed.packets.into_iter().next().filter(|p| p.flags.contains('K'))
            .ok_or(MediaError::Invalid("Could not verify the displayed keyframe"))?;
        let pts = video.pts_time.parse::<f64>().ok().filter(|pts| pts.is_finite())
            .ok_or(MediaError::Invalid("Could not verify the keyframe timestamp"))?;
        Ok((pts, video.data_hash))
    }

    fn probe_clip(
        &self,
        source: &Path,
        format: Format,
        cancel: &CancellationToken,
    ) -> Result<ClipInfo, MediaError> {
        #[derive(Deserialize)]
        struct Probe {
            streams: Vec<StreamInfo>,
            format: ProbeFormat,
        }

        #[derive(Deserialize)]
        struct ProbeFormat {
            duration: Option<String>,
            start_time: Option<String>,
            bit_rate: Option<String>,
            #[serde(default)]
            tags: std::collections::BTreeMap<String, String>,
        }

        let mut command = Command::new(&self.tools.ffprobe);
        command.args([
            "-v", "error", "-show_entries",
            "format=duration,start_time,bit_rate:format_tags=shadowless_audio_layout:stream=index,codec_type,codec_name,width,height,channels,channel_layout,sample_rate,avg_frame_rate,bit_rate,start_time,duration:stream_tags=title,name,handler_name,language,duration:stream_disposition=attached_pic",
            "-of", "json",
        ]);
        input_options(&mut command, format);
        command.arg("-i").arg(source);
        let output = process::run(
            command,
            cancel,
            Duration::from_secs(15),
            process::read_probe,
            || {},
        )?;
        let mut probe: Probe = serde_json::from_slice(&output).map_err(MediaError::InvalidProbe)?;
        let duration = probe
            .format
            .duration
            .as_deref()
            .and_then(|value| value.parse::<f64>().ok())
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .filter(|duration| !duration.is_zero())
            .ok_or(MediaError::MissingDuration)?;
        let audio = || probe.streams.iter().filter(|stream| stream.kind == StreamKind::Audio);
        let audio_layout = probe.format.tags.iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(audio_layout::TAG))
            .and_then(|(_, tag)| AudioLayout::from_tag(tag))
            .filter(|layout| layout.streams.len() == audio().count() && audio().zip(&layout.streams).all(|(track, stream)| {
                let title = if format.input == "mov" { &track.tags.handler_name } else { &track.tags.title };
                title.as_deref() == Some(layout.title(stream))
            }));
        if let Some(layout) = &audio_layout {
            let audio = probe.streams.iter_mut().filter(|stream| stream.kind == StreamKind::Audio);
            for (track, stream) in audio.zip(&layout.streams) {
                track.layout_title = Some(layout.title(stream).into());
            }
        }
        Ok(ClipInfo {
            duration,
            streams: probe.streams,
            audio_layout,
            start_time: probe.format.start_time.as_deref()
                .and_then(|value| value.parse::<f64>().ok()).filter(|time| time.is_finite()).unwrap_or(0.0),
            bit_rate: probe.format.bit_rate.and_then(|value| value.parse().ok()),
        })
    }

    fn resolve(&self, source: &Path) -> Result<(PathBuf, Format), MediaError> {
        if source.components().any(|part| match part {
            Component::ParentDir => true,
            Component::Normal(name) if cfg!(windows) => name.to_string_lossy().contains(':'),
            _ => false,
        }) || (source.has_root() && !source.is_absolute())
            || (!source.is_absolute()
                && matches!(source.components().next(), Some(Component::Prefix(_))))
        {
            return Err(MediaError::InvalidSource(
                "Clip path must stay inside the clips directory",
            ));
        }
        let path = fs::canonicalize(self.clips_dir.join(source))?;
        if !path.starts_with(&self.clips_dir) || !fs::metadata(&path)?.is_file() {
            return Err(MediaError::InvalidSource(
                "Source must be a file inside the clips directory",
            ));
        }
        let format = Format::for_path(&path)?;
        Ok((path, format))
    }
}

#[derive(Clone, Copy)]
struct Format {
    input: &'static str,
    output: &'static str,
}

impl Format {
    fn for_path(path: &Path) -> Result<Self, MediaError> {
        let extension = path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or_default();
        let (input, output) = match extension.to_ascii_lowercase().as_str() {
            "mp4" => ("mov", "mp4"),
            "mov" => ("mov", "mov"),
            "mkv" => ("matroska", "matroska"),
            "webm" => ("matroska", "webm"),
            _ => {
                return Err(MediaError::InvalidSource(
                    "Clip must be MP4, MOV, MKV or WebM",
                ))
            }
        };
        Ok(Self { input, output })
    }
}

fn input_options(command: &mut Command, format: Format) {
    // Only self-contained clip demuxers are allowed. A renamed playlist or
    // concat manifest must never be able to open its own input paths.
    command.args(["-protocol_whitelist", "file", "-f", format.input]);
    if format.input == "mov" {
        command.args(["-enable_drefs", "0"]);
    }
}

fn replace_export(temporary: tempfile::TempPath, source: &Path) -> Result<(), MediaError> {
    temporary.persist(source).map_err(|e| {
        if e.error.kind() == io::ErrorKind::PermissionDenied || e.error.raw_os_error() == Some(32) {
            MediaError::InUse
        } else {
            MediaError::Io(e.error)
        }
    })
}

fn publish(
    mut temporary: tempfile::TempPath,
    source: &Path,
    suffix: &str,
    cancel: &CancellationToken,
) -> Result<PathBuf, MediaError> {
    cancel.check()?;
    fs::OpenOptions::new().write(true).open(&temporary)?.sync_all()?;
    let stem = source.file_stem().expect("supported clip has a stem");
    let extension = source.extension().expect("supported clip has an extension");
    for number in 1u64.. {
        cancel.check()?;
        let mut name = if stem.len() <= 200 {
            stem.to_owned()
        } else {
            OsString::from("clip")
        };
        name.push(suffix);
        if number > 1 {
            name.push(format!("_{number}"));
        }
        name.push(".");
        name.push(extension);
        let destination = source.with_file_name(name);
        match temporary.persist_noclobber(&destination) {
            Ok(()) => return Ok(destination),
            Err(error)
                if error.error.kind() == io::ErrorKind::AlreadyExists
                    || destination.symlink_metadata().is_ok() =>
            {
                temporary = error.path
            }
            Err(error) => return Err(error.error.into()),
        }
    }
    unreachable!("trim suffix exhausted")
}

#[cfg(test)]
mod overlap_tests {
    use super::StreamInfo;

    fn stream(start: Option<&str>, duration: Option<&str>) -> StreamInfo {
        let mut v = serde_json::json!({"index": 1, "codec_type": "audio"});
        if let Some(s) = start { v["start_time"] = s.into(); }
        if let Some(d) = duration { v["duration"] = d.into(); }
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn known_bounds_are_checked_independently() {
        // Review rc9fixrev #2: a track that starts after the cut is skipped even without a duration.
        assert!(!stream(Some("96.8"), None).overlaps(51.0, 80.0));
        assert!(stream(Some("60.0"), None).overlaps(51.0, 80.0));
        assert!(!stream(Some("0.0"), Some("40.0")).overlaps(51.0, 80.0));
        assert!(stream(Some("73.0"), Some("34.5")).overlaps(51.0, 80.0));
        assert!(stream(None, None).overlaps(51.0, 80.0));
    }
}
