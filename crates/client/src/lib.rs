//! Blocking local IPC client for Shadowless Core.

mod audio;
mod capture;
mod event;
mod markers;
mod recovery;
#[cfg(unix)]
#[path = "unix.rs"]
mod transport;
#[cfg(windows)]
#[path = "windows.rs"]
mod transport;

pub use audio::{
    AudioCapabilities, AudioCatalogEntry, AudioCatalogPage, AudioEntryKind, AudioEvent, AudioMeter,
    AudioPlan, AudioState, AudioTrack, AudioTrackSource, EffectiveAudio,
};
pub use capture::{ApplyError, CaptureCapabilities, CaptureCatalogEntry, CaptureCatalogPage, CaptureStorage, CaptureState, EffectiveCapture, EncoderDetails, WindowsCaptureCapabilities, WindowsGpu};
pub use contracts::{group_wire, Group, GroupIssue, GroupSet, SourceId, MAX_APPS_PER_GROUP, MAX_GROUPS};
pub use contracts::{parse_mic_noise_suppression, planned_tracks, AudioMode, PlannedTrack, Separation, ADVANCED_APP_AUDIO,
    AUDIO_EXCLUSIONS_ACK_REQUIRED, INPUT_OVERLAY, OWN_PLAYER_AUDIO_NAME};
pub use event::{AudioSourceState, CoreEvent};
pub use markers::MarkerAdded;
pub use recovery::{InsufficientSpace, RecoveryEntry, RecoveryPage, RecoveryPreview, RecoveryUsage, Retention};

/// Result of [Client::space].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpaceCheck {
    pub new_needed: u64,
    pub replace_needed: u64,
    pub free: u64,
}

/// Options of [Client::export]. `video_codec`: `h264|hevc`; `audio_codec`: `aac|opus`; empty = keep the original streams.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExportOptions {
    pub precise: bool,
    pub quick_copy: bool,
    pub merge_audio: bool,
    pub overwrite: bool,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub max_height: Option<u32>,
    pub video_kbps: Option<u32>,
    /// Export audio gain in tenths of a dB (-300..=120; 0 = unchanged): master, then one entry per selected track.
    pub master_gain_tenths_db: i16,
    pub track_gain_tenths_db: Vec<i16>,
    pub limiter: bool,
    pub audio_mode: AudioExportMode,
    pub group_gain_tenths_db: Vec<(String, i16)>,
    pub source_gain_tenths_db: Vec<(String, i16)>,
    pub muted_groups: Vec<String>,
    pub muted_sources: Vec<String>,
    pub confirm_destructive_audio: bool,
    /// Audio files added in Compose, on the clip's timeline.
    pub added_audio: Vec<ImportedAudioItem>,
}
pub use shadowless_media::composition::ImportedAudioItem;
pub use shadowless_media::{AudioExportMode, AudioLayout, ClipInfo, LayoutGroup, LayoutStream, Marker, MarkerFormat, StreamInfo, StreamKind};

impl ExportOptions {
    pub fn destroys_sources(&self) -> bool {
        self.audio_mode.destroys_sources()
    }

    fn append_audio_layout_options(&self, command: &mut String) {
        command.push_str(match self.audio_mode {
            AudioExportMode::Streams => "",
            AudioExportMode::Grouped => " amode=grouped",
            AudioExportMode::Individual => " amode=individual",
            AudioExportMode::SingleMix => " amode=mix",
        });
        for (field, gains) in [("ggain", &self.group_gain_tenths_db), ("sgain", &self.source_gain_tenths_db)] {
            if !gains.is_empty() {
                let list: Vec<_> = gains.iter().map(|(key, gain)| format!("{}:{gain}", escape(key))).collect();
                let _ = write!(command, " {field}={}", list.join(","));
            }
        }
        for (field, keys) in [("gmute", &self.muted_groups), ("smute", &self.muted_sources)] {
            if !keys.is_empty() {
                let list: Vec<_> = keys.iter().map(|key| escape(key)).collect();
                let _ = write!(command, " {field}={}", list.join(","));
            }
        }
        if self.confirm_destructive_audio {
            command.push_str(" confirm-audio");
        }
    }
}

use event::EventDecoder;
use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use transport::{Cancellation, Stream};

const LINE_LIMIT: usize = 4096; // Includes the newline, as in Core's command reader.
const EVENT_QUEUE: usize = 128;

/// Capabilities advertised by Core's control protocol.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub per_app_audio: bool,
    pub dynamic_audio_tracks: Option<u8>,
    pub game_capture: bool,
    pub recording: bool,
    /// Pause and resume in a standalone recording session.
    pub pause: bool,
    /// Start replay with an attachable recording output.
    pub combined: bool,
}

/// A clip in Core's library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryClip {
    /// Path relative to the clips root, using `/` for game folders.
    pub name: String,
    pub bytes: u64,
    pub modified_secs: u64,
    /// Folder name, or an empty string for a flat clip.
    pub game: String,
    pub mode: LibraryMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryMode {
    Recording,
    InstantReplay,
    Clip,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryPage {
    pub total: usize,
    pub next: Option<usize>,
    pub clips: Vec<LibraryClip>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShortcutRow {
    /// Action id: `toggle-overlay`, `save-replay`, `toggle-capture`, `pause-recording`.
    pub id: String,
    pub trigger: String,
    /// `pending`, `active`, `conflict` or `unassigned`.
    pub state: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShortcutStatus {
    pub backend: String,
    pub note: String,
    pub rows: Vec<ShortcutRow>,
    /// Activations delivered by the desktop portal / executed by Core since Core started.
    pub received: u64,
    pub executed: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioDevices {
    pub devices: Vec<(String, String)>,
    pub apps: Vec<String>,
}

/// Escapes a setting value (device id, application list entry) for `set_setting`.
pub fn escape_setting(text: &str) -> String {
    escape(text)
}

fn unescape(text: &str) -> Option<String> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            out.push(u8::from_str_radix(text.get(i + 1..i + 3)?, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn escape(name: &str) -> String {
    let mut escaped = String::new();
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-') {
            escaped.push(char::from(byte));
        } else {
            let _ = write!(escaped, "%{byte:02X}");
        }
    }
    escaped
}

/// An event receiver that owns the connection and its reader thread.
#[derive(Debug)]
pub struct Receiver<T> {
    events: mpsc::Receiver<T>,
    cancellation: Cancellation,
    reader: Option<JoinHandle<()>>,
}

impl<T> Deref for Receiver<T> {
    type Target = mpsc::Receiver<T>;

    fn deref(&self) -> &Self::Target {
        &self.events
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        self.cancellation.cancel();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

/// A connected control or overlay client.
#[derive(Debug)]
pub struct Client {
    stream: Option<BufReader<Stream>>,
    feed: Feed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Feed {
    Control,
    Subscribed,
    CaptureSubscribed,
    AudioSubscribed,
    Overlay,
}

impl Client {
    /// Connect to Core's control endpoint.
    pub fn connect(endpoint: &Path) -> io::Result<Self> {
        Self::open(endpoint, Feed::Control)
    }

    /// Connect to the overlay feed associated with a control endpoint.
    ///
    /// This feed starts with an overlay state snapshot, then emits JSON events.
    pub fn connect_overlay(control_endpoint: &Path) -> io::Result<Self> {
        Self::open(&overlay_endpoint(control_endpoint), Feed::Overlay)
    }

    /// Retry failed connections for two seconds, backing off from 25 to 250 ms.
    ///
    /// Only the connection is retried. Callers decide whether to reissue a command
    /// whose reply was lost.
    pub fn reconnect(endpoint: &Path) -> io::Result<Self> {
        Self::retry(endpoint, Feed::Control)
    }

    /// Retry connecting to the overlay feed with the same policy as [Self::reconnect].
    pub fn reconnect_overlay(control_endpoint: &Path) -> io::Result<Self> {
        Self::retry(&overlay_endpoint(control_endpoint), Feed::Overlay)
    }

    fn open(endpoint: &Path, feed: Feed) -> io::Result<Self> {
        Ok(Self {
            stream: Some(BufReader::new(Stream::connect(endpoint)?)),
            feed,
        })
    }

    fn retry(endpoint: &Path, feed: Feed) -> io::Result<Self> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut delay = Duration::from_millis(25);
        loop {
            match Self::open(endpoint, feed) {
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::NotFound | ErrorKind::ConnectionRefused | ErrorKind::WouldBlock
                    ) =>
                {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(err);
                    }
                    thread::sleep(delay.min(remaining));
                    delay = (delay * 2).min(Duration::from_millis(250));
                }
                result => return result,
            }
        }
    }

    /// Send one control command and return its reply, including any Core error text.
    ///
    /// After a successful raw `subscribe` request, use [Self::subscribe] to read events.
    pub fn request(&mut self, line: &str) -> io::Result<String> {
        if self.feed != Feed::Control {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "Requests require an unsubscribed Core control connection",
            ));
        }
        let limit = if line == "capture-overlays" || line.starts_with("capture-overlays set ") || line.starts_with("trim ") {
            contracts::OVERLAY_FRAME_LIMIT
        } else {
            LINE_LIMIT
        };
        if line.len() >= limit || line.contains(['\n', '\r']) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "Expected one Core command within the line limit",
            ));
        }
        // Drop a failed connection because its next reply may no longer match the next request.
        let mut stream = self
            .stream
            .take()
            .ok_or_else(|| io::Error::new(ErrorKind::NotConnected, "Core connection is closed"))?;
        let mut command = String::from(line);
        command.push('\n');
        stream.get_mut().write_all(command.as_bytes())?;
        let mut frame = Vec::new();
        if !read_frame_with_limit(&mut stream, &mut frame, limit)? {
            return Err(io::Error::new(
                ErrorKind::UnexpectedEof,
                "Core closed the connection before replying",
            ));
        }
        let reply =
            String::from_utf8(frame).map_err(|err| io::Error::new(ErrorKind::InvalidData, err))?;
        self.stream = Some(stream);
        if reply == "ok" {
            self.feed = match line {
                "subscribe" => Feed::Subscribed,
                "subscribe capture" => Feed::CaptureSubscribed,
                "subscribe audio" => Feed::AudioSubscribed,
                _ => self.feed,
            };
        }
        Ok(reply)
    }

    /// Start replay capture.
    pub fn start(&mut self) -> io::Result<()> {
        expect_ok(self.request("start")?)
    }

    /// Start a record-only session (pausable) instead of the replay buffer.
    pub fn start_recording(&mut self) -> io::Result<()> {
        expect_ok(self.request("start recording")?)
    }

    /// Start the replay buffer with the option to record regular clips alongside it.
    pub fn start_replay_and_recording(&mut self) -> io::Result<()> {
        expect_ok(self.request("start both")?)
    }

    /// Start or stop the regular recording of a replay-and-recording session.
    pub fn set_recording(&mut self, on: bool) -> io::Result<()> {
        expect_ok(self.request(if on { "record on" } else { "record off" })?)
    }

    /// Pause or resume a record-only session.
    pub fn set_paused(&mut self, paused: bool) -> io::Result<()> {
        expect_ok(self.request(if paused { "pause on" } else { "pause off" })?)
    }

    /// Stop capture.
    pub fn stop(&mut self) -> io::Result<()> {
        expect_ok(self.request("stop")?)
    }

    /// Ask Core to save a clip. A subsequent event reports completion.
    pub fn save(&mut self) -> io::Result<()> {
        expect_ok(self.request("save")?)
    }

    pub fn caps(&mut self) -> io::Result<Capabilities> {
        parse_capabilities(&self.request("caps")?)
    }

    /// One page of Core's clip library (newest first). `next` is the offset of the next
    /// page, or `None` after the last one.
    pub fn library_page(&mut self, offset: usize) -> io::Result<LibraryPage> {
        request_library_page(offset, |command| self.request(command))
    }

    /// Move a clip from Core's library to the Trash. `name` is a file name from `library_page`.
    pub fn delete_clip(&mut self, name: &str) -> io::Result<()> {
        expect_ok(self.request(&format!("delete {}", escape(name)))?)
    }

    /// Read duration and stream metadata for a file name from `library_page`.
    pub fn probe(&mut self, name: &str) -> io::Result<ClipInfo> {
        let reply = self.request(&format!("probe {}", escape(name)))?;
        check_error(&reply)?;
        let json = reply
            .strip_prefix("probe ")
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "Invalid Core probe reply"))?;
        serde_json::from_str(json).map_err(|err| io::Error::new(ErrorKind::InvalidData, err))
    }

    /// All keyframe times of a clip, fetched in pages so long recordings fit the line limit.
    pub fn keyframes_ms(&mut self, name: &str) -> io::Result<Vec<u64>> {
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum Reply {
            Page { keys: Vec<u64>, next: Option<usize> },
            // A Core without paging ignores the offset and sends the whole list.
            Whole(Vec<u64>),
        }
        let invalid = |err: &dyn std::fmt::Display| io::Error::new(ErrorKind::InvalidData, err.to_string());
        let mut keys = Vec::new();
        let mut offset = 0;
        loop {
            let reply = self.request(&format!("probe {} keyframes {offset}", escape(name)))?;
            check_error(&reply)?;
            let json = reply.strip_prefix("probe ").ok_or_else(|| invalid(&"Invalid Core keyframe reply"))?;
            match serde_json::from_str(json).map_err(|err| invalid(&err))? {
                Reply::Whole(all) => return Ok(all),
                Reply::Page { keys: page, next } => {
                    keys.extend(page);
                    match next {
                        None => return Ok(keys),
                        Some(next) if next > offset => offset = next,
                        Some(_) => return Err(invalid(&"Core keyframe pages did not advance")),
                    }
                }
            }
        }
    }

    /// Export a new clip and return its file name after Core publishes it.
    ///
    /// Bounds are in milliseconds. `None` preserves all audio streams and an empty slice
    /// exports video only. Other slices list absolute stream indices from [Self::probe].
    /// Use separate control connections for progress events and cancellation.
    pub fn trim(
        &mut self,
        name: &str,
        start_ms: u64,
        end_ms: u64,
        tracks: Option<&[u32]>,
    ) -> io::Result<String> {
        self.trim_mode(name, start_ms, end_ms, tracks, false)
    }

    /// Like [Self::trim]; `precise` re-encodes so the cut is frame-accurate (slower, new
    /// generation of the video), otherwise streams are copied from the preceding keyframe.
    /// Path of a cached JPEG of the clip at `at_ms` (generated on demand by Core).
    pub fn thumbnail(&mut self, name: &str, at_ms: u64, width: u32) -> io::Result<PathBuf> {
        let reply = self.request(&format!("thumb {} {at_ms} {width}", escape(name)))?;
        check_error(&reply)?;
        reply
            .strip_prefix("thumb ")
            .and_then(unescape)
            .map(PathBuf::from)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "Invalid Core thumb reply"))
    }

    /// The folder Core's library and new clips use right now (`None` = Core has no clips folder). The reply is
    /// percent-encoded like every other path on the wire, so any valid folder name keeps the framing intact.
    pub fn clips_dir(&mut self) -> io::Result<Option<PathBuf>> {
        let reply = self.request("clips-dir")?;
        check_error(&reply)?;
        match reply.strip_prefix("clips-dir") {
            Some("") => Ok(None),
            Some(rest) => rest
                .strip_prefix(' ')
                .and_then(unescape)
                .map(|path| Some(PathBuf::from(path)))
                .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "Invalid Core clips-dir reply")),
            None => Err(io::Error::new(ErrorKind::InvalidData, "Invalid Core clips-dir reply")),
        }
    }

    pub fn trim_mode(
        &mut self,
        name: &str,
        start_ms: u64,
        end_ms: u64,
        tracks: Option<&[u32]>,
        precise: bool,
    ) -> io::Result<String> {
        let mut command = format!("trim {} {start_ms} {end_ms}", escape(name));
        match tracks {
            None => {}
            Some([]) => command.push_str(" none"),
            Some(indices) => {
                command.push(' ');
                for (offset, index) in indices.iter().enumerate() {
                    if offset > 0 {
                        command.push(',');
                    }
                    let _ = write!(command, "{index}");
                }
            }
        }
        if precise {
            if tracks.is_none() {
                command.push_str(" all");
            }
            command.push_str(" precise");
        }
        let reply = self.request(&command)?;
        check_error(&reply)?;
        reply
            .strip_prefix("ok ")
            .filter(|name| !name.is_empty())
            .and_then(unescape)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "Invalid Core trim reply"))
    }

    /// Path of a cached PNG waveform of one audio stream (absolute FFmpeg stream index from `probe`).
    pub fn waveform(&mut self, name: &str, audio_stream: u32, width: u32, height: u32) -> io::Result<PathBuf> {
        let reply = self.request(&format!("waveform {} {audio_stream} {width} {height}", escape(name)))?;
        check_error(&reply)?;
        reply
            .strip_prefix("waveform ")
            .and_then(unescape)
            .map(PathBuf::from)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "Invalid Core waveform reply"))
    }

    /// The editor's export: [Self::trim_mode] plus output settings, one mixed audio track and replacing the original.
    /// With `overwrite` the returned name is `name` and the previous file is retained in recovery.
    pub fn export(
        &mut self,
        name: &str,
        start_ms: u64,
        end_ms: u64,
        tracks: Option<&[u32]>,
        options: &ExportOptions,
    ) -> io::Result<String> {
        self.export_to(name, start_ms, end_ms, tracks, options, options.overwrite.then_some("overwrite"))
    }

    /// Capacity pre-flight for the Save dialog: conservative bytes needed for a new file / for Replace original, and free bytes.
    pub fn space(&mut self, name: &str) -> io::Result<SpaceCheck> {
        let reply = self.request(&format!("space {}", escape(name)))?;
        check_error(&reply)?;
        let bad = || io::Error::new(ErrorKind::InvalidData, "Invalid Core space reply");
        let rest = reply.strip_prefix("space ").ok_or_else(bad)?;
        let get = |key: &str| -> Option<u64> {
            rest.split_ascii_whitespace().find_map(|f| f.strip_prefix(key)?.strip_prefix('=')?.parse().ok())
        };
        Ok(SpaceCheck {
            new_needed: get("new").ok_or_else(bad)?,
            replace_needed: get("replace").ok_or_else(bad)?,
            free: get("free").ok_or_else(bad)?,
        })
    }

    /// Replace the source at its original path and keep its previous bytes in recovery.
    pub fn replace(
        &mut self,
        name: &str,
        start_ms: u64,
        end_ms: u64,
        tracks: Option<&[u32]>,
        options: &ExportOptions,
    ) -> io::Result<String> {
        self.export_to(name, start_ms, end_ms, tracks, options, Some("replace"))
    }

    fn export_to(
        &mut self,
        name: &str,
        start_ms: u64,
        end_ms: u64,
        tracks: Option<&[u32]>,
        options: &ExportOptions,
        destination: Option<&str>,
    ) -> io::Result<String> {
        let mut command = format!("trim {} {start_ms} {end_ms}", escape(name));
        match tracks {
            None => command.push_str(" all"),
            Some([]) => command.push_str(" none"),
            Some(indices) => {
                command.push(' ');
                let list: Vec<String> = indices.iter().map(u32::to_string).collect();
                command.push_str(&list.join(","));
            }
        }
        command.push_str(if options.quick_copy { " quick-copy" } else if options.precise { " precise" } else { " fast" });
        if options.merge_audio {
            command.push_str(" merge");
        }
        if let Some(destination) = destination {
            let _ = write!(command, " {destination}");
        }
        for (key, value) in [("vcodec", options.video_codec.clone()), ("acodec", options.audio_codec.clone()),
            ("height", options.max_height.map(|v| v.to_string())), ("kbps", options.video_kbps.map(|v| v.to_string()))] {
            if let Some(value) = value {
                // Values come from the UI's fixed lists; keep the wire safe regardless.
                if !value.bytes().all(|b| b.is_ascii_alphanumeric()) {
                    return Err(io::Error::new(ErrorKind::InvalidInput, "Invalid export option"));
                }
                let _ = write!(command, " {key}={value}");
            }
        }
        if options.master_gain_tenths_db != 0 {
            let _ = write!(command, " gain={}", options.master_gain_tenths_db);
        }
        if options.track_gain_tenths_db.iter().any(|&g| g != 0) {
            let list: Vec<String> = options.track_gain_tenths_db.iter().map(i16::to_string).collect();
            let _ = write!(command, " tgain={}", list.join(","));
        }
        if options.limiter {
            command.push_str(" limiter");
        }
        for item in &options.added_audio {
            let path = item.source_path.to_str().ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "Invalid audio file name"))?;
            let out = item.out_trim_ms.map_or_else(|| "-".to_owned(), |out| out.to_string());
            let _ = write!(command, " add={}:{}:{}:{out}:{:.4}:{}:{}", escape(path), item.timeline_start_ms, item.in_trim_ms,
                item.volume, item.fade_in_ms, item.fade_out_ms);
        }
        options.append_audio_layout_options(&mut command);
        let reply = self.request(&command)?;
        check_error(&reply)?;
        reply
            .strip_prefix("ok ")
            .filter(|name| !name.is_empty())
            .and_then(unescape)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "Invalid Core export reply"))
    }

    /// Join 2 to 16 clips (same codecs and size) into a new `_merged` clip; progress and the
    /// outcome use the trim events. Returns the new clip name.
    pub fn merge(&mut self, names: &[&str]) -> io::Result<String> {
        let mut command = String::from("merge");
        for name in names {
            command.push(' ');
            command.push_str(&escape(name));
        }
        let reply = self.request(&command)?;
        check_error(&reply)?;
        reply
            .strip_prefix("ok ")
            .filter(|name| !name.is_empty())
            .and_then(unescape)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "Invalid Core merge reply"))
    }

    /// Request cancellation of the active trim. Its terminal event reports the outcome.
    pub fn cancel_trim(&mut self) -> io::Result<()> {
        expect_ok(self.request("cancel-trim")?)
    }

    /// Read Core-owned settings as `(key, value)` pairs.
    pub fn settings(&mut self) -> io::Result<Vec<(String, String)>> {
        let reply = self.request("settings")?;
        settings_reply(&reply, "settings")
    }

    /// Audio devices `(id, label)` and running audio applications the recorder can capture.
    pub fn audio_devices(&mut self) -> io::Result<AudioDevices> {
        let reply = self.request("audio-devices")?;
        check_error(&reply)?;
        let fields = reply.strip_prefix("audio-devices").ok_or_else(|| {
            io::Error::new(ErrorKind::InvalidData, "Invalid Core audio-devices reply")
        })?;
        let mut out = AudioDevices::default();
        for field in fields.split_ascii_whitespace() {
            if let Some(device) = field.strip_prefix("dev=") {
                if let Some((id, label)) = device.split_once('|') {
                    if let (Some(id), Some(label)) = (unescape(id), unescape(label)) {
                        out.devices.push((id, label));
                    }
                }
            } else if let Some(app) = field.strip_prefix("app=").and_then(unescape) {
                out.apps.push(app);
            }
        }
        Ok(out)
    }

    /// Global shortcut status: backend (`portal`, `portal+hyprland`, `none`), one row per action.
    pub fn shortcuts(&mut self) -> io::Result<ShortcutStatus> {
        let reply = self.request("shortcuts")?;
        check_error(&reply)?;
        let fields = reply.strip_prefix("shortcuts ").ok_or_else(|| {
            io::Error::new(ErrorKind::InvalidData, "Invalid Core shortcuts reply")
        })?;
        let mut parts = fields.split_ascii_whitespace();
        let mut out = ShortcutStatus { backend: parts.next().unwrap_or("none").into(), ..Default::default() };
        for field in parts {
            let Some((key, value)) = field.split_once('=') else { continue };
            if key == "received" {
                out.received = value.parse().unwrap_or(0);
            } else if key == "executed" {
                out.executed = value.parse().unwrap_or(0);
            } else if key == "note" {
                out.note = unescape(value).unwrap_or_default();
            } else if let Some((trigger, state)) = value.rsplit_once(',') {
                out.rows.push(ShortcutRow {
                    id: key.into(),
                    trigger: unescape(trigger).unwrap_or_default(),
                    state: state.into(),
                });
            }
        }
        Ok(out)
    }

    /// Change one Core-owned setting. Core validates and persists it.
    pub fn set_setting(&mut self, key: &str, value: &str) -> io::Result<()> {
        if key.contains(char::is_whitespace) || value.contains(char::is_whitespace) {
            return Err(io::Error::new(ErrorKind::InvalidInput, "setting contains whitespace"));
        }
        expect_ok(self.request(&format!("set {key} {value}"))?)
    }

    pub fn capture_overlays(&mut self) -> io::Result<OverlayScene> {
        let reply = self.request("capture-overlays")?;
        let json = reply.strip_prefix("capture-overlays ").ok_or_else(|| io::Error::other(reply.clone()))?;
        serde_json::from_str(json).map_err(io::Error::other)
    }

    pub fn set_capture_overlays(&mut self, scene: &contracts::OverlayScene) -> io::Result<Option<String>> {
        let json = serde_json::to_string(scene).map_err(io::Error::other)?;
        let reply = self.request(&format!("capture-overlays set {json}"))?;
        if let Some(warning) = reply.strip_prefix("saved ") {
            return Ok(Some(warning.into()));
        }
        expect_ok(reply).map(|()| None)
    }

    /// Toggle overlay interaction. Updates appear on the overlay feed.
    pub fn set_interactive(&mut self, on: bool) -> io::Result<()> {
        expect_ok(self.request(if on {
            "interactive on"
        } else {
            "interactive off"
        })?)
    }

    /// Receive events on one reader thread. Dropping the receiver closes the connection.
    ///
    /// A control subscription starts with live updates only. An overlay subscription
    /// starts with a snapshot. EOF, a framing error, or a full event queue disconnects
    /// the receiver once any queued events have been read.
    pub fn subscribe(mut self) -> io::Result<Receiver<CoreEvent>> {
        if self.feed == Feed::Control {
            expect_ok(self.request("subscribe")?)?;
        }
        if self.feed == Feed::CaptureSubscribed {
            return Err(io::Error::new(ErrorKind::InvalidInput, "Expected the control or overlay event feed"));
        }
        let mut decoder = EventDecoder::default();
        self.read_events(move |frame, send| {
            match std::str::from_utf8(frame) {
                Ok(line) => decoder.emit(line, |event| send.try_send(event)),
                Err(_) => send.try_send(CoreEvent::Other(String::from_utf8_lossy(frame).into_owned())),
            }.is_ok()
        })
    }

    fn read_events<T: Send + 'static>(
        mut self,
        mut emit: impl FnMut(&[u8], &mpsc::SyncSender<T>) -> bool + Send + 'static,
    ) -> io::Result<Receiver<T>> {
        let mut stream = self
            .stream
            .take()
            .ok_or_else(|| io::Error::new(ErrorKind::NotConnected, "Core connection is closed"))?;
        let cancellation = stream.get_mut().cancellation()?;
        let (send, events) = mpsc::sync_channel(EVENT_QUEUE);
        let reader = thread::Builder::new()
            .name("shadowless-client".into())
            .spawn(move || {
                let mut frame = Vec::new();
                while let Ok(true) = read_frame(&mut stream, &mut frame) {
                    if !emit(&frame, &send) {
                        break;
                    }
                }
            })?;
        Ok(Receiver {
            events,
            cancellation,
            reader: Some(reader),
        })
    }
}

pub use contracts::{OverlayLayer, OverlayScene};

fn overlay_endpoint(control: &Path) -> PathBuf {
    let mut endpoint = control.as_os_str().to_owned();
    endpoint.push(transport::OVERLAY_SUFFIX);
    endpoint.into()
}

fn parse_capabilities(reply: &str) -> io::Result<Capabilities> {
    check_error(reply)?;
    let invalid = || io::Error::new(ErrorKind::InvalidData, "Invalid Core capabilities reply");
    let mut fields = reply.split_ascii_whitespace();
    if fields.next() != Some("caps") {
        return Err(invalid());
    }
    let mut per_app_audio = None;
    let mut tracks = None;
    let mut game = None;
    let mut caps = Capabilities::default();
    for field in fields {
        match field.split_once('=') {
            Some(("per_app_audio", value)) => per_app_audio = value.parse::<bool>().ok(),
            Some(("tracks", "None")) => tracks = Some(None),
            Some(("tracks", value)) => {
                let value = value
                    .strip_prefix("Some(")
                    .and_then(|value| value.strip_suffix(')'))
                    .and_then(|value| value.parse::<u8>().ok())
                    .ok_or_else(invalid)?;
                tracks = Some(Some(value));
            }
            Some(("game", value)) => game = value.parse::<bool>().ok(),
            Some(("recording", value)) => caps.recording = value == "true",
            Some(("pause", value)) => caps.pause = value == "true",
            Some(("combined", value)) => caps.combined = value == "true",
            _ => {}
        }
    }
    caps.per_app_audio = per_app_audio.ok_or_else(invalid)?;
    caps.dynamic_audio_tracks = tracks.ok_or_else(invalid)?;
    caps.game_capture = game.ok_or_else(invalid)?;
    Ok(caps)
}

fn settings_reply(reply: &str, command: &str) -> io::Result<Vec<(String, String)>> {
    check_error(reply)?;
    let fields = reply.strip_prefix(command).ok_or_else(|| {
        io::Error::new(ErrorKind::InvalidData, "Invalid Core settings reply")
    })?;
    Ok(fields
        .split_ascii_whitespace()
        .filter_map(|f| f.split_once('='))
        .map(|(key, value)| (key.into(), value.into()))
        .collect())
}

fn expect_ok(reply: String) -> io::Result<()> {
    check_error(&reply)?;
    if reply == "ok" {
        Ok(())
    } else {
        Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("Unexpected Core reply: {reply}"),
        ))
    }
}

fn request_library_page(offset: usize, mut request: impl FnMut(&str) -> io::Result<String>) -> io::Result<LibraryPage> {
    let command = format!("library-games {offset}");
    let mut reply = request(&command)?;
    if reply == format!("err Unsupported({:?})", format!("unknown command {command}")) {
        reply = request(&format!("library {offset}"))?;
    }
    parse_library_page(&reply)
}

fn parse_library_page(reply: &str) -> io::Result<LibraryPage> {
    check_error(reply)?;
    let invalid = || io::Error::new(ErrorKind::InvalidData, "Invalid Core library reply");
    let mut fields = reply.split(' ');
    if fields.next() != Some("library") {
        return Err(invalid());
    }
    let total = fields.next().and_then(|f| f.strip_prefix("total=")?.parse().ok()).ok_or_else(invalid)?;
    let next = match fields.next().and_then(|f| f.strip_prefix("next=")).ok_or_else(invalid)? {
        "end" => None,
        n => Some(n.parse().map_err(|_| invalid())?),
    };
    let mut clips = Vec::new();
    for item in fields.filter(|f| !f.is_empty()) {
        let mut parts = item.split(':');
        let bytes = parts.next().and_then(|part| part.parse().ok()).ok_or_else(invalid)?;
        let modified_secs = parts.next().and_then(|part| part.parse().ok()).ok_or_else(invalid)?;
        let name = parts.next().and_then(unescape).ok_or_else(invalid)?;
        let (game, mode) = match (parts.next(), parts.next(), parts.next()) {
            (Some(mode), game, None) => {
                let mode = match mode {
                    "recording" => LibraryMode::Recording,
                    "replay" => LibraryMode::InstantReplay,
                    "clip" => LibraryMode::Clip,
                    _ => return Err(invalid()),
                };
                // The game is the first component of the relative path; an explicit field (older Core) must agree.
                let derived = name.split_once('/').map_or("", |(game, _)| game).to_owned();
                let game = match game {
                    Some(game) => unescape(game).ok_or_else(invalid)?,
                    None => derived,
                };
                (game, mode)
            }
            (None, None, None) => {
                let (game, file) = name.split_once('/').unwrap_or(("", &name));
                let starts_with = |prefix: &str| {
                    file.get(..prefix.len()).is_some_and(|start| start.eq_ignore_ascii_case(prefix))
                };
                let mode = if starts_with("Recording_") {
                    LibraryMode::Recording
                } else if starts_with("Replay_") {
                    LibraryMode::InstantReplay
                } else {
                    LibraryMode::Clip
                };
                (game.to_owned(), mode)
            }
            _ => return Err(invalid()),
        };
        clips.push(LibraryClip { name, bytes, modified_secs, game, mode });
    }
    Ok(LibraryPage { total, next, clips })
}

fn check_error(reply: &str) -> io::Result<()> {
    match reply.strip_prefix("err ") {
        // `err busy <text>`: the worker slot of that kind is taken. A structured code (not the wording) tells callers to
        // retry later: it surfaces as `ErrorKind::WouldBlock` with the human text as the message.
        Some(error) => Err(match (error.strip_prefix("busy "), recovery::space_error(error)) {
            (Some(text), _) => io::Error::new(ErrorKind::WouldBlock, text.to_owned()),
            (None, Some(space)) => io::Error::new(ErrorKind::StorageFull, space),
            (None, None) => io::Error::other(error.to_owned()),
        }),
        None => Ok(()),
    }
}

fn read_frame(reader: &mut impl BufRead, frame: &mut Vec<u8>) -> io::Result<bool> {
    read_frame_with_limit(reader, frame, LINE_LIMIT)
}

fn read_frame_with_limit(reader: &mut impl BufRead, frame: &mut Vec<u8>, limit: usize) -> io::Result<bool> {
    frame.clear();
    reader
        .take((limit + 1) as u64)
        .read_until(b'\n', frame)?;
    if frame.is_empty() {
        return Ok(false);
    }
    if frame.len() > limit || frame.pop() != Some(b'\n') {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "Invalid Core line framing",
        ));
    }
    if frame.last() == Some(&b'\r') {
        frame.pop();
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    #[test]
    fn recording_capabilities_require_explicit_advertisement() {
        let legacy = "caps per_app_audio=true tracks=Some(6) game=false";
        let caps = parse_capabilities(legacy).unwrap();
        assert_eq!((caps.recording, caps.pause, caps.combined), (false, false, false));
        let caps = parse_capabilities(&format!("{legacy} recording=true pause=false combined=true")).unwrap();
        assert_eq!((caps.recording, caps.pause, caps.combined), (true, false, true));
        let caps = parse_capabilities(&format!("{legacy} recording=true pause=true combined=false")).unwrap();
        assert_eq!((caps.recording, caps.pause, caps.combined), (true, true, false));
    }

    #[test]
    fn audio_layout_options_and_probe_json_are_backwards_compatible() {
        let mut command = String::new();
        ExportOptions::default().append_audio_layout_options(&mut command);
        assert!(command.is_empty());
        ExportOptions {
            audio_mode: AudioExportMode::SingleMix,
            group_gain_tenths_db: vec![("game".into(), 30)],
            source_gain_tenths_db: vec![("app:β,;+%".into(), -60)],
            muted_groups: vec!["pc".into()],
            muted_sources: vec!["app:β,;+%".into(), "mic".into()],
            confirm_destructive_audio: true,
            ..Default::default()
        }.append_audio_layout_options(&mut command);
        assert_eq!(command, " amode=mix ggain=game:30 sgain=app%3A%CE%B2%2C%3B%2B%25:-60 gmute=pc smute=app%3A%CE%B2%2C%3B%2B%25,mic confirm-audio");

        let old: ClipInfo = serde_json::from_str(r#"{"duration":{"secs":1,"nanos":0},"streams":[]}"#).unwrap();
        assert_eq!(old.audio_layout, None);
        let tagged: ClipInfo = serde_json::from_str(r#"{
            "duration":{"secs":1,"nanos":0},
            "streams":[{"index":3,"codec_type":"audio","codec_name":"aac","layout_title":"Game"}],
            "audio_layout":{"version":1,"groups":[{"id":"game","name":"Game","individual":false}],
                            "streams":[{"audio_index":0,"group_id":"game","sources":["app:One","app:Two"]}]}
        }"#).unwrap();
        assert_eq!(tagged.streams[0].title(), Some("Game"));
        assert_eq!(tagged.audio_layout.unwrap().streams[0].sources, ["app:One", "app:Two"]);
    }

    #[test]
    fn a_busy_reply_is_a_would_block_error_with_the_human_text() {
        let error = check_error("err busy A trim is already running").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::WouldBlock);
        assert_eq!(error.to_string(), "A trim is already running");
        assert_eq!(check_error("err Unsupported").unwrap_err().kind(), ErrorKind::Other);
        assert!(check_error("ok").is_ok());
    }

    use super::*;
    use std::io::Cursor;

    #[test]
    fn library_page_falls_back_to_the_same_offset_on_an_older_core() {
        let mut commands = Vec::new();
        let page = request_library_page(4, |command| {
            commands.push(command.to_owned());
            Ok(match command {
                "library-games 4" => r#"err Unsupported("unknown command library-games 4")"#,
                "library 4" => "library total=5 next=end 8:42:Arcade%2FReplay_x.mp4",
                _ => panic!("Unexpected command {command}"),
            }.to_owned())
        }).unwrap();
        assert_eq!(commands, ["library-games 4", "library 4"]);
        assert_eq!((page.total, page.next), (5, None));
        assert_eq!(page.clips[0].game, "Arcade");
        assert_eq!(page.clips[0].mode, LibraryMode::InstantReplay);
    }

    #[test]
    fn library_payloads_decode_with_or_without_metadata() {
        let legacy = "library total=3 next=2 12:3:Replay_flat.mp4 24:5:%E6%98%9F%20%25%2FrEcOrDiNg_x.mp4";
        let extended = "library total=3 next=2 12:3:Replay_flat.mp4:replay: 24:5:%E6%98%9F%20%25%2FrEcOrDiNg_x.mp4:recording:%E6%98%9F%20%25";
        let page = parse_library_page(legacy).unwrap();
        assert_eq!(page, parse_library_page(extended).unwrap());
        assert_eq!((page.total, page.next), (3, Some(2)));
        assert_eq!(page.clips[0].name, "Replay_flat.mp4");
        assert_eq!(page.clips[0].mode, LibraryMode::InstantReplay);
        assert!(page.clips[0].game.is_empty());
        assert_eq!(page.clips[1].name, "星 %/rEcOrDiNg_x.mp4");
        assert_eq!(page.clips[1].game, "星 %");
        assert_eq!(page.clips[1].mode, LibraryMode::Recording);
        assert_eq!(
            parse_library_page("library total=1 next=end 1:2:Recording_Game%2FInstant.mp4").unwrap().clips[0].mode,
            LibraryMode::Clip,
        );
        // `:clip` without a game is the compact form now; unknown modes and bad escapes stay invalid.
        assert_eq!(parse_library_page("library total=1 next=end 1:2:odd.mp4:clip").unwrap().clips[0].game, "");
        for row in ["1:2:odd.mp4:future:", "1:2:odd.mp4:clip:%GG", "1:2:odd.mp4:future"] {
            assert!(parse_library_page(&format!("library total=1 next=end {row}")).is_err());
        }
    }

    #[test]
    fn framing_preserves_buffered_events_and_limits_reads() {
        let mut lines = b"ok\r\nevent recording true\n".to_vec();
        lines.extend(std::iter::repeat_n(b'x', LINE_LIMIT - 1));
        lines.push(b'\n');
        lines.extend(std::iter::repeat_n(b'x', LINE_LIMIT * 2));
        let mut reader = BufReader::new(Cursor::new(lines));
        let mut bytes = Vec::new();
        assert!(read_frame(&mut reader, &mut bytes).unwrap());
        assert_eq!(bytes, b"ok");
        assert!(read_frame(&mut reader, &mut bytes).unwrap());
        assert_eq!(bytes, b"event recording true");
        assert!(read_frame(&mut reader, &mut bytes).unwrap());
        assert_eq!(bytes.len(), LINE_LIMIT - 1);
        assert_eq!(
            read_frame(&mut reader, &mut bytes).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(bytes.len(), LINE_LIMIT + 1);
    }

    #[test]
    fn framing_distinguishes_clean_eof_from_a_truncated_line() {
        let mut frame = Vec::new();
        assert!(!read_frame(&mut Cursor::new(b""), &mut frame).unwrap());
        assert_eq!(
            read_frame(&mut Cursor::new(b"ok"), &mut frame)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );
    }
}
