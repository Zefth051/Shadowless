use super::{audio_layout::LayoutSource, Core, Inbox, Message, LINE_LIMIT};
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
    Layout { path: PathBuf, layout: LayoutSource, publish: bool },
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
        finalizing_layouts: Arc<Mutex<HashSet<PathBuf>>>,
    ) -> io::Result<Self> {
        let (jobs, receiver) = mpsc::channel();
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let thread = thread::Builder::new()
            .name("shadowless-chapters".into())
            .spawn(move || {
                let finish = |path: &Path, cancel: &CancellationToken, recovering: bool| {
                    if let Err(err) = finalize(path, &tools, cancel, recovering) {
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
                    match job {
                        ChapterJob::Layout { path, layout, publish } => {
                            // Finish a committed capture even when Core is shutting down.
                            let cancel = CancellationToken::new();
                            let grouping = layout.needs_category_mix();
                            if !grouping {
                                finish(&path, &cancel, false);
                            }
                            let result = MediaService::new(path.parent().expect("canonical capture has a parent"), tools.clone())
                                .and_then(|service| {
                                    let layout = match layout {
                                        LayoutSource::Configured(layout) => layout,
                                        LayoutSource::Observed(observed) => {
                                            let info = service.probe(&path, &cancel)?;
                                            observed.verify_inventory(&info).map_err(shadowless_media::MediaError::InvalidSource)?;
                                            if grouping {
                                                // Long recordings take a while: show progress after a few seconds, every 5%.
                                                let started = std::time::Instant::now();
                                                let mut shown = None;
                                                return observed.mix_categories(&service, &path, &info, &cancel, &mut |fraction| {
                                                    let percent = (fraction * 100.0) as u8 / 5 * 5;
                                                    if started.elapsed() >= std::time::Duration::from_secs(3) && shown != Some(percent) {
                                                        shown = Some(percent);
                                                        let _ = inbox.try_send(Message::FinalizeProgress { path: path.clone(), percent });
                                                    }
                                                });
                                            }
                                            let layout = observed.build(&info)
                                                .ok_or(shadowless_media::MediaError::InvalidSource("Audio streams do not match the recorder metadata"))?;
                                            if let Some((kept, inputs)) = observed.without_excluded(&info, &layout) {
                                                // Excluded apps never stay in a saved clip; their tracks are dropped by stream copy.
                                                return service.mix_recording_categories(&path, &info, &kept, &inputs, 0, &cancel);
                                            }
                                            layout
                                        }
                                    };
                                    service.write_audio_layout(&path, &layout, &cancel)
                                });
                            if grouping {
                                // The recorder's inventory describes the clip before chapter embedding.
                                finish(&path, &cancel, false);
                            }
                            // A clip that contradicts the recorder's inventory is kept and listed, never announced as saved.
                            let mismatch = matches!(&result, Err(shadowless_media::MediaError::InvalidSource(reason))
                                if *reason == super::audio_layout::INVENTORY_MISMATCH);
                            let groups_fallback = grouping && result.is_err();
                            if let Err(err) = result {
                                let _ = inbox.send(Message::AudioLayoutUnavailable { path: path.clone(), reason: err.to_string() });
                            }
                            finalizing_layouts.lock().unwrap().remove(&path);
                            let _ = inbox.send(Message::ClipFinalized { path, publish: publish && !mismatch, groups_fallback });
                        }
                        // A just-stopped recording's chapters are finished even during shutdown (like the layout above):
                        // the media is committed and the journal would otherwise only be recovered at the next start.
                        ChapterJob::Finish(path) => finish(&path, &CancellationToken::new(), false),
                        _ if token.is_cancelled() => {}
                        ChapterJob::Recover(root) => {
                            if let Ok(root) = root.canonicalize() {
                                recover(&root, true, &token, &|path| {
                                    let is_live = live.lock().unwrap().contains(&path);
                                    if !is_live {
                                        finish(&path, &token, true);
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

/// Make `path` free of a marker journal before Replace/Restore touches it.
/// Journal states: live (the file is being recorded: refuse), abandoned/stale (finalize it now; if that is
/// impossible keep the journal under a `.abandoned-<unix>` name so nothing is lost and the operation is not blocked forever).
pub(super) fn settle_journal(
    path: &Path,
    live: &Mutex<HashSet<PathBuf>>,
    tools: &ToolPaths,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let sidecar = marker_sidecar_path(path);
    if sidecar.symlink_metadata().is_err() {
        return Ok(());
    }
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if live.lock().unwrap().contains(&canonical) || live.lock().unwrap().contains(path) {
        return Err("This recording is still in progress".into());
    }
    let set_aside = |why: &dyn std::fmt::Display| -> Result<(), String> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let mut aside = sidecar.clone().into_os_string();
        aside.push(format!(".abandoned-{stamp}"));
        fs::rename(&sidecar, &aside)
            .map_err(|e| format!("Marker journal could not be settled ({why}) or set aside ({e})"))?;
        shadowless_diagnostics::notice!("Shadowless: marker journal of {path:?} kept as {aside:?} ({why})");
        Ok(())
    };
    match finalize(path, tools, cancel, true) {
        // `finalize` leaves a journal without a single complete row in place (crash before the first marker):
        // nothing to embed, so keep the bytes aside and unblock Replace/Restore.
        Ok(()) if sidecar.symlink_metadata().is_ok() => set_aside(&"no complete marker rows"),
        Ok(()) => Ok(()),
        Err(shadowless_media::MediaError::Cancelled) => Err("Operation cancelled".into()),
        Err(error) => set_aside(&error),
    }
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

#[cfg(test)]
mod settle_tests {
    use super::*;

    fn journal(path: &Path, t: f64) {
        fs::write(marker_sidecar_path(path), format!("{{\"version\":1,\"markers\":[{{\"t\":{t},\"label\":\"m\"}}]}}")).unwrap();
    }

    fn tools_ok() -> bool {
        ["ffmpeg", "ffprobe"].iter().all(|t| std::process::Command::new(t).arg("-version").output().is_ok_and(|o| o.status.success()))
    }

    #[test]
    fn live_journal_is_refused_and_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("Recording_a.mp4");
        fs::write(&clip, b"x").unwrap();
        journal(&clip, 1.0);
        let live = Mutex::new(HashSet::from([clip.canonicalize().unwrap()]));
        let err = settle_journal(&clip, &live, &ToolPaths::default(), &CancellationToken::new()).unwrap_err();
        assert!(err.contains("in progress"));
        assert!(marker_sidecar_path(&clip).exists());
    }

    #[test]
    fn stale_journal_of_a_real_file_is_finalized_into_chapters() {
        if !tools_ok() { return; }
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("Recording_b.mp4");
        assert!(std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=s=96x64:r=12", "-t", "3", "-c:v", "mpeg4", "-y"])
            .arg(&clip).status().unwrap().success());
        journal(&clip, 1.0);
        settle_journal(&clip, &Mutex::new(HashSet::new()), &ToolPaths::default(), &CancellationToken::new()).unwrap();
        assert!(!marker_sidecar_path(&clip).exists());
        let service = MediaService::new(dir.path(), ToolPaths::default()).unwrap();
        let rows = service.chapters(Path::new("Recording_b.mp4"), &CancellationToken::new()).unwrap();
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn unrecoverable_journal_is_set_aside_not_blocking_forever() {
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("Recording_c.mp4");
        fs::write(&clip, b"not a video").unwrap();
        journal(&clip, 1.0);
        settle_journal(&clip, &Mutex::new(HashSet::new()), &ToolPaths::default(), &CancellationToken::new()).unwrap();
        assert!(!marker_sidecar_path(&clip).exists());
        let kept: Vec<_> = fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| n.contains(".markers.json.abandoned-")).collect();
        assert_eq!(kept.len(), 1, "the markers are kept for the owner: {kept:?}");
        assert_eq!(fs::read(&clip).unwrap(), b"not a video");
    }
}
