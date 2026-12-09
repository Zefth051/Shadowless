//! Recovery commands share the media worker machinery and clips root.
use super::{ClientId, Core, Feed, LINE_LIMIT};
use crate::library;
use shadowless_media::recovery::{
    valid_version_id, RecoveryPage, RecoverySession, RecoveryStore, Retention,
};
use shadowless_media::{CancellationToken, MediaError};
use std::path::{Path, PathBuf};

pub(super) struct Config {
    session: RecoverySession,
    configured: Option<PathBuf>,
    retention: Retention,
}

impl Config {
    pub(super) fn open(&self, clips: &Path) -> std::io::Result<RecoveryStore> {
        let clips = std::fs::canonicalize(clips)?;
        let path = self
            .configured
            .as_ref()
            .map(|base| base.join(root_key(&clips)));
        Ok(RecoveryStore::new(&clips, path.as_deref(), self.retention)?
            .with_session(self.session.clone()))
    }

    pub(super) fn end_sessions(&self, roots: impl IntoIterator<Item = PathBuf>) {
        for root in roots {
            if root.is_dir() {
                if let Err(error) = self
                    .open(&root)
                    .map_err(MediaError::from)
                    .and_then(|store| store.end_session())
                {
                    eprintln!("Shadowless: recovery shutdown sweep: {error}");
                }
            }
        }
    }
}

fn root_key(root: &Path) -> String {
    // Stable FNV-1a key keeps long paths out of directory names. The index also
    // checks the full canonical root before use, including in case of collision.
    let hash = root
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf29ce484222325u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
        });
    format!("clips-{hash:016x}")
}

pub(super) enum Command {
    List(usize),
    Restore(String, Option<PathBuf>),
    Delete(String),
    Usage,
    Empty,
    Sweep,
    /// Read-only: duration + picture of a stored version for the history panel.
    Preview(String),
}

impl Command {
    fn parse(mut fields: std::str::SplitAsciiWhitespace<'_>) -> Option<Self> {
        let id = |id: &str| valid_version_id(id).then(|| id.to_owned());
        let command = match fields.next()? {
            "list" => Self::List(
                fields
                    .next()
                    .map_or(Some(0), |offset| offset.parse().ok())?,
            ),
            "restore" => {
                let id = id(fields.next()?)?;
                let copy = match fields.next() {
                    None => None,
                    Some("--as-copy") => {
                        Some(PathBuf::from(library::decode_token(fields.next()?)?))
                    }
                    _ => return None,
                };
                Self::Restore(id, copy)
            }
            "delete" => Self::Delete(id(fields.next()?)?),
            "preview" => Self::Preview(id(fields.next()?)?),
            "usage" => Self::Usage,
            "empty" if fields.next()? == "confirm=EMPTY" => Self::Empty,
            "sweep" => Self::Sweep,
            _ => return None,
        };
        fields.next().is_none().then_some(command)
    }

    /// The version a restore-over-original would bring back (`None` for copies and other commands).
    pub(super) fn restore_over_original(&self) -> Option<&str> {
        match self {
            Self::Restore(id, None) => Some(id),
            _ => None,
        }
    }

    pub(super) fn preview_id(&self) -> Option<&str> {
        match self {
            Self::Preview(id) => Some(id),
            _ => None,
        }
    }

    pub(super) fn is_restore(&self) -> bool {
        matches!(self, Self::Restore(..))
    }

    pub(super) fn run(
        self,
        store: &RecoveryStore,
        cancel: &CancellationToken,
    ) -> Result<String, MediaError> {
        match self {
            Self::List(offset) => {
                // Stop at the same frame limit as the media and library protocols.
                let entries = store.list()?;
                let total = entries.len();
                let mut page = RecoveryPage {
                    entries: Vec::new(),
                    next: None,
                };
                let mut reply = json_reply(serde_json::json!(&page))?;
                for (i, entry) in entries.into_iter().enumerate().skip(offset) {
                    page.entries.push(entry);
                    page.next = (i + 1 < total).then_some(i + 1);
                    match json_reply(serde_json::json!(&page)) {
                        Ok(next) => reply = next,
                        Err(error) if page.entries.len() == 1 => return Err(error),
                        Err(_) => break,
                    }
                }
                Ok(reply)
            }
            Self::Restore(id, copy) => {
                // Source of truth: embedded chapters. A live journal (`.markers.json`) means a recording is still
                // active or its chapters are not finalized; restoring over it would leave a stale journal that
                // outranks the restored file's own chapters, so refuse until it is finalized.
                if copy.is_none() {
                    if let Some(entry) = store.list()?.into_iter().find(|e| e.version_id == id) {
                        if shadowless_media::marker_sidecar_path(&entry.original_path).exists() {
                            return Err(MediaError::InvalidSource(
                                "Markers of this recording are not finalized yet; finish or recover them first",
                            ));
                        }
                    }
                }
                store.restore(&id, copy.as_deref(), cancel)?;
                Ok("ok".into())
            }
            Self::Delete(id) => {
                store.delete(&id)?;
                Ok("ok".into())
            }
            Self::Usage => json_reply(serde_json::json!(store.usage()?)),
            Self::Empty => {
                store.empty("confirm=EMPTY")?;
                Ok("ok".into())
            }
            Self::Sweep => json_reply(serde_json::json!(store.sweep()?)),
            Self::Preview(_) => unreachable!("previews need the media tools and run in ipc::media"),
        }
    }
}

fn json_reply(value: serde_json::Value) -> Result<String, MediaError> {
    let reply = format!("recovery {value}");
    if reply.len() >= LINE_LIMIT {
        return Err(MediaError::InvalidSource(
            "Recovery entry exceeds the IPC line limit",
        ));
    }
    Ok(reply)
}

/// Reply for `recovery preview`: duration and the cached picture of a stored version. Never writes to the store.
pub(super) fn preview_reply(
    store: &RecoveryStore,
    service: &shadowless_media::MediaService,
    id: &str,
    cache: &Path,
    cancel: &CancellationToken,
) -> Result<String, MediaError> {
    let (data, name) = store.preview_source(id)?;
    let (duration, picture) = service.recovery_preview(&data, &name, cache, cancel)?;
    let thumb = picture
        .to_str()
        .ok_or(MediaError::InvalidSource("Invalid cache path"))?;
    json_reply(serde_json::json!({
        "id": id,
        "duration_ms": u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
        "thumb": thumb,
    }))
}

pub(super) fn space_reason(error: &MediaError) -> Option<String> {
    match error {
        MediaError::InsufficientSpace { needed, available } => Some(format!(
            "insufficient-space needed={needed} available={available}"
        )),
        _ => None,
    }
}

impl Core {
    pub(super) fn recovery_config(&self) -> Config {
        Config {
            session: self.recovery_session.clone(),
            configured: std::env::var_os("SHADOWLESS_RECOVERY_DIR")
                .filter(|p| !p.is_empty())
                .map(PathBuf::from),
            retention: self.settings.recovery_retention.unwrap_or_default(),
        }
    }

    pub(super) fn recovery_input(&mut self, id: ClientId, line: &str) -> bool {
        let mut fields = line.split_ascii_whitespace();
        if fields.next() != Some("recovery") {
            return false;
        }
        let result = Command::parse(fields).ok_or(
            "usage: recovery list [offset] | restore <version_id> [--as-copy <escaped-path>] | delete <version_id> | preview <version_id> | usage | empty confirm=EMPTY | sweep",
        ).and_then(|command| self.start_recovery_worker(id, command));
        if let Err(error) = result {
            self.reply(id, format!("err {error}"));
        }
        true
    }

    pub(super) fn sweep_recovery_on_start(&mut self) {
        if let Some(dir) = self.clips_dir.clone().filter(|dir| dir.is_dir()) {
            self.recovery_roots.insert(dir.clone());
            let result = (|| -> Result<(bool, bool), MediaError> {
                let store = self.recovery_config().open(&dir)?;
                store.sweep()?;
                Ok((store.changed(), store.repaired_clip()))
            })();
            match result {
                Ok((recovery, library)) => self.recovery_events(recovery, library),
                Err(error) => eprintln!("Shadowless: recovery startup sweep: {error}"),
            }
        }
    }

    pub(super) fn recovery_events(&mut self, recovery: bool, library: bool) {
        if recovery {
            self.broadcast(Feed::Control, "event recovery-changed");
        }
        if library {
            self.broadcast(Feed::Control, "event library-changed");
        }
    }
}

#[cfg(test)]
mod journal_tests {
    use super::*;
    use shadowless_media::{
        marker_sidecar_path, recovery::Retention, AudioSelection, Destination, ExportRequest, ExportSettings,
        MediaService, ToolPaths, TrimMode, TrimRequest,
    };
    use std::time::Duration;

    #[test]
    fn restore_over_a_live_marker_journal_is_refused_then_works_once_finalized() {
        if !["ffmpeg", "ffprobe"].iter().all(|t| std::process::Command::new(t).arg("-version").output().is_ok_and(|o| o.status.success())) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("Recording_x.mp4");
        assert!(std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=s=96x64:r=12", "-f", "lavfi", "-i", "sine=frequency=440", "-t", "3", "-c:v", "libx264", "-c:a", "aac", "-y"])
            .arg(&clip).status().unwrap().success());
        let original = std::fs::read(&clip).unwrap();
        let store = RecoveryStore::new(dir.path(), None, Retention::Day).unwrap();
        let service = MediaService::new(dir.path(), ToolPaths::default()).unwrap().with_recovery(store.clone());
        let settings = ExportSettings::default();
        service.export(
            ExportRequest {
                trim: TrimRequest { mode: TrimMode::Fast, source: Path::new("Recording_x.mp4"), start: Duration::from_secs(0), end: Duration::from_secs(2), audio: AudioSelection::All },
                merge_audio: false, settings: &settings, destination: Destination::Overwrite,
            },
            &CancellationToken::new(), |_| {},
        ).unwrap();
        let edited = std::fs::read(&clip).unwrap();
        let id = store.list().unwrap()[0].version_id.clone();
        let cancel = CancellationToken::new();

        std::fs::write(marker_sidecar_path(&clip), b"{\"version\":1,\"markers\":[]}").unwrap();
        assert!(Command::Restore(id.clone(), None).run(&store, &cancel).is_err());
        assert_eq!(std::fs::read(&clip).unwrap(), edited, "refused restore touches nothing");
        assert_eq!(store.list().unwrap().len(), 1, "the version is still recoverable");

        std::fs::remove_file(marker_sidecar_path(&clip)).unwrap();
        Command::Restore(id, None).run(&store, &cancel).unwrap();
        assert_eq!(std::fs::read(&clip).unwrap(), original);
    }

    fn has_tools() -> bool {
        ["ffmpeg", "ffprobe"].iter().all(|t| std::process::Command::new(t).arg("-version").output().is_ok_and(|o| o.status.success()))
    }

    /// A clips dir with one replaced original, so the store holds exactly one version.
    fn replaced_version() -> (tempfile::TempDir, RecoveryStore, MediaService, String) {
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("Recording_x.mp4");
        assert!(std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=s=96x64:r=12", "-f", "lavfi", "-i", "sine=frequency=440", "-t", "4", "-c:v", "libx264", "-c:a", "aac", "-y"])
            .arg(&clip).status().unwrap().success());
        let store = RecoveryStore::new(dir.path(), None, Retention::Day).unwrap();
        let service = MediaService::new(dir.path(), ToolPaths::default()).unwrap().with_recovery(store.clone());
        let settings = ExportSettings::default();
        service.export(
            ExportRequest {
                trim: TrimRequest { mode: TrimMode::Fast, source: Path::new("Recording_x.mp4"), start: Duration::from_secs(0), end: Duration::from_secs(2), audio: AudioSelection::All },
                merge_audio: false, settings: &settings, destination: Destination::Overwrite,
            },
            &CancellationToken::new(), |_| {},
        ).unwrap();
        let id = store.list().unwrap()[0].version_id.clone();
        (dir, store, service, id)
    }

    fn snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
        fn walk(dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() { walk(&path, out); } else { out.push((path.display().to_string(), std::fs::read(&path).unwrap_or_default())); }
            }
        }
        let mut out = Vec::new();
        walk(dir, &mut out);
        out.sort();
        out
    }

    #[test]
    fn preview_returns_duration_and_picture_and_never_changes_the_store() {
        if !has_tools() { return; }
        let (dir, store, service, id) = replaced_version();
        let cache = tempfile::tempdir().unwrap();
        let before = snapshot(dir.path());
        let reply = preview_reply(&store, &service, &id, cache.path(), &CancellationToken::new()).unwrap();
        let json: serde_json::Value = serde_json::from_str(reply.strip_prefix("recovery ").unwrap()).unwrap();
        assert_eq!(json["id"], id.as_str());
        let ms = json["duration_ms"].as_u64().unwrap();
        assert!((3500..=4500).contains(&ms), "the stored original was 4 s long, got {ms}");
        assert!(std::fs::metadata(json["thumb"].as_str().unwrap()).unwrap().len() > 0);
        assert_eq!(snapshot(dir.path()), before, "previewing is read-only");
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[test]
    fn preview_refuses_unknown_malformed_and_vanished_versions() {
        if !has_tools() { return; }
        let (dir, store, service, id) = replaced_version();
        let cache = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        assert!(Command::parse("preview ../../etc/passwd".split_ascii_whitespace()).is_none());
        assert!(Command::parse("preview".split_ascii_whitespace()).is_none());
        assert!(Command::parse(format!("preview {id} extra").split_ascii_whitespace()).is_none());
        assert!(preview_reply(&store, &service, "0123456789abcdef0123456789abcdef", cache.path(), &cancel).is_err());
        // data removed after it was listed: refused, index untouched
        let before = std::fs::read_dir(dir.path()).unwrap().count();
        let data = store.preview_source(&id).unwrap().0;
        std::fs::remove_file(&data).unwrap();
        assert!(preview_reply(&store, &service, &id, cache.path(), &cancel).is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), before);
    }

    #[cfg(unix)]
    #[test]
    fn preview_refuses_a_symlinked_data_file() {
        if !has_tools() { return; }
        let (dir, store, service, id) = replaced_version();
        let cache = tempfile::tempdir().unwrap();
        let data = store.preview_source(&id).unwrap().0;
        let outside = dir.path().join("outside.mp4");
        std::fs::rename(&data, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &data).unwrap();
        assert!(preview_reply(&store, &service, &id, cache.path(), &CancellationToken::new()).is_err());
    }
}
