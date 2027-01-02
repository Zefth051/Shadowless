//! Recovery commands share the media worker machinery and clips root.
use super::{ClientId, Core, Feed, LINE_LIMIT};
use crate::library;
#[cfg(target_os = "linux")]
use crate::spool;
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
                    shadowless_diagnostics::notice!("Shadowless: recovery shutdown sweep: {error}");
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
    #[cfg(target_os = "linux")]
    SpoolList(Vec<PathBuf>, usize, Option<&'static str>),
    #[cfg(target_os = "linux")]
    SpoolRecover(Vec<PathBuf>, Config, shadowless_media::ToolPaths, String),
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

    /// Spool recovery writes through the Recovery Store of the spool's own output root, not the store the media
    /// worker observes, so its change flag is invisible there: always report the recovery list as changed.
    pub(super) fn changes_another_store(&self) -> bool {
        #[cfg(target_os = "linux")]
        if matches!(self, Self::SpoolRecover(..)) {
            return true;
        }
        false
    }

    pub(super) fn is_restore(&self) -> bool {
        if matches!(self, Self::Restore(..)) {
            return true;
        }
        #[cfg(target_os = "linux")]
        if matches!(self, Self::SpoolRecover(..)) {
            return true;
        }
        false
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
            #[cfg(target_os = "linux")]
            Self::SpoolList(roots, offset, warning) => spool_reply(&roots, offset, warning),
            #[cfg(target_os = "linux")]
            Self::SpoolRecover(roots, config, tools, id) => {
                let root = spool::locate(&roots, &id)?;
                let spool_store = config.open(&root)?;
                spool::recover(&root, &id, &spool_store, &tools, cancel)?;
                Ok("ok".into())
            }
            Self::Preview(_) => unreachable!("previews need the media tools and run in ipc::media"),
        }
    }
}

#[cfg(target_os = "linux")]
fn spool_reply(
    roots: &[PathBuf],
    offset: usize,
    warning: Option<&str>,
) -> Result<String, MediaError> {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    struct Page {
        cursor: usize,
        roots: Vec<PathBuf>,
        entries: Arc<Vec<spool::Orphan>>,
        position: usize,
    }
    // Keep numeric offsets for existing clients. Returned continuation values
    // refer to a bounded immutable snapshot so live leases cannot shift pages.
    const FIRST_CURSOR: usize = 1_000_000_000;
    static PAGES: Mutex<(usize, VecDeque<Page>)> = Mutex::new((FIRST_CURSOR, VecDeque::new()));

    let (entries, start) = if offset >= FIRST_CURSOR {
        let pages = PAGES
            .lock()
            .map_err(|_| std::io::Error::other("Spool pages unavailable"))?;
        let page = pages
            .1
            .iter()
            .find(|page| page.cursor == offset && page.roots == roots)
            .ok_or(MediaError::InvalidSource(
                "Spool page expired; refresh the list",
            ))?;
        (Arc::clone(&page.entries), page.position)
    } else {
        (Arc::new(scan_spool_roots(roots)?), offset)
    };
    let mut pages = PAGES
        .lock()
        .map_err(|_| std::io::Error::other("Spool pages unavailable"))?;
    let cursor = pages.0;
    let page_reply = |sessions: &[serde_json::Value], next: Option<usize>| {
        let mut page = serde_json::json!({"sessions": sessions, "next": next});
        if let Some(warning) = warning {
            page["warning"] = warning.into();
        }
        json_reply(page)
    };
    let mut sessions = Vec::new();
    let mut reply = page_reply(&sessions, None)?;
    let mut position = start;
    for entry in entries.iter().skip(start) {
        sessions.push(serde_json::json!({
            "id": entry.id, "class": entry.class.as_str(), "detail": entry.detail,
        }));
        let next = (position + 1 < entries.len()).then_some(cursor);
        match page_reply(&sessions, next) {
            Ok(value) => {
                reply = value;
                position += 1;
            }
            Err(error) if sessions.len() == 1 => return Err(error),
            Err(_) => break,
        }
    }
    if position > start && position < entries.len() {
        pages.0 = cursor.checked_add(1).unwrap_or(FIRST_CURSOR);
        if pages.1.len() == 8 {
            pages.1.pop_front();
        }
        pages.1.push_back(Page {
            cursor,
            roots: roots.to_vec(),
            entries,
            position,
        });
    }
    Ok(reply)
}

#[cfg(target_os = "linux")]
fn scan_spool_roots(roots: &[PathBuf]) -> std::io::Result<Vec<spool::Orphan>> {
    let mut entries = std::collections::BTreeMap::<String, spool::Orphan>::new();
    let mut failure = None;
    let mut healthy = false;
    for root in roots {
        // One unreadable or replaced former output folder must not hide orphans in the healthy ones.
        let found = match spool::scan(root) {
            Ok(found) => { healthy = true; found }
            Err(error) => {
                shadowless_diagnostics::notice!("Shadowless: spool scan skipped {}: {error}", root.display());
                failure.get_or_insert(error);
                continue;
            }
        };
        for entry in found {
            entries
                .entry(entry.id.clone())
                .and_modify(|duplicate| {
                    duplicate.class = spool::Class::UnrecoverableKeep;
                    duplicate.detail =
                        Some("Spool session ID is ambiguous across output roots".into());
                })
                .or_insert(entry);
        }
    }
    match failure {
        Some(error) if !healthy => Err(error),
        _ => Ok(entries.into_values().collect()),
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
        #[cfg(target_os = "linux")]
        if line == "subscribe" && self.has_orphan_audio_spool() {
            // The startup scan predates subscription. Replay the usual recovery
            // notification after acknowledging the subscription.
            self.clients.get_mut(&id).unwrap().subscribed = true;
            self.reply(id, "ok".into());
            self.reply(id, "event recovery-changed".into());
            return true;
        }
        let mut fields = line.split_ascii_whitespace();
        if fields.next() != Some("recovery") {
            return false;
        }
        #[cfg(target_os = "linux")]
        if fields.clone().next() == Some("spool-dismiss") {
            fields.next();
            let result = (|| {
                let id = fields.next().filter(|id| spool::valid_session_id(id))
                    .ok_or_else(|| "usage: recovery spool-dismiss <session-id>".to_owned())?;
                if fields.next().is_some() {
                    return Err("usage: recovery spool-dismiss <session-id>".into());
                }
                let (roots, _) = self.spool_roots().map_err(|error| error.to_string())?;
                let root = spool::locate(&roots, id).map_err(|error| error.to_string())?;
                spool::dismiss(&root, id).map_err(|error| error.to_string())
            })();
            match result {
                Ok(()) => {
                    self.recovery_events(true, false);
                    self.reply(id, "ok".into());
                }
                Err(error) => self.reply(id, format!("err {error}")),
            }
            return true;
        }
        #[cfg(target_os = "linux")]
        if matches!(fields.clone().next(), Some("spool-list" | "spool-recover")) {
            let result = self
                .spool_command(fields)
                .and_then(|command| self.start_recovery_worker(id, command));
            if let Err(error) = result {
                self.reply(id, format!("err {error}"));
            }
            return true;
        }
        let result = Command::parse(fields).ok_or(
            "usage: recovery list [offset] | restore <version_id> [--as-copy <escaped-path>] | delete <version_id> | preview <version_id> | usage | empty confirm=EMPTY | sweep",
        ).and_then(|command| self.start_recovery_worker(id, command));
        if let Err(error) = result {
            self.reply(id, format!("err {error}"));
        }
        true
    }

    #[cfg(target_os = "linux")]
    fn spool_command(
        &self,
        mut fields: std::str::SplitAsciiWhitespace<'_>,
    ) -> Result<Command, &'static str> {
        let (roots, warning) = self
            .spool_roots()
            .map_err(|_| "Could not read spool output roots")?;
        let usage = "usage: recovery spool-list [offset] | spool-recover <session-id>";
        let command = match fields.next() {
            Some("spool-list") => {
                let offset = fields.next().map_or(Ok(0), str::parse).map_err(|_| usage)?;
                Command::SpoolList(roots, offset, warning)
            }
            Some("spool-recover") => {
                let id = fields
                    .next()
                    .filter(|id| spool::valid_session_id(id))
                    .ok_or(usage)?;
                Command::SpoolRecover(
                    roots,
                    self.recovery_config(),
                    self.media.tools.clone(),
                    id.into(),
                )
            }
            _ => return Err(usage),
        };
        if fields.next().is_some() {
            return Err(usage);
        }
        Ok(command)
    }

    #[cfg(target_os = "linux")]
    fn spool_roots(&self) -> std::io::Result<(Vec<PathBuf>, Option<&'static str>)> {
        let current = self
            .clips_dir
            .as_ref()
            .ok_or_else(|| std::io::Error::other("Unsupported"))?;
        let anchor = self.default_clips_dir.as_ref().unwrap_or(current);
        let mut roots = self.recovery_roots.clone();
        roots.insert(current.clone());
        roots.insert(anchor.clone());
        let warning = match spool::previous_roots(anchor) {
            Ok(previous) => {
                roots.extend(previous);
                None
            }
            Err(error) => {
                shadowless_diagnostics::notice!("Shadowless: could not read spool output roots: {error}");
                Some("Could not read spool output roots from the history journal")
            }
        };
        // One folder, one entry: the configured path may reach a journaled root through a symlinked ancestor, and a
        // session found under both names would read as ambiguous.
        let roots: std::collections::BTreeSet<_> = roots.iter().map(|root| spool::resolve_root(root)).collect();
        let roots: Vec<_> = roots.into_iter().collect();
        Ok((roots, warning))
    }

    #[cfg(target_os = "linux")]
    fn has_orphan_audio_spool(&self) -> bool {
        self.spool_roots()
            .and_then(|(roots, _)| scan_spool_roots(&roots))
            .is_ok_and(|sessions| {
                sessions
                    .iter()
                    .any(|entry| entry.class != spool::Class::NothingToRecover)
            })
    }

    #[cfg(target_os = "linux")]
    pub(super) fn journal_spool_output_root(&mut self) -> std::io::Result<()> {
        if let (Some(anchor), Some(current)) = (&self.default_clips_dir, &self.clips_dir) {
            self.recovery_roots.insert(current.clone());
            spool::remember_root(anchor, current)?;
        }
        Ok(())
    }

    pub(super) fn sweep_recovery_on_start(&mut self) {
        if let Some(dir) = self.clips_dir.clone().filter(|dir| dir.is_dir()) {
            if sweep_interrupted_finalization(&dir) {
                // The clip itself was never replaced: it keeps its original per-application tracks.
                self.overlay_toast("saved", "Clip kept with original audio tracks", "");
            }
            self.recovery_roots.insert(dir.clone());
            let result = (|| -> Result<(bool, bool), MediaError> {
                let store = self.recovery_config().open(&dir)?;
                store.sweep()?;
                Ok((store.changed(), store.repaired_clip()))
            })();
            match result {
                Ok((recovery, library)) => self.recovery_events(recovery, library),
                Err(error) => shadowless_diagnostics::notice!("Shadowless: recovery startup sweep: {error}"),
            }
            #[cfg(target_os = "linux")]
            {
                if let Err(error) = self.journal_spool_output_root() {
                    shadowless_diagnostics::notice!("Shadowless: spool output roots journal: {error}");
                }
                self.recovery_events(self.has_orphan_audio_spool(), false);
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

/// Temporary outputs of save-time finalization (category mix, chapters, track layout) and replays that were still being
/// written (`UNFINISHED_REPLAY` of the Windows engine), left by a crash or power loss.
/// Core is single-instance and runs this before any capture, so none of them can be in use. Checks the clips folder
/// and its game subfolders; returns whether an interrupted category mix was found.
fn sweep_interrupted_finalization(clips: &std::path::Path) -> bool {
    const PREFIXES: [&str; 4] = [".shadowless-categories-", ".shadowless-chapters-", ".shadowless-layout-", ".shadowless-replay-"];
    let mut interrupted_mix = false;
    let mut sweep = |dir: &std::path::Path| {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Some(prefix) = PREFIXES.iter().find(|prefix| name.starts_with(**prefix)) else { continue };
            if entry.file_type().is_ok_and(|kind| kind.is_file()) && std::fs::remove_file(entry.path()).is_ok() {
                interrupted_mix |= *prefix == PREFIXES[0];
                shadowless_diagnostics::notice!("Shadowless: removed interrupted finalization file {name}");
            }
        }
    };
    sweep(clips);
    if let Ok(entries) = std::fs::read_dir(clips) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) && !entry.file_name().to_string_lossy().starts_with('.') {
                sweep(&entry.path());
            }
        }
    }
    interrupted_mix
}

#[cfg(test)]
mod finalization_sweep_tests {
    #[test]
    fn interrupted_finalization_files_are_removed_and_clips_kept() {
        let clips = tempfile::tempdir().unwrap();
        let game = clips.path().join("Game");
        std::fs::create_dir(&game).unwrap();
        for path in [clips.path().join(".shadowless-categories-a1"), game.join(".shadowless-chapters-b2"),
            clips.path().join(".shadowless-replay-Clip.part"), clips.path().join("Replay.mkv"), clips.path().join(".shadowless-recovery")] {
            std::fs::write(path, b"x").unwrap();
        }
        assert!(super::sweep_interrupted_finalization(clips.path()));
        let mut left: Vec<_> = walk(clips.path());
        left.sort();
        assert_eq!(left, [".shadowless-recovery", "Game", "Replay.mkv"]);
        assert!(std::fs::read_dir(&game).unwrap().next().is_none());
        assert!(!super::sweep_interrupted_finalization(clips.path()));
    }

    fn walk(dir: &std::path::Path) -> Vec<String> {
        std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect()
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

    #[cfg(target_os = "linux")]
    #[test]
    fn spool_list_reports_orphans_without_changing_regular_recovery_list() {
        let _serial = crate::test_serial();
        let clips = tempfile::tempdir().unwrap();
        let session = spool::open_session(clips.path()).unwrap();
        let path = session.env_value().to_path_buf();
        let id = path.file_name().unwrap().to_string_lossy().into_owned();
        let store = RecoveryStore::new(clips.path(), None, Retention::Manual).unwrap();
        let cancel = CancellationToken::new();
        let list = || {
            let response = Command::SpoolList(vec![clips.path().into()], 0, None).run(&store, &cancel).unwrap();
            serde_json::from_str::<serde_json::Value>(response.strip_prefix("recovery ").unwrap()).unwrap()
        };
        assert_eq!(list()["sessions"], serde_json::json!([]));
        drop(session);
        assert_eq!(list()["sessions"][0]["id"], id);
        std::fs::write(path.join("session.json"), b"{").unwrap();
        assert_eq!(list()["sessions"][0]["class"], "unrecoverable-keep");
        assert_eq!(Command::List(0).run(&store, &cancel).unwrap(), r#"recovery {"entries":[],"next":null}"#);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spool_list_keeps_page_positions_when_leases_and_files_change() {
        let _serial = crate::test_serial();
        let clips = tempfile::tempdir().unwrap();
        let roots = vec![clips.path().to_path_buf()];
        let mut paths = std::collections::BTreeMap::new();
        for _ in 0..65 {
            let session = spool::open_session(clips.path()).unwrap();
            let path = session.env_value().to_path_buf();
            let id = path.file_name().unwrap().to_string_lossy().into_owned();
            paths.insert(id, path);
        }
        let list = |offset| {
            let reply = spool_reply(&roots, offset, None).unwrap();
            serde_json::from_str::<serde_json::Value>(reply.strip_prefix("recovery ").unwrap())
                .unwrap()
        };
        let first = list(0);
        let offset = first["next"].as_u64().unwrap() as usize;
        let count = first["sessions"].as_array().unwrap().len();
        let expected_next = paths.keys().nth(count).unwrap().clone();
        let first_id = paths.keys().next().unwrap();
        spool::dismiss(clips.path(), first_id).unwrap();
        let _busy = spool::open_session(clips.path()).unwrap();
        let next = list(offset);
        assert_eq!(next["sessions"][0]["id"], expected_next);
        assert_eq!(next["next"], serde_json::Value::Null);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spool_root_journal_survives_two_output_switches_and_restart() {
        let _serial = crate::test_serial();
        let anchor = tempfile::tempdir().unwrap();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let new_core = || {
            let (mut core, _) = Core::new(
                Box::new(crate::MockBackend::new(anchor.path().to_owned())),
                contracts::AudioPlan::Mixed,
            )
            .unwrap();
            core.default_clips_dir = Some(anchor.path().to_owned());
            core.clips_dir = core.default_clips_dir.clone();
            core
        };
        let mut core = new_core();
        let mut sessions = Vec::new();
        for root in [first.path(), second.path()] {
            core.clips_dir = Some(root.to_owned());
            core.journal_spool_output_root().unwrap();
            core.journal_spool_output_root().unwrap();
            let session = spool::open_session(root).unwrap();
            sessions.push((session.env_value().file_name().unwrap().to_owned(), root));
        }
        drop(core);

        let restarted = new_core();
        let (roots, warning) = restarted.spool_roots().unwrap();
        assert_eq!(warning, None);
        let orphans = scan_spool_roots(&roots).unwrap();
        assert_eq!(orphans.len(), 2);
        for (id, root) in sessions {
            let id = id.to_str().unwrap();
            assert!(orphans.iter().any(|entry| entry.id == id));
            assert_eq!(spool::locate(&roots, id).unwrap(), root);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spool_current_root_works_with_corrupt_history() {
        let _serial = crate::test_serial();
        let anchor = tempfile::tempdir().unwrap();
        let clips = tempfile::tempdir().unwrap();
        spool::remember_root(anchor.path(), clips.path()).unwrap();
        let history = anchor.path().join(".shadowless-spool/roots.json");
        std::fs::write(&history, b"{").unwrap();
        let (mut core, _) = Core::new(
            Box::new(crate::MockBackend::new(clips.path().into())),
            contracts::AudioPlan::Mixed,
        )
        .unwrap();
        core.default_clips_dir = Some(anchor.path().into());
        core.clips_dir = Some(clips.path().into());
        let session = spool::open_session(clips.path()).unwrap();
        let dir = session.env_value().to_owned();
        let id = dir.file_name().unwrap().to_str().unwrap();
        drop(session);
        let store = RecoveryStore::new(clips.path(), None, Retention::Manual).unwrap();
        let reply = core
            .spool_command("spool-list".split_ascii_whitespace())
            .unwrap()
            .run(&store, &CancellationToken::new())
            .unwrap();
        let page: serde_json::Value =
            serde_json::from_str(reply.strip_prefix("recovery ").unwrap()).unwrap();
        assert_eq!(page["sessions"][0]["id"], id);
        assert_eq!(
            page["warning"],
            "Could not read spool output roots from the history journal"
        );
        let recover = format!("spool-recover {id}");
        let Command::SpoolRecover(roots, _, _, _) =
            core.spool_command(recover.split_ascii_whitespace()).unwrap()
        else {
            panic!("expected a spool recovery command");
        };
        assert_eq!(spool::locate(&roots, id).unwrap(), clips.path());
        let recover_command = core.spool_command(recover.split_ascii_whitespace()).unwrap();
        assert!(recover_command.changes_another_store(), "spool recovery must always notify recovery-changed");
        assert!(!Command::List(0).changes_another_store());
        assert!(core.recovery_input(0, &format!("recovery spool-dismiss {id}")));
        assert!(spool::scan(clips.path()).unwrap().is_empty());
        assert!(dir.is_dir());
        assert_eq!(std::fs::read(history).unwrap(), b"{");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_broken_former_root_does_not_hide_healthy_roots() {
        let _serial = crate::test_serial();
        let (broken, healthy, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        // A symlinked spool root is refused (not NotFound), like an unreadable or replaced former output folder.
        std::os::unix::fs::symlink(outside.path(), broken.path().join(".shadowless-spool")).unwrap();
        let session = spool::open_session(healthy.path()).unwrap();
        let id = session.env_value().file_name().unwrap().to_str().unwrap().to_owned();
        drop(session);
        let roots = vec![broken.path().to_owned(), healthy.path().to_owned()];
        let orphans = scan_spool_roots(&roots).unwrap();
        assert_eq!(orphans.len(), 1);
        assert_eq!(orphans[0].id, id);
        assert_eq!(spool::locate(&roots, &id).unwrap(), healthy.path());
        assert!(spool::locate(&roots[..1], &id).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spool_list_and_dismiss_find_a_journaled_previous_output_root() {
        let _serial = crate::test_serial();
        let anchor = tempfile::tempdir().unwrap();
        let former = tempfile::tempdir().unwrap();
        let current = tempfile::tempdir().unwrap();
        spool::remember_root(anchor.path(), former.path()).unwrap();
        let session = spool::open_session(former.path()).unwrap();
        let id = session
            .env_value()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        drop(session);
        let mut roots = spool::previous_roots(anchor.path()).unwrap();
        assert_eq!(roots, [former.path()]);
        roots.push(current.path().to_path_buf());
        let reply = spool_reply(&roots, 0, None).unwrap();
        assert!(reply.contains(&id));
        let located = spool::locate(&roots, &id).unwrap();
        assert_eq!(located, former.path());
        spool::dismiss(&located, &id).unwrap();
        assert!(!spool_reply(&roots, 0, None).unwrap().contains(&id));
    }

    #[test]
    fn restore_over_a_live_marker_journal_is_refused_then_works_once_finalized() {
        if !["ffmpeg", "ffprobe"].iter().all(|t| std::process::Command::new(t).arg("-version").output().is_ok_and(|o| o.status.success())) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("Recording_x.mp4");
        assert!(std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=s=96x64:r=12", "-f", "lavfi", "-i", "sine=frequency=440", "-t", "3", "-c:v", "mpeg4", "-c:a", "aac", "-y"])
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
            .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=s=96x64:r=12", "-f", "lavfi", "-i", "sine=frequency=440", "-t", "4", "-c:v", "mpeg4", "-c:a", "aac", "-y"])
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
