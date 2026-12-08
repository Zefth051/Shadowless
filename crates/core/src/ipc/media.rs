//! Media commands use percent-escaped library names. Probe replies carry `ClipInfo` JSON;
//! trim replies carry `ok <escaped-name>` after publication. Progress and terminal events
//! go to control subscribers. One trim runs at a time and survives a requester disconnect.

use super::{ClientId, Core, Feed, Inbox, Message, LINE_LIMIT};
use crate::library::{self, escape};
use shadowless_media::{AudioSelection, CancellationToken, MediaService, ToolPaths, TrimMode, TrimRequest};
use std::path::{Path, PathBuf};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub(in crate::ipc) enum Kind {
    Probe,
    Trim,
    Thumb,
}

enum Operation {
    Probe,
    Thumb { at: Duration, width: u32 },
    Merge(Vec<String>),
    Trim {
        start: Duration,
        end: Duration,
        tracks: Option<Vec<u32>>,
        mode: TrimMode,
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
            Kind::Trim => {
                let start = fields.next()?.parse().ok()?;
                let end = fields.next()?.parse().ok()?;
                let tracks = match fields.next() {
                    None | Some("all") => None,
                    Some("none") => Some(Vec::new()),
                    Some(list) => Some(
                        list.split(',')
                            .map(str::parse)
                            .collect::<Result<_, _>>()
                            .ok()?,
                    ),
                };
                let mode = match fields.next() {
                    None | Some("fast") => TrimMode::Fast,
                    Some("precise") => TrimMode::Precise,
                    Some(_) => return None,
                };
                Self::Trim {
                    start: Duration::from_millis(start),
                    end: Duration::from_millis(end),
                    tracks,
                    mode,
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
    pub(super) tools: ToolPaths,
}

impl Workers {
    fn slot(&mut self, kind: Kind) -> &mut Option<Worker> {
        match kind {
            Kind::Probe => &mut self.probe,
            Kind::Trim => &mut self.trim,
            Kind::Thumb => &mut self.thumb,
        }
    }

    pub(super) fn pending(&self, client: ClientId) -> bool {
        [&self.probe, &self.trim, &self.thumb]
            .into_iter()
            .flatten()
            .any(|job| job.owner == client)
    }

    pub(super) fn disconnected(&self, client: ClientId) {
        for job in [&self.probe, &self.thumb].into_iter().flatten().filter(|job| job.owner == client) {
            job.cancel.cancel();
        }
    }

    pub(super) fn cancel(&self) {
        for job in [&self.probe, &self.trim, &self.thumb].into_iter().flatten() {
            job.cancel.cancel();
        }
    }

    pub(super) fn join(self) {
        for job in [self.probe, self.trim, self.thumb].into_iter().flatten() {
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
                Kind::Trim => "usage: trim <escaped-name> <start_ms> <end_ms> [all|none|index,...] [fast|precise]",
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
            Operation::Probe => {
                let info = service.probe(source, cancel)?;
                let json = serde_json::to_string(&info)?;
                if "probe ".len() + json.len() >= LINE_LIMIT {
                    return Err("Clip metadata exceeds the protocol line limit".into());
                }
                Ok(json)
            }
            Operation::Trim { start, end, tracks, mode } => {
                let request = TrimRequest {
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
                let output = service.trim(request, cancel, |fraction| {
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

    #[test]
    fn trim_errors_fit_one_utf8_frame() {
        let reason = bounded_reason(&format!("first\r\n{}", "例".repeat(LINE_LIMIT)));
        assert!(reason.starts_with("first  例"));
        assert!(!reason.contains(['\r', '\n']));
        assert!(format!("event trim-failed {reason}\n").len() <= LINE_LIMIT);
    }
}
