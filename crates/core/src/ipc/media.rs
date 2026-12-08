//! Media commands use percent-escaped library names. Probe replies carry `ClipInfo` JSON;
//! trim replies carry `ok <escaped-name>` after publication. Progress and terminal events
//! go to control subscribers. One trim runs at a time and survives a requester disconnect.

use super::{ClientId, Core, Feed, Inbox, Message, LINE_LIMIT};
use crate::library::{self, escape};
use shadowless_media::{
    AudioCodec, AudioSelection, CancellationToken, Destination, ExportRequest, ExportSettings, MediaService, ToolPaths,
    TrimMode, TrimRequest, VideoCodec,
};
use std::path::{Path, PathBuf};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub(in crate::ipc) enum Kind {
    Probe,
    Trim,
    Thumb,
    Waveform,
}

enum Operation {
    Probe,
    Thumb { at: Duration, width: u32 },
    Waveform { stream: u32, width: u32, height: u32 },
    Merge(Vec<String>),
    Trim {
        start: Duration,
        end: Duration,
        tracks: Option<Vec<u32>>,
        mode: TrimMode,
        settings: ExportSettings,
        merge_audio: bool,
        overwrite: bool,
    },
}

impl Operation {
    fn parse(kind: Kind, mut fields: std::str::SplitAsciiWhitespace<'_>) -> Option<Self> {
        let operation = match kind {
            Kind::Probe => Self::Probe,
            Kind::Thumb => {
                let at = Duration::from_millis(fields.next()?.parse().ok()?);
                let width = fields.next().map_or(Some(160), |w| w.parse().ok())?;
                Self::Thumb { at, width }
            }
            Kind::Waveform => {
                let stream = fields.next()?.parse().ok()?;
                let width = fields.next()?.parse().ok()?;
                let height = fields.next().map_or(Some(48), |h| h.parse().ok())?;
                Self::Waveform { stream, width, height }
            }
            Kind::Trim => {
                let start = fields.next()?.parse().ok()?;
                let end = fields.next()?.parse().ok()?;
                let (mut tracks, mut mode) = (None, None);
                let (mut settings, mut merge_audio, mut overwrite) = (ExportSettings::default(), false, false);
                // After the range: an optional track list, an optional mode, and export options in any order.
                for token in fields.by_ref() {
                    match token {
                        "all" | "none" if tracks.is_none() => tracks = Some(if token == "none" { Some(Vec::new()) } else { None }),
                        "fast" | "precise" if mode.is_none() => mode = Some(if token == "fast" { TrimMode::Fast } else { TrimMode::Precise }),
                        "merge" if !merge_audio => merge_audio = true,
                        "overwrite" if !overwrite => overwrite = true,
                        _ => {
                            if let Some((key, value)) = token.split_once('=') {
                                match key {
                                    "vcodec" if settings.video_codec.is_none() => settings.video_codec = Some(match value {
                                        "h264" => VideoCodec::H264,
                                        "hevc" => VideoCodec::Hevc,
                                        _ => return None,
                                    }),
                                    "acodec" if settings.audio_codec.is_none() => settings.audio_codec = Some(match value {
                                        "aac" => AudioCodec::Aac,
                                        "opus" => AudioCodec::Opus,
                                        _ => return None,
                                    }),
                                    "height" if settings.max_height.is_none() => settings.max_height = Some(value.parse().ok()?),
                                    "kbps" if settings.video_kbps.is_none() => settings.video_kbps = Some(value.parse().ok()?),
                                    _ => return None,
                                }
                            } else if tracks.is_none() {
                                tracks = Some(Some(token.split(',').map(str::parse).collect::<Result<_, _>>().ok()?));
                            } else {
                                return None;
                            }
                        }
                    }
                }
                Self::Trim {
                    start: Duration::from_millis(start),
                    end: Duration::from_millis(end),
                    tracks: tracks.flatten(),
                    mode: mode.unwrap_or_default(),
                    settings,
                    merge_audio,
                    overwrite,
                }
            }
        };
        fields.next().is_none().then_some(operation)
    }
}

struct Worker {
    owner: ClientId,
    cancel: CancellationToken,
    thread: JoinHandle<()>,
}

#[derive(Default)]
pub(super) struct Workers {
    probe: Option<Worker>,
    trim: Option<Worker>,
    thumb: Option<Worker>,
    waveform: Option<Worker>,
    pub(super) tools: ToolPaths,
}

impl Workers {
    fn slot(&mut self, kind: Kind) -> &mut Option<Worker> {
        match kind {
            Kind::Probe => &mut self.probe,
            Kind::Trim => &mut self.trim,
            Kind::Thumb => &mut self.thumb,
            Kind::Waveform => &mut self.waveform,
        }
    }

    pub(super) fn pending(&self, client: ClientId) -> bool {
        [&self.probe, &self.trim, &self.thumb, &self.waveform]
            .into_iter()
            .flatten()
            .any(|job| job.owner == client)
    }

    pub(super) fn disconnected(&self, client: ClientId) {
        for job in [&self.probe, &self.thumb, &self.waveform].into_iter().flatten().filter(|job| job.owner == client) {
            job.cancel.cancel();
        }
    }

    pub(super) fn cancel(&self) {
        for job in [&self.probe, &self.trim, &self.thumb, &self.waveform].into_iter().flatten() {
            job.cancel.cancel();
        }
    }

    pub(super) fn join(self) {
        for job in [self.probe, self.trim, self.thumb, self.waveform].into_iter().flatten() {
            let _ = job.thread.join();
        }
    }
}

impl Core {
    pub(super) fn media_input(&mut self, id: ClientId, line: &str) -> bool {
        let mut fields = line.split_ascii_whitespace();
        let kind = match fields.next() {
            Some("probe") => Kind::Probe,
            Some("trim") => Kind::Trim,
            Some("thumb") => Kind::Thumb,
            Some("waveform") => Kind::Waveform,
            Some("cancel-trim") => {
                if fields.next().is_some() {
                    self.reply(id, "err usage: cancel-trim".into());
                } else {
                    if let Some(job) = &self.media.trim {
                        job.cancel.cancel();
                    }
                    self.reply(id, "ok".into());
                }
                return true;
            }
            Some("merge") => {
                let names: Option<Vec<String>> = fields.map(clip_name).collect();
                let result = match names {
                    Some(names) if (2..=16).contains(&names.len()) => {
                        let first = names[0].clone();
                        self.start_media(id, Kind::Trim, first, Operation::Merge(names))
                    }
                    _ => Err("usage: merge <escaped-name> <escaped-name> ... (2 to 16 clips)"),
                };
                if let Err(reason) = result {
                    self.reply(id, format!("err {reason}"));
                }
                return true;
            }
            _ => return false,
        };
        let result = (|| {
            let name = fields
                .next()
                .and_then(clip_name)
                .ok_or("Invalid clip name")?;
            let operation = Operation::parse(kind, fields).ok_or(match kind {
                Kind::Probe => "usage: probe <escaped-name>",
                Kind::Trim => "usage: trim <escaped-name> <start_ms> <end_ms> [all|none|index,...] [fast|precise] [merge] [overwrite] [vcodec=h264|hevc] [acodec=aac|opus] [height=N] [kbps=N]",
                Kind::Waveform => "usage: waveform <escaped-name> <audio_stream> <width> [height]",
                Kind::Thumb => "usage: thumb <escaped-name> <at_ms> [width]",
            })?;
            self.start_media(id, kind, name, operation)
        })();
        if let Err(reason) = result {
            self.reply(id, format!("err {reason}"));
        }
        true
    }

    fn start_media(
        &mut self,
        id: ClientId,
        kind: Kind,
        name: String,
        operation: Operation,
    ) -> Result<(), &'static str> {
        let dir = self.clips_dir.clone().ok_or("Unsupported")?;
        let tools = self.media.tools.clone();
        let slot = self.media.slot(kind);
        if slot.is_some() {
            return Err(match kind {
                Kind::Probe => "A probe is already running",
                Kind::Trim => "A trim is already running",
                Kind::Thumb => "A thumbnail is already being generated",
                Kind::Waveform => "A waveform is already being generated",
            });
        }
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let inbox = self.sender.clone();
        let thread = thread::Builder::new()
            .name("shadowless-core-media".into())
            .spawn(move || {
                let result = run(dir, tools, &name, operation, &token, &inbox);
                let _ = inbox.send(Message::MediaFinished(kind, result));
            })
            .map_err(|_| "Could not start media worker")?;
        *slot = Some(Worker {
            owner: id,
            cancel,
            thread,
        });
        if matches!(kind, Kind::Trim) {
            self.broadcast(Feed::Control, "event trim-progress 0");
        }
        Ok(())
    }

    pub(super) fn finish_media(&mut self, kind: Kind, result: Result<String, String>) -> ClientId {
        let job = self.media.slot(kind).take().expect("active media worker");
        let reply = match (kind, result) {
            (Kind::Probe, Ok(json)) => format!("probe {json}"),
            (Kind::Thumb, Ok(path)) => format!("thumb {path}"),
            (Kind::Waveform, Ok(path)) => format!("waveform {path}"),
            (Kind::Trim, Ok(name)) => {
                self.broadcast(Feed::Control, "event trim-progress 100");
                self.broadcast(Feed::Control, &format!("event trim-done {name}"));
                self.broadcast(Feed::Control, "event library-changed");
                self.overlay_toast("export", "Export complete", &crate::library::unescape(&name).unwrap_or(name.clone()));
                format!("ok {name}")
            }
            (kind, Err(reason)) => {
                if matches!(kind, Kind::Trim) {
                    self.broadcast(Feed::Control, &format!("event trim-failed {reason}"));
                }
                format!("err {reason}")
            }
        };
        self.reply(job.owner, reply);
        job.owner
    }
}

fn clip_name(escaped: &str) -> Option<String> {
    if !escaped.bytes().all(|b| library::token_byte(b) || matches!(b, b'%' | b'/')) {
        return None;
    }
    library::unescape(escaped)
}

fn export_name(root: &Path, output: &Path) -> Option<String> {
    let relative = output.strip_prefix(root).ok()?;
    let parts: Option<Vec<_>> = relative.iter().map(|part| part.to_str()).collect();
    let name = parts?.join("/");
    Some(escape(&name))
}

fn run(
    dir: PathBuf,
    tools: ToolPaths,
    name: &str,
    operation: Operation,
    cancel: &CancellationToken,
    inbox: &Inbox,
) -> Result<String, String> {
    let result = (|| -> Result<String, Box<dyn std::error::Error>> {
        let root = std::fs::canonicalize(dir)?;
        let service = MediaService::new(&root, tools)?;
        if let Operation::Merge(names) = &operation {
            let resolved = names
                .iter()
                .map(|name| library::resolve_clip(&root, name))
                .collect::<std::io::Result<Vec<_>>>()?;
            let paths: Vec<_> = resolved.iter().map(PathBuf::as_path).collect();
            let mut last = 0;
            let mut reported = Instant::now();
            let output = service.merge(&paths, cancel, |fraction| {
                let percent = (fraction * 100.0) as u8;
                if percent > last
                    && percent < 100
                    && reported.elapsed() >= Duration::from_millis(100)
                    && inbox.try_send(Message::TrimProgress(percent)).is_ok()
                {
                    last = percent;
                    reported = Instant::now();
                }
            })?;
            return export_name(&root, &output).ok_or_else(|| "Invalid export name".into());
        }
        let source = &library::resolve_clip(&root, name)?;
        match operation {
            Operation::Merge(_) => unreachable!(),
            Operation::Thumb { at, width } => {
                let cache = thumbnail_cache().ok_or("No cache directory available")?;
                let path = service.thumbnail(source, at, width, &cache, cancel)?;
                Ok(escape(path.to_str().ok_or("Invalid cache path")?))
            }
            Operation::Waveform { stream, width, height } => {
                let cache = thumbnail_cache().ok_or("No cache directory available")?;
                let path = service.waveform(source, stream, width, height, &cache, cancel)?;
                Ok(escape(path.to_str().ok_or("Invalid cache path")?))
            }
            Operation::Probe => {
                let info = service.probe(source, cancel)?;
                let json = serde_json::to_string(&info)?;
                if "probe ".len() + json.len() >= LINE_LIMIT {
                    return Err("Clip metadata exceeds the protocol line limit".into());
                }
                Ok(json)
            }
            Operation::Trim { start, end, tracks, mode, settings, merge_audio, overwrite } => {
                let trim = TrimRequest {
                    mode,
                    source,
                    start,
                    end,
                    audio: tracks
                        .as_deref()
                        .map_or(AudioSelection::All, AudioSelection::Keep),
                };
                let mut last = 0;
                let mut reported = Instant::now();
                let request = ExportRequest {
                    trim,
                    merge_audio,
                    settings: &settings,
                    destination: if overwrite { Destination::Overwrite } else { Destination::NewFile },
                };
                let output = service.export(request, cancel, |fraction| {
                    let percent = (fraction * 100.0) as u8;
                    if percent > last
                        && percent < 100
                        && reported.elapsed() >= Duration::from_millis(100)
                        && inbox.try_send(Message::TrimProgress(percent)).is_ok()
                    {
                        last = percent;
                        reported = Instant::now();
                    }
                })?;
                export_name(&root, &output).ok_or_else(|| "Invalid export name".into())
            }
        }
    })();
    result.map_err(|error| bounded_reason(&error.to_string()))
}

/// `$XDG_CACHE_HOME/shadowless-dev/thumbs` (or `~/.cache/...`, `%LOCALAPPDATA%` on Windows), private.
fn thumbnail_cache() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".cache")))?;
    let dir = base.join("shadowless-dev").join("thumbs");
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).ok()?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

fn bounded_reason(reason: &str) -> String {
    const MAX: usize = LINE_LIMIT - "event trim-failed \n".len();
    let mut end = reason.len().min(MAX);
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    reason[..end].replace(['\r', '\n'], " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_tokens_and_exports_include_game_folders() {
        assert_eq!(clip_name("A%20Game%2Fclip.mp4").as_deref(), Some("A Game/clip.mp4"));
        assert_eq!(clip_name("Game/clip.mp4").as_deref(), Some("Game/clip.mp4"));
        for name in ["..%2Fx", "a/b/c", "/abs", "a%5Cb", "a//b", "a/"] {
            assert!(clip_name(name).is_none(), "{name}");
        }
        let root = Path::new("clips");
        assert_eq!(export_name(root, &root.join("A Game").join("clip.mp4")).as_deref(), Some("A%20Game%2Fclip.mp4"));
        assert_eq!(export_name(root, &root.join("clip.mp4")).as_deref(), Some("clip.mp4"));
        assert!(export_name(root, Path::new("outside/clip.mp4")).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn media_probe_trim_and_merge_use_nested_clips() {
        use std::fs;
        use std::process::Command;

        let tools = ToolPaths::default();
        for tool in [&tools.ffmpeg, &tools.ffprobe] {
            if let Err(error) = Command::new(tool).arg("-version").output() {
                if error.kind() == std::io::ErrorKind::NotFound {
                    return;
                }
                panic!("Could not run {}: {error}", tool.display());
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("A Game")).unwrap();
        let nested = "A Game/clip.mp4";
        let output = Command::new(&tools.ffmpeg)
            .args([
                "-nostdin", "-v", "error",
                "-f", "lavfi", "-i", "color=size=32x32:rate=10:duration=2",
                "-c:v", "mpeg4",
            ])
            .arg(root.join(nested))
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        fs::copy(root.join(nested), root.join("flat.mp4")).unwrap();
        let cancel = CancellationToken::new();
        let (inbox, _messages) = std::sync::mpsc::sync_channel(8);
        let run_operation = |operation| run(root.to_owned(), tools.clone(), nested, operation, &cancel, &inbox);
        let probe: shadowless_media::ClipInfo = serde_json::from_str(&run_operation(Operation::Probe).unwrap()).unwrap();
        assert_eq!(probe.duration, Duration::from_secs(2));
        let trimmed = run_operation(Operation::Trim {
            start: Duration::ZERO,
            end: Duration::from_secs(1),
            tracks: None,
            mode: TrimMode::Fast,
            settings: ExportSettings::default(),
            merge_audio: false,
            overwrite: false,
        }).unwrap();
        assert_eq!(clip_name(&trimmed).as_deref(), Some("A Game/clip_trimmed.mp4"));
        let merged = run_operation(Operation::Merge(vec![nested.into(), "flat.mp4".into()])).unwrap();
        assert_eq!(clip_name(&merged).as_deref(), Some("A Game/clip_merged.mp4"));
        assert!(root.join("A Game/clip_trimmed.mp4").is_file());
        assert!(root.join("A Game/clip_merged.mp4").is_file());

        std::os::unix::fs::symlink(root.join("flat.mp4"), root.join("A Game/link.mp4")).unwrap();
        let failure = run_operation(Operation::Merge(vec![nested.into(), "A Game/link.mp4".into()]));
        assert_eq!(failure.unwrap_err(), "Source must be a clip file");
    }

    fn ffmpeg_tools() -> Option<ToolPaths> {
        let tools = ToolPaths::default();
        [&tools.ffmpeg, &tools.ffprobe]
            .iter()
            .all(|t| std::process::Command::new(t).arg("-version").output().is_ok_and(|o| o.status.success()))
            .then_some(tools)
    }

    fn parse_trim(args: &str) -> Option<Operation> {
        Operation::parse(Kind::Trim, args.split_ascii_whitespace())
    }

    #[test]
    fn trim_options_parse_in_any_order_and_reject_junk() {
        let Some(Operation::Trim { tracks, mode, settings, merge_audio, overwrite, .. }) =
            parse_trim("0 1000 1,2 precise overwrite merge vcodec=hevc acodec=opus height=720 kbps=4000")
        else { panic!("valid") };
        assert_eq!((tracks, mode, merge_audio, overwrite), (Some(vec![1, 2]), TrimMode::Precise, true, true));
        assert_eq!((settings.video_codec, settings.audio_codec, settings.max_height, settings.video_kbps),
            (Some(VideoCodec::Hevc), Some(AudioCodec::Opus), Some(720), Some(4000)));
        // Options without a track list or mode, and in front of them.
        let Some(Operation::Trim { tracks, mode, overwrite, .. }) = parse_trim("0 1000 overwrite none fast") else { panic!("valid") };
        assert_eq!((tracks, mode, overwrite), (Some(vec![]), TrimMode::Fast, true));
        let Some(Operation::Trim { tracks, mode, .. }) = parse_trim("0 1000") else { panic!("valid") };
        assert_eq!((tracks, mode), (None, TrimMode::Fast));
        for bad in ["0 1000 vcodec=vp9", "0 1000 acodec=mp3", "0 1000 height=x", "0 1000 height=1 height=2", "0 1000 bogus=1",
            "0 1000 1 2", "0 1000 merge merge", "0 1000 precise fast", "0 1000 -1"] {
            assert!(parse_trim(bad).is_none(), "{bad}");
        }
        assert!(matches!(Operation::parse(Kind::Waveform, "3 800".split_ascii_whitespace()), Some(Operation::Waveform { stream: 3, width: 800, height: 48 })));
        assert!(Operation::parse(Kind::Waveform, "3".split_ascii_whitespace()).is_none());
    }

    #[test]
    fn overwrite_and_waveform_run_through_the_media_service() {
        let Some(tools) = ffmpeg_tools() else { return };
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let ok = std::process::Command::new(&tools.ffmpeg)
            .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=64x64:rate=10:duration=3",
                "-f", "lavfi", "-i", "sine=duration=3", "-c:v", "mpeg4", "-c:a", "aac"])
            .arg(root.join("c.mp4")).status().unwrap().success();
        assert!(ok);
        let cancel = CancellationToken::new();
        let (inbox, _m) = std::sync::mpsc::sync_channel(8);
        let go = |op| run(root.clone(), tools.clone(), "c.mp4", op, &cancel, &inbox);
        let name = go(Operation::Trim {
            start: Duration::ZERO, end: Duration::from_secs(1), tracks: None, mode: TrimMode::Fast,
            settings: ExportSettings::default(), merge_audio: false, overwrite: true,
        }).unwrap();
        assert_eq!(clip_name(&name).as_deref(), Some("c.mp4"));
        let info: shadowless_media::ClipInfo = serde_json::from_str(&go(Operation::Probe).unwrap()).unwrap();
        assert!(info.duration < Duration::from_secs(2));
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        let audio = info.streams.iter().find(|s| s.kind == shadowless_media::StreamKind::Audio).unwrap().index;
        let reply = go(Operation::Waveform { stream: audio, width: 200, height: 32 }).unwrap();
        assert!(reply.ends_with(".png") || reply.contains(".png"), "{reply}");
    }

    #[test]
    fn trim_errors_fit_one_utf8_frame() {
        let reason = bounded_reason(&format!("first\r\n{}", "例".repeat(LINE_LIMIT)));
        assert!(reason.starts_with("first  例"));
        assert!(!reason.contains(['\r', '\n']));
        assert!(format!("event trim-failed {reason}\n").len() <= LINE_LIMIT);
    }
}
