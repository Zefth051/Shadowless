//! Media commands use percent-escaped library names. Probe replies carry `ClipInfo` JSON;
//! trim replies carry `ok <escaped-name>` after publication. Progress and terminal events
//! go to control subscribers. One trim runs at a time and survives a requester disconnect.

use super::recovery;
use super::{ClientId, Core, Feed, Inbox, Message, LINE_LIMIT};
use crate::library::{self, escape};
use shadowless_media::{
    AudioCodec, AudioExportMode, AudioSelection, CancellationToken, Destination, ExportRequest, ExportSettings, MediaService, ToolPaths,
    MarkerFormat, TrimMode, TrimRequest, VideoCodec,
};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::path::{Path, PathBuf};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub(in crate::ipc) enum Kind {
    Probe,
    Trim,
    Thumb,
    Waveform,
    Markers,
    Recovery,
}

enum Operation {
    Probe,
    /// `None` is the original single-line reply; an offset requests one page.
    Keyframes(Option<usize>),
    Thumb { at: Duration, width: u32 },
    Waveform { stream: u32, width: u32, height: u32 },
    Merge(Vec<String>),
    Markers { path: PathBuf, offset: usize },
    ExportMarkers { path: PathBuf, format: MarkerFormat },
    Recovery(recovery::Command),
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
            Kind::Probe => match fields.next() {
                None => Self::Probe,
                Some("keyframes") => match fields.next() {
                    None => Self::Keyframes(None),
                    Some(offset) => Self::Keyframes(Some(offset.parse().ok()?)),
                },
                _ => return None,
            },
            Kind::Markers => return None,
            Kind::Recovery => return None,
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
                let mut gain_seen = false;
                // After the range: an optional track list, an optional mode, and export options in any order.
                for token in fields.by_ref() {
                    match token {
                        "all" | "none" if tracks.is_none() => tracks = Some(if token == "none" { Some(Vec::new()) } else { None }),
                        "fast" | "precise" if mode.is_none() => mode = Some(if token == "fast" { TrimMode::Fast } else { TrimMode::Precise }),
                        "quick-copy" if mode.is_none() => mode = Some(TrimMode::QuickCopy),
                        "merge" if !merge_audio => merge_audio = true,
                        "limiter" if !settings.limiter => settings.limiter = true,
                        "confirm-audio" if !settings.confirm_destructive_audio => settings.confirm_destructive_audio = true,
                        "overwrite" | "replace" if !overwrite => overwrite = true,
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
                                    // Export gain in tenths of a dB; the range is judged by the media layer (one place).
                                    "gain" if !gain_seen => {
                                        gain_seen = true;
                                        settings.master_gain_tenths_db = value.parse().ok()?;
                                    }
                                    "tgain" if settings.track_gain_tenths_db.is_empty() => {
                                        settings.track_gain_tenths_db = value.split(',').map(str::parse).collect::<Result<_, _>>().ok()?;
                                    }
                                    "amode" if settings.audio_mode == AudioExportMode::Streams => {
                                        settings.audio_mode = match value {
                                            "grouped" => AudioExportMode::Grouped,
                                            "individual" => AudioExportMode::Individual,
                                            "mix" => AudioExportMode::SingleMix,
                                            _ => return None,
                                        };
                                    }
                                    "ggain" if settings.group_gain_tenths_db.is_empty() => {
                                        settings.group_gain_tenths_db = audio_gains(value)?;
                                    }
                                    "sgain" if settings.source_gain_tenths_db.is_empty() => {
                                        settings.source_gain_tenths_db = audio_gains(value)?;
                                    }
                                    "gmute" if settings.muted_groups.is_empty() => {
                                        settings.muted_groups = value.split(',').map(audio_key).collect::<Option<_>>()?;
                                    }
                                    "smute" if settings.muted_sources.is_empty() => {
                                        settings.muted_sources = value.split(',').map(audio_key).collect::<Option<_>>()?;
                                    }
                                    "add" => settings.added_audio.push(added_audio(value)?),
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

fn audio_key(value: &str) -> Option<String> {
    contracts::group_wire::unescape(value).filter(|key| !key.is_empty() && !key.contains('\0'))
}

/// `<escaped path>:<start>:<in>:<out or ->:<volume>:<fade in>:<fade out>`, times in ms. The path may contain `:`.
fn added_audio(value: &str) -> Option<shadowless_media::composition::ImportedAudioItem> {
    let mut fields = value.rsplitn(7, ':');
    let fade_out_ms = fields.next()?.parse().ok()?;
    let fade_in_ms = fields.next()?.parse().ok()?;
    let volume = fields.next()?.parse().ok()?;
    let out_trim_ms = match fields.next()? { "-" => None, out => Some(out.parse().ok()?) };
    let in_trim_ms = fields.next()?.parse().ok()?;
    let timeline_start_ms = fields.next()?.parse().ok()?;
    let path = audio_key(fields.next()?)?;
    let item = shadowless_media::composition::ImportedAudioItem::new(path, timeline_start_ms);
    Some(shadowless_media::composition::ImportedAudioItem { in_trim_ms, out_trim_ms, volume, fade_in_ms, fade_out_ms, ..item })
}

fn audio_gains(value: &str) -> Option<Vec<(String, i16)>> {
    let mut gains = Vec::new();
    for entry in value.split(',') {
        let (key, gain) = entry.rsplit_once(':')?;
        let key = audio_key(key)?;
        if gains.iter().any(|(id, _)| id == &key) {
            return None;
        }
        gains.push((key, gain.parse().ok()?));
    }
    Some(gains)
}

struct Worker {
    owner: ClientId,
    /// The clip it works on; empty for operations without one.
    name: String,
    cancel: CancellationToken,
    thread: JoinHandle<()>,
}

#[derive(Default)]
pub(super) struct Workers {
    probe: Option<Worker>,
    trim: Option<Worker>,
    thumb: Option<Worker>,
    waveform: Option<Worker>,
    markers: Option<Worker>,
    recovery: Option<Worker>,
    pub(super) tools: ToolPaths,
}

impl Workers {
    fn slot(&mut self, kind: Kind) -> &mut Option<Worker> {
        match kind {
            Kind::Probe => &mut self.probe,
            Kind::Recovery => &mut self.recovery,
            Kind::Trim => &mut self.trim,
            Kind::Thumb => &mut self.thumb,
            Kind::Waveform => &mut self.waveform,
            Kind::Markers => &mut self.markers,
        }
    }

    /// A trim/export/merge/Replace or a recovery operation is running: it can create or consume recovery versions, so
    /// clip paths must stay still. Derived from the real job slots (a counter could drift on rejected or queued commands).
    pub(super) fn editing(&self) -> bool {
        self.trim.is_some() || self.recovery.is_some()
    }

    pub(super) fn pending(&self, client: ClientId) -> bool {
        [&self.probe, &self.trim, &self.thumb, &self.waveform, &self.markers, &self.recovery]
            .into_iter()
            .flatten()
            .any(|job| job.owner == client)
    }

    pub(super) fn disconnected(&self, client: ClientId) {
        for job in [&self.probe, &self.thumb, &self.waveform, &self.markers].into_iter().flatten().filter(|job| job.owner == client) {
            job.cancel.cancel();
        }
    }

    pub(super) fn cancel_trim(&self) {
        if let Some(job) = &self.trim {
            job.cancel.cancel();
        }
    }

    pub(super) fn cancel(&self) {
        for job in [&self.probe, &self.trim, &self.thumb, &self.waveform, &self.markers, &self.recovery].into_iter().flatten() {
            job.cancel.cancel();
        }
    }

    pub(super) fn join(self) {
        for job in [self.probe, self.trim, self.thumb, self.waveform, self.markers, self.recovery].into_iter().flatten() {
            let _ = job.thread.join();
        }
    }
}

impl Core {
    pub(super) fn sweep_media_staging_on_start(&self) {
        let roots = self.clips_dir.iter().chain(
            self.default_clips_dir.iter().filter(|root| Some(*root) != self.clips_dir.as_ref()),
        );
        for root in roots {
            let Ok(root) = root.canonicalize() else { continue };
            let sweep = |dir: &Path| {
                if let Err(error) = shadowless_media::sweep_export_staging(dir) {
                    shadowless_diagnostics::notice!("Shadowless: export staging cleanup: {error}");
                }
            };
            sweep(&root);
            if let Ok(entries) = root.read_dir() {
                for entry in entries.flatten() {
                    if entry.metadata().is_ok_and(|meta| meta.is_dir() && !library::is_link(&meta)) {
                        sweep(&entry.path());
                    }
                }
            }
        }
    }

    pub(super) fn media_input(&mut self, id: ClientId, line: &str) -> bool {
        let mut fields = line.split_ascii_whitespace();
        let command = fields.next();
        let kind = match command {
            Some("markers" | "export-markers") => {
                let (command, args) = line.split_once(' ').unwrap_or((line, ""));
                let operation = if command == "markers" {
                    self.marker_request(args).map(|(path, offset)| Operation::Markers { path, offset })
                } else {
                    (|| {
                        let path = fields.next().and_then(library::decode_token);
                        let format = fields.next().and_then(|fmt| fmt.parse().ok());
                        match (path, format, fields.next()) {
                            (Some(path), Some(format), None) => Ok(Operation::ExportMarkers {
                                path: self.marker_media_path(&path)?,
                                format,
                            }),
                            _ => Err(contracts::BackendError::Transient(
                                "usage: export-markers <escaped path> <json|csv|edl>".into(),
                            )),
                        }
                    })()
                };
                let result = operation.map_err(|e| e.to_string()).and_then(|op| {
                    self.start_media(id, Kind::Markers, String::new(), op).map_err(str::to_owned)
                });
                if let Err(reason) = result {
                    self.reply(id, format!("err {reason}"));
                }
                return true;
            }
            Some("space") => {
                let reply = (|| -> Result<String, String> {
                    let name = fields.next().and_then(clip_name).ok_or("usage: space <escaped-name>")?;
                    let dir = self.clips_dir.clone().ok_or("Unsupported")?;
                    let root = std::fs::canonicalize(&dir).map_err(|e| e.to_string())?;
                    let source = library::resolve_clip(&root, &name).map_err(|e| e.to_string())?;
                    let len = std::fs::metadata(&source).map_err(|e| e.to_string())?.len();
                    let new = shadowless_media::recovery::export_bound(len);
                    // Replace keeps the original in the store (a copy when the store is on another volume) plus the new file.
                    let replace = new.saturating_add(len);
                    let free = shadowless_media::recovery::free_space(&root).map_err(|e| e.to_string())?;
                    Ok(format!("space new={new} replace={replace} free={free}"))
                })();
                self.reply(id, reply.unwrap_or_else(|e| format!("err {e}")));
                return true;
            }
            Some("probe") => Kind::Probe,
            Some("trim" | "export" | "replace") => Kind::Trim,
            Some("thumb") => Kind::Thumb,
            Some("waveform") => Kind::Waveform,
            Some("cancel-trim") => {
                if fields.next().is_some() {
                    self.reply(id, "err usage: cancel-trim".into());
                } else {
                    self.media.cancel_trim();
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
            let mut operation = Operation::parse(kind, fields).ok_or(match kind {
                Kind::Probe => "usage: probe <escaped-name> [keyframes [offset]]",
                Kind::Recovery => unreachable!(),
                Kind::Trim => "usage: trim <escaped-name> <start_ms> <end_ms> [all|none|index,...] [fast|precise|quick-copy] [merge] [overwrite|replace] [vcodec=h264|hevc] [acodec=aac|opus] [height=N] [kbps=N] [add=path:start:in:out:volume:fade-in:fade-out]...",
                Kind::Waveform => "usage: waveform <escaped-name> <audio_stream> <width> [height]",
                Kind::Thumb => "usage: thumb <escaped-name> <at_ms> [width]",
                Kind::Markers => unreachable!(),
            })?;
            if command == Some("replace") {
                if let Operation::Trim { overwrite, .. } = &mut operation {
                    *overwrite = true;
                }
            }
            self.start_media(id, kind, name, operation)
        })();
        if let Err(reason) = result {
            self.reply(id, format!("err {reason}"));
        }
        true
    }

    pub(super) fn start_recovery_worker(&mut self, id: ClientId, command: recovery::Command) -> Result<(), &'static str> {
        self.start_media(id, Kind::Recovery, String::new(), Operation::Recovery(command))
    }

    fn start_media(
        &mut self,
        id: ClientId,
        kind: Kind,
        name: String,
        operation: Operation,
    ) -> Result<(), &'static str> {
        if let Operation::Trim { settings, overwrite: true, .. } = &operation {
            if settings.destroys_sources() && !settings.confirm_destructive_audio {
                return Err("Confirm destructive audio export before replacing the original");
            }
        }
        let dir = self.clips_dir.clone().ok_or("Unsupported")?;
        let tools = self.media.tools.clone();
        let recovery_config = matches!(operation, Operation::Recovery(_) | Operation::Trim { overwrite: true, .. })
            .then(|| {
                self.recovery_roots.insert(dir.clone());
                self.recovery_config()
            });
        if cfg!(windows) && matches!(operation, Operation::Trim { overwrite: true, .. }) && self.media.trim.is_none() {
            // Windows cannot replace a clip that these still read. Their results would be obsolete anyway.
            for job in [&self.media.probe, &self.media.thumb, &self.media.waveform].into_iter().flatten().filter(|job| job.name == name) {
                job.cancel.cancel();
            }
        }
        let worker_name = name.clone();
        let slot = self.media.slot(kind);
        if slot.is_some() {
            return Err(match kind {
                Kind::Probe => "busy A probe is already running",
                Kind::Recovery => "busy A recovery command is already running",
                Kind::Trim => "busy A trim is already running",
                Kind::Thumb => "busy A thumbnail is already being generated",
                Kind::Waveform => "busy A waveform is already being generated",
                Kind::Markers => "busy A marker request is already running",
            });
        }
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let inbox = self.sender.clone();
        let live = Arc::clone(&self.marked_recordings);
        let finalizing_layouts = Arc::clone(&self.finalizing_layouts);
        let thread = thread::Builder::new()
            .name("shadowless-core-media".into())
            .spawn(move || {
                let restoring = matches!(&operation, Operation::Recovery(command) if command.is_restore());
                let other_store = matches!(&operation, Operation::Recovery(command) if command.changes_another_store());
                let (result, recovery_changed, library_changed) = match recovery_config.map(|config| config.open(&dir)).transpose() {
                    Ok(store) => {
                        let settled = settle_before(&dir, &name, &operation, store.as_ref(), &live, &finalizing_layouts, &tools, &token);
                        let result = match settled {
                            Ok(()) => run(dir, tools, &name, operation, &token, &inbox, store.as_ref()),
                            Err(reason) => Err(bounded_reason(&reason)),
                        };
                        let recovery_changed = other_store || store.as_ref().is_some_and(|store| store.changed());
                        let library_changed = (restoring && result.is_ok())
                            || (result.is_err() || !matches!(kind, Kind::Trim))
                                && store.as_ref().is_some_and(|store| store.repaired_clip());
                        (result, recovery_changed, library_changed)
                    }
                    Err(error) => (Err(bounded_reason(&error.to_string())), false, false),
                };
                let _ = inbox.send(Message::MediaFinished { kind, result, recovery_changed, library_changed });
            })
            .map_err(|_| "Could not start media worker")?;
        *slot = Some(Worker {
            owner: id,
            name: worker_name,
            cancel,
            thread,
        });
        if matches!(kind, Kind::Trim) {
            self.broadcast(Feed::Control, "event trim-progress 0");
        }
        Ok(())
    }

    pub(super) fn finish_media(
        &mut self, kind: Kind, result: Result<String, String>, recovery_changed: bool, library_changed: bool,
    ) -> ClientId {
        let job = self.media.slot(kind).take().expect("active media worker");
        self.recovery_events(recovery_changed, library_changed);
        let reply = match (kind, result) {
            (Kind::Recovery, Ok(reply)) => reply,
            (Kind::Probe, Ok(json)) => format!("probe {json}"),
            (Kind::Thumb, Ok(path)) => format!("thumb {path}"),
            (Kind::Waveform, Ok(path)) => format!("waveform {path}"),
            (Kind::Markers, Ok(reply)) => reply,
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
                    // Visible even while the overlay is hidden; generic text only (the reason may carry paths).
                    let detail = if reason.starts_with("insufficient-space") { "Not enough free space" } else if reason.contains("cancel") { "Cancelled" } else { "Open Shadowless for details" };
                    self.overlay_toast("error", "Export failed", detail);
                }
                format!("err {reason}")
            }
        };
        self.reply(job.owner, reply);
        job.owner
    }
}

/// Replace-original and restore-over-original must not meet a live or stale marker journal.
fn settle_before(
    dir: &Path,
    name: &str,
    operation: &Operation,
    store: Option<&shadowless_media::recovery::RecoveryStore>,
    live: &Mutex<HashSet<PathBuf>>,
    finalizing_layouts: &Mutex<HashSet<PathBuf>>,
    tools: &ToolPaths,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let target = match operation {
        Operation::Trim { .. } | Operation::Probe => {
            let root = std::fs::canonicalize(dir).map_err(|e| e.to_string())?;
            library::resolve_clip(&root, name).map_err(|e| e.to_string())?
        }
        Operation::Merge(names) => {
            let root = std::fs::canonicalize(dir).map_err(|e| e.to_string())?;
            let paths: Vec<_> = names.iter().map(|name| library::resolve_clip(&root, name))
                .collect::<Result<_, _>>().map_err(|e| e.to_string())?;
            if paths.iter().any(|path| finalizing_layouts.lock().unwrap().contains(path)) {
                return Err("The clip's audio layout is still being finalized".into());
            }
            return Ok(());
        }
        Operation::Recovery(command) => {
            let Some(id) = command.restore_over_original() else { return Ok(()) };
            let Some(store) = store else { return Ok(()) };
            let Some(entry) = store.list().map_err(|e| e.to_string())?.into_iter().find(|e| e.version_id == id)
                else { return Ok(()) };
            let root = dir.canonicalize().map_err(|e| e.to_string())?;
            let Some(path) = library::recovery_journal_target(&root, &entry.original_path)
                .map_err(|e| e.to_string())? else { return Ok(()) };
            path
        }
        _ => return Ok(()),
    };
    if finalizing_layouts.lock().unwrap().contains(&target) {
        return Err("The clip's audio layout is still being finalized".into());
    }
    if matches!(operation, Operation::Trim { overwrite: true, .. } | Operation::Recovery(_)) {
        super::markers::settle_journal(&target, live, tools, cancel)?;
    }
    Ok(())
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
    store: Option<&shadowless_media::recovery::RecoveryStore>,
) -> Result<String, String> {
    let result = (|| -> Result<String, Box<dyn std::error::Error>> {
        if let Operation::Recovery(command) = operation {
            let store = store.ok_or("Recovery store is unavailable")?;
            if let Some(id) = command.preview_id() {
                let root = std::fs::canonicalize(&dir)?;
                let service = MediaService::new(&root, tools)?;
                let cache = thumbnail_cache().ok_or("No cache directory available")?;
                return Ok(recovery::preview_reply(store, &service, id, &cache, cancel)?);
            }
            return Ok(command.run(store, cancel)?);
        }
        let root = std::fs::canonicalize(dir)?;
        let mut service = MediaService::new(&root, tools)?;
        if let Some(store) = store {
            service = service.with_recovery(store.clone());
        }
        match &operation {
            Operation::Markers { path, offset } => {
                let rows = super::markers::read_rows(&service, path, cancel)?;
                return Ok(super::markers::page(&rows, *offset)?);
            }
            Operation::ExportMarkers { path, format } => {
                let rows = super::markers::read_rows(&service, path, cancel)?;
                let output = service.export_markers(path, &rows, *format, cancel)?;
                let name = export_name(&root, &output).ok_or("Invalid marker export name")?;
                return Ok(format!("ok {name}"));
            }
            _ => {}
        }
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
            Operation::Merge(_) | Operation::Recovery(_) | Operation::Markers { .. } | Operation::ExportMarkers { .. } => unreachable!(),
            // shortcut: each page probes the clip again, like marker pages; cache per clip identity if pages get slow.
            Operation::Keyframes(Some(offset)) => Ok(keyframe_page(&service.keyframes_ms(source, cancel)?, offset)),
            Operation::Keyframes(None) => {
                let json = serde_json::to_string(&service.keyframes_ms(source, cancel)?)?;
                if json.len() + "probe ".len() >= LINE_LIMIT {
                    return Err("Clip keyframes exceed the protocol line limit".into());
                }
                Ok(json)
            }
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
                if !overwrite {
                    let needed = shadowless_media::recovery::export_bound(std::fs::metadata(source)?.len());
                    let available = shadowless_media::recovery::free_space(&root)?;
                    if available < needed {
                        return Err(shadowless_media::MediaError::InsufficientSpace { needed, available }.into());
                    }
                }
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
    result.map_err(|error| {
        error.downcast_ref::<shadowless_media::MediaError>().and_then(recovery::space_reason)
            .unwrap_or_else(|| bounded_reason(&error.to_string()))
    })
}

/// The profile's disposable thumbnail cache (`paths::Layout::thumbnails`), private.
fn thumbnail_cache() -> Option<PathBuf> {
    let dir = crate::paths::current()?.thumbnails();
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

/// One `{"keys":[...],"next":N|null}` page of keyframe times that fits a reply line.
fn keyframe_page(keys: &[u64], offset: usize) -> String {
    // Room for the reply prefix, the object keys and the next offset.
    let budget = LINE_LIMIT - 64;
    let mut page = String::new();
    let mut end = offset.min(keys.len());
    for key in &keys[end..] {
        let entry = key.to_string();
        if page.len() + entry.len() + 1 >= budget {
            break;
        }
        if !page.is_empty() {
            page.push(',');
        }
        page.push_str(&entry);
        end += 1;
    }
    let next = if end < keys.len() { end.to_string() } else { "null".into() };
    format!(r#"{{"keys":[{page}],"next":{next}}}"#)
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

    #[test]
    fn editor_and_recovery_use_nested_clips() {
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
        let root = dir.path().canonicalize().unwrap();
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
        let service = MediaService::new(&root, tools.clone()).unwrap();
        let source = root.join(nested);
        let rows = [shadowless_media::Marker { t: 0.5, label: "Boss".into() }];
        service.embed_chapters(&source, &rows, &cancel).unwrap();
        let thumbnail = service.thumbnail(Path::new(nested), Duration::ZERO, 32, &root.join("cache"), &cancel).unwrap();
        assert!(fs::read(thumbnail).unwrap().starts_with(&[0xff, 0xd8]));
        let store = shadowless_media::recovery::RecoveryStore::new(
            &root, None, shadowless_media::recovery::Retention::Day,
        ).unwrap();
        let run_operation = |operation| run(root.clone(), tools.clone(), nested, operation, &cancel, &inbox, Some(&store));
        let probe: shadowless_media::ClipInfo = serde_json::from_str(&run_operation(Operation::Probe).unwrap()).unwrap();
        assert_eq!(probe.duration, Duration::from_secs(2));
        let markers = run_operation(Operation::Markers { path: source.clone(), offset: 0 }).unwrap();
        assert!(markers.contains(r#""label":"Boss""#), "{markers}");
        let trim = |overwrite| Operation::Trim {
            start: Duration::ZERO,
            end: Duration::from_secs(1),
            tracks: None,
            mode: TrimMode::Fast,
            settings: ExportSettings::default(),
            merge_audio: false,
            overwrite,
        };
        let trimmed = run_operation(trim(false)).unwrap();
        assert_eq!(clip_name(&trimmed).as_deref(), Some("A Game/clip_trimmed.mp4"));
        let merged = run_operation(Operation::Merge(vec![nested.into(), "flat.mp4".into()])).unwrap();
        assert_eq!(clip_name(&merged).as_deref(), Some("A Game/clip_merged.mp4"));
        assert!(root.join("A Game/clip_trimmed.mp4").is_file());
        assert!(root.join("A Game/clip_merged.mp4").is_file());

        let original = fs::read(&source).unwrap();
        assert_eq!(clip_name(&run_operation(trim(true)).unwrap()).as_deref(), Some(nested));
        assert_ne!(fs::read(&source).unwrap(), original);
        let entry = store.list().unwrap().remove(0);
        assert_eq!(entry.original_path, source);
        let restore = || Operation::Recovery(recovery::Command::Restore(entry.version_id.clone(), None));
        let live = Mutex::default();
        let settle = || settle_before(&root, "", &restore(), Some(&store), &live, &Mutex::default(), &tools, &cancel);

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(root.join("flat.mp4"), root.join("A Game/link.mp4")).unwrap();
            let failure = run_operation(Operation::Merge(vec![nested.into(), "A Game/link.mp4".into()]));
            assert_eq!(failure.unwrap_err(), "Source must be a clip file");

            let folder = root.join("A Game");
            fs::rename(&folder, root.join("moved")).unwrap();
            let external = tempfile::tempdir().unwrap();
            let external_clip = external.path().join("clip.mp4");
            fs::write(&external_clip, b"outside").unwrap();
            let journal = shadowless_media::marker_sidecar_path(&external_clip);
            fs::write(&journal, b"outside journal").unwrap();
            symlink(external.path(), &folder).unwrap();
            assert!(settle().is_err());
            assert_eq!(fs::read(journal).unwrap(), b"outside journal");
            fs::remove_file(&folder).unwrap();
            fs::rename(root.join("moved"), &folder).unwrap();
        }
        settle().unwrap();
        let copy = PathBuf::from("A Game/recovered.mp4");
        let restore_copy = Operation::Recovery(recovery::Command::Restore(entry.version_id.clone(), Some(copy.clone())));
        assert_eq!(run_operation(restore_copy).unwrap(), "ok");
        assert_eq!(fs::read(root.join(copy)).unwrap(), original);
        assert_eq!(run_operation(restore()).unwrap(), "ok");
        assert_eq!(fs::read(&source).unwrap(), original);
        assert_eq!(service.chapters(&source, &cancel).unwrap(), rows);
        let displaced = store.list().unwrap().remove(0);
        assert_eq!(displaced.original_path, source);
        assert_eq!(displaced.reason, "restore");
    }

    fn ffmpeg_tools() -> Option<ToolPaths> {
        let tools = ToolPaths::default();
        [&tools.ffmpeg, &tools.ffprobe]
            .iter()
            .all(|t| std::process::Command::new(t).arg("-version").output().is_ok_and(|o| o.status.success()))
            .then_some(tools)
    }

    #[test]
    fn keyframe_pages_cover_an_hour_long_recording_within_the_line_limit() {
        // A 2 s GOP over 70 minutes: the single-line reply failed above ~19 minutes.
        let keys: Vec<u64> = (0..2100).map(|i| i * 2000).collect();
        let (mut offset, mut seen) = (0, Vec::new());
        for _ in 0..keys.len() {
            let page = keyframe_page(&keys, offset);
            assert!(page.len() + "probe ".len() < LINE_LIMIT, "{}", page.len());
            let page: serde_json::Value = serde_json::from_str(&page).unwrap();
            seen.extend(page["keys"].as_array().unwrap().iter().map(|key| key.as_u64().unwrap()));
            match page["next"].as_u64() {
                Some(next) => { assert!(next as usize > offset); offset = next as usize }
                None => break,
            }
        }
        assert_eq!(seen, keys);
        assert_eq!(keyframe_page(&keys, keys.len() + 5), r#"{"keys":[],"next":null}"#);
    }

    fn parse_trim(args: &str) -> Option<Operation> {
        Operation::parse(Kind::Trim, args.split_ascii_whitespace())
    }

    #[test]
    fn layout_export_options_parse_escaped_keys_and_require_replace_confirmation() {
        let Some(Operation::Trim { settings, overwrite, .. }) = parse_trim(
            "0 1000 replace smute=app%3AOne%2CTwo,system confirm-audio amode=grouped ggain=game:60 sgain=app:One%2CTwo:-60 gmute=mic",
        ) else { panic!("valid options") };
        assert!(overwrite && settings.confirm_destructive_audio && settings.destroys_sources());
        assert_eq!(settings.audio_mode, AudioExportMode::Grouped);
        assert_eq!(settings.group_gain_tenths_db, [("game".into(), 60)]);
        assert_eq!(settings.source_gain_tenths_db, [("app:One,Two".into(), -60)]);
        assert_eq!(settings.muted_groups, ["mic"]);
        assert_eq!(settings.muted_sources, ["app:One,Two", "system"]);

        for bad in ["amode=streams", "amode=mix amode=grouped", "sgain=app%ZZ:6", "ggain=game:3,%67ame:4",
            "smute=", "gmute=game,", "confirm-audio confirm-audio"] {
            assert!(parse_trim(&format!("0 1000 {bad}")).is_none(), "{bad}");
        }
        let (mut core, _) = Core::new(
            Box::new(crate::MockBackend::new(PathBuf::from("/mock"))), contracts::AudioPlan::Mixed,
        ).unwrap();
        for mode in ["grouped", "mix"] {
            let op = parse_trim(&format!("0 1000 overwrite amode={mode}")).unwrap();
            let error = core.start_media(1, Kind::Trim, "a.mp4".into(), op).unwrap_err();
            assert!(error.contains("Confirm"), "{error}");
        }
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
        let Some(Operation::Trim { tracks, mode, merge_audio, overwrite, .. }) =
            parse_trim("1900 9900 2,4 quick-copy merge")
        else { panic!("valid Quick Editor request") };
        assert_eq!((tracks, mode, merge_audio, overwrite), (Some(vec![2, 4]), TrimMode::QuickCopy, true, false));
        assert!(parse_trim("1900 9900 quick-copy precise").is_none());
        assert!(matches!(Operation::parse(Kind::Probe, "keyframes".split_ascii_whitespace()), Some(Operation::Keyframes(None))));
        assert!(matches!(Operation::parse(Kind::Probe, "keyframes 581".split_ascii_whitespace()), Some(Operation::Keyframes(Some(581)))));
        assert!(Operation::parse(Kind::Probe, "keyframes x".split_ascii_whitespace()).is_none());
        assert!(Operation::parse(Kind::Probe, "keyframes 1 2".split_ascii_whitespace()).is_none());
        let Some(Operation::Trim { settings, .. }) = parse_trim("0 1000 gain=-60 tgain=60,0,-300 limiter") else { panic!("valid") };
        assert_eq!((settings.master_gain_tenths_db, settings.track_gain_tenths_db.clone(), settings.limiter), (-60, vec![60, 0, -300], true));
        let Some(Operation::Trim { settings, .. }) = parse_trim("0 1000 add=C:%5Ca%20b.mp3:1200:0:-:1.5000:0:0 add=/m/c.wav:0:10:500:0.5:20:30") else { panic!("valid") };
        let (first, second) = (&settings.added_audio[0], &settings.added_audio[1]);
        assert_eq!((first.source_path.to_str(), first.timeline_start_ms, first.out_trim_ms, first.volume), (Some("C:\\a b.mp3"), 1200, None, 1.5));
        assert_eq!((second.in_trim_ms, second.out_trim_ms, second.fade_in_ms, second.fade_out_ms), (10, Some(500), 20, 30));
        for bad in ["0 1000 add=", "0 1000 add=a.mp3", "0 1000 add=a.mp3:1:2:3:x:5:6", "0 1000 gain=x", "0 1000 gain=1 gain=2", "0 1000 tgain=1,x", "0 1000 limiter limiter", "0 1000 tgain=1 tgain=2",
            "0 1000 vcodec=vp9", "0 1000 acodec=mp3", "0 1000 height=x", "0 1000 height=1 height=2", "0 1000 bogus=1",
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
        let go = |op| run(root.clone(), tools.clone(), "c.mp4", op, &cancel, &inbox, None);
        let name = go(Operation::Trim {
            start: Duration::ZERO, end: Duration::from_secs(1), tracks: None, mode: TrimMode::Fast,
            settings: ExportSettings::default(), merge_audio: false, overwrite: true,
        }).unwrap();
        assert_eq!(clip_name(&name).as_deref(), Some("c.mp4"));
        let info: shadowless_media::ClipInfo = serde_json::from_str(&go(Operation::Probe).unwrap()).unwrap();
        assert!(info.duration < Duration::from_secs(2));
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 2);
        assert!(root.join(".shadowless-recovery/index.json").is_file());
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
