use super::{Core, Inbox, Message, LINE_LIMIT};
use crate::library;
use contracts::{BackendError, Event, RecordingPosition};
use serde_json::json;
use shadowless_media::{
    append_marker, marker_sidecar_path, read_markers, CancellationToken, Marker, MediaService,
    ToolPaths, MAX_MARKER_LABEL_BYTES,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::{fs, io, thread};

pub(super) fn marker_json(
    position: &RecordingPosition,
    label: &str,
    index: usize,
) -> serde_json::Value {
    json!({
        "path": position.path.to_string_lossy(),
        "t": position.elapsed.as_secs_f64(),
        "label": label,
        "index": index,
    })
}

impl Core {
    pub(super) fn add_marker(&mut self, label: &str) -> Result<String, BackendError> {
        let position = self
            .supervisor
            .recording_position()?
            .ok_or(BackendError::NotRecording)?;
        if label.len() > MAX_MARKER_LABEL_BYTES {
            return Err(BackendError::Transient(
                "Marker labels are limited to 512 UTF-8 bytes".into(),
            ));
        }
        self.persist_marker(position, label)
    }

    pub(super) fn persist_marker(
        &mut self,
        mut position: RecordingPosition,
        label: &str,
    ) -> Result<String, BackendError> {
        let source = position
            .path
            .to_str()
            .ok_or_else(|| invalid("Invalid recording path"))?;
        position.path = self.marker_media_path(source)?;
        let index = read_markers(&position.path).len();
        let payload = marker_json(&position, label, index).to_string();
        if format!("event marker-added {payload}").len() >= LINE_LIMIT {
            return Err(invalid("Marker exceeds the protocol line limit"));
        }
        // Fence this path before its journal can become visible to startup recovery.
        self.marked_recordings
            .lock()
            .unwrap()
            .insert(position.path.clone());
        append_marker(
            &position.path,
            &Marker {
                t: position.elapsed.as_secs_f64(),
                label: label.into(),
            },
        )
        .map_err(|e| BackendError::Transient(format!("Could not save the marker: {e}")))?;
        self.publish_backend(Event::MarkerAdded {
            position,
            label: label.into(),
            index,
        });
        Ok(payload)
    }

    pub(super) fn marker_request(&self, args: &str) -> Result<(PathBuf, usize), BackendError> {
        let mut args = args.split_ascii_whitespace();
        let token = args
            .next()
            .ok_or_else(|| invalid("Expected a recording or clip path"))?;
        let source = library::decode_token(token).ok_or_else(|| invalid("Invalid media path"))?;
        let offset = args
            .next()
            .map(str::parse::<usize>)
            .transpose()
            .map_err(|_| invalid("Invalid marker offset"))?
            .unwrap_or(0);
        if args.next().is_some() {
            return Err(invalid("Expected markers <escaped path> [offset]"));
        }
        Ok((self.marker_media_path(&source)?, offset))
    }

    pub(super) fn marker_media_path(&self, source: &str) -> Result<PathBuf, BackendError> {
        let configured_root = self.clips_dir.as_ref().ok_or(BackendError::Unsupported)?;
        let root = configured_root
            .canonicalize()
            .map_err(|e| invalid(e.to_string()))?;
        let path = Path::new(source);
        let relative = if path.is_absolute() {
            let configured =
                std::path::absolute(configured_root).map_err(|e| invalid(e.to_string()))?;
            path.strip_prefix(&root)
                .or_else(|_| path.strip_prefix(&configured))
                .map_err(|_| invalid("Media path leaves the clips directory"))?
        } else {
            path
        };
        let name = relative
            .to_str()
            .ok_or_else(|| invalid("Invalid media path"))?;
        #[cfg(windows)]
        let name = &name.replace('\\', "/");
        library::resolve_clip(&root, name).map_err(|e| invalid(e.to_string()))
    }
}

fn invalid(message: impl Into<String>) -> BackendError {
    BackendError::Transient(message.into())
}

pub(super) fn read_rows(
    service: &MediaService,
    source: &Path,
    cancel: &CancellationToken,
) -> Result<Vec<Marker>, shadowless_media::MediaError> {
    let rows = read_markers(source);
    if rows.is_empty() {
        service.chapters(source, cancel)
    } else {
        Ok(rows)
    }
}

pub(super) fn page(markers: &[Marker], offset: usize) -> Result<String, BackendError> {
    let mut page = Vec::new();
    let mut bytes = 0;
    for marker in markers.iter().skip(offset) {
        let entry = serde_json::to_string(marker).expect("validated marker serializes");
        // Leave room for the reply prefix, object keys and next offset.
        if bytes + entry.len() + 64 >= LINE_LIMIT {
            if page.is_empty() {
                return Err(invalid("Marker exceeds the protocol line limit"));
            }
            break;
        }
        bytes += entry.len() + 1;
        page.push(entry);
    }
    let end = offset.saturating_add(page.len());
    let next = if end < markers.len() {
        end.to_string()
    } else {
        "null".into()
    };
    Ok(format!(
        r#"markers {{"markers":[{}],"next":{next}}}"#,
        page.join(",")
    ))
}

pub(super) enum ChapterJob {
    Recover(PathBuf),
    Finish(PathBuf),
}

pub(super) struct ChapterWorker {
    pub(super) jobs: Sender<ChapterJob>,
    pub(super) thread: thread::JoinHandle<()>,
    pub(super) cancel: CancellationToken,
}

impl ChapterWorker {
    pub(super) fn start(
        tools: ToolPaths,
        inbox: Inbox,
        live: Arc<Mutex<HashSet<PathBuf>>>,
    ) -> io::Result<Self> {
        let (jobs, receiver) = mpsc::channel();
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let thread = thread::Builder::new()
            .name("shadowless-chapters".into())
            .spawn(move || {
                let finish = |path: PathBuf, recovering: bool| {
                    if let Err(err) = finalize(&path, &tools, &token, recovering) {
                        if matches!(err, shadowless_media::MediaError::Cancelled) {
                            return;
                        }
                        eprintln!(
                            "Shadowless: could not embed recording chapters in {}: {err}",
                            path.display()
                        );
                        let _ = inbox.try_send(Message::ChapterFailed(err.to_string()));
                    }
                };
                for job in receiver {
                    if token.is_cancelled() {
                        break;
                    }
                    match job {
                        ChapterJob::Finish(path) => finish(path, false),
                        ChapterJob::Recover(root) => {
                            if let Ok(root) = root.canonicalize() {
                                recover(&root, true, &token, &|path| {
                                    let is_live = live.lock().unwrap().contains(&path);
                                    if !is_live {
                                        finish(path, true);
                                    }
                                });
                            }
                        }
                    }
                }
            })?;
        Ok(Self {
            jobs,
            thread,
            cancel,
        })
    }
}

fn finalize(
    path: &Path,
    tools: &ToolPaths,
    cancel: &CancellationToken,
    recovering: bool,
) -> Result<(), shadowless_media::MediaError> {
    let rows = read_markers(path);
    if rows.is_empty() {
        return Ok(());
    }
    let parent = path
        .parent()
        .ok_or(shadowless_media::MediaError::InvalidSource(
            "Invalid recording path",
        ))?;
    let service = MediaService::new(parent, tools.clone())?;
    let name = path
        .file_name()
        .ok_or(shadowless_media::MediaError::InvalidSource(
            "Invalid recording name",
        ))?;
    if recovering {
        service.recover_chapters(Path::new(name), &rows, cancel)?;
    } else {
        service.embed_chapters(Path::new(name), &rows, cancel)?;
    }
    fs::remove_file(marker_sidecar_path(path))?;
    Ok(())
}

fn recover(
    root: &Path,
    visit_folders: bool,
    cancel: &CancellationToken,
    finish: &impl Fn(PathBuf),
) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        if cancel.is_cancelled() {
            return;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() && visit_folders {
            recover(&entry.path(), false, cancel, finish);
        } else if kind.is_file() {
            let name = entry.file_name();
            let Some(name) = name.to_str().and_then(|n| n.strip_suffix(".markers.json")) else {
                continue;
            };
            let media = root.join(name);
            if fs::symlink_metadata(&media).is_ok_and(|meta| meta.is_file()) {
                finish(media);
            }
        }
    }
}
