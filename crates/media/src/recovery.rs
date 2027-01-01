//! Recovery versions and the durable publication journal for clip replacement.
use crate::{CancellationToken, MediaError};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, ErrorKind};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod platform;
#[cfg(target_os = "linux")]
pub(crate) mod spool;
#[cfg(target_os = "linux")]
pub use spool::{SpoolProof, quarantine_remove, quarantine_remove_verified};
mod session;
pub use session::RecoverySession;
#[cfg(test)]
mod tests;

const STORE_NAME: &str = ".shadowless-recovery";
const INDEX_NAME: &str = "index.json";
const INDEX_VERSION: u32 = 1;
const INDEX_HEADROOM: u64 = 64 * 1024;
/// How long a replace waits for other programs to close the clip (Windows).
const IN_USE_WAIT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub enum Retention {
    Session,
    Boot,
    #[default]
    Day,
    ThreeDays,
    Week,
    Manual,
}

impl Retention {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Boot => "boot",
            Self::Day => "24h",
            Self::ThreeDays => "3d",
            Self::Week => "7d",
            Self::Manual => "manual",
        }
    }
}

impl std::str::FromStr for Retention {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "session" => Ok(Self::Session),
            "boot" => Ok(Self::Boot),
            "24h" => Ok(Self::Day),
            "3d" => Ok(Self::ThreeDays),
            "7d" => Ok(Self::Week),
            "manual" => Ok(Self::Manual),
            _ => Err("recovery_retention must be session, boot, 24h, 3d, 7d or manual"),
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct RecoveryEntry {
    pub version_id: String,
    pub original_path: PathBuf,
    pub original_name: String,
    pub replaced_at: u64,
    pub size: u64,
    pub expires_at: Option<u64>,
    pub replaced_by: PathBuf,
    pub reason: String,
    /// This version belongs to an unfinished transaction and cannot be restored or deleted yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
}

#[derive(Debug, Default, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub struct RecoveryUsage {
    pub bytes: u64,
    pub count: usize,
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct RecoveryPage {
    pub entries: Vec<RecoveryEntry>,
    pub next: Option<usize>,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct InsufficientSpace {
    pub needed: u64,
    pub available: u64,
}

impl std::fmt::Display for InsufficientSpace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Insufficient space ({} bytes needed, {} available)",
            self.needed, self.available
        )
    }
}

impl std::error::Error for InsufficientSpace {}

#[derive(Clone, Serialize, Deserialize)]
struct Version {
    #[cfg(target_os = "linux")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    spool: Option<SpoolProof>,
    #[cfg(target_os = "linux")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    spool_committed: Option<[(i64, i64); 2]>,
    #[serde(flatten)]
    entry: RecoveryEntry,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    boot_id: Option<String>,
}

impl Version {
    fn spool_cleanup_pending(&self, _clips: &Path) -> bool {
        #[cfg(target_os = "linux")]
        return self
            .spool
            .as_ref()
            .is_some_and(|proof| proof.cleanup_pending(_clips));
        #[cfg(not(target_os = "linux"))]
        false
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Pending {
    #[cfg(target_os = "linux")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    spool_work: Option<platform::FileIdentity>,
    #[cfg(target_os = "linux")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quarantine: Option<spool::Quarantine>,
    #[cfg(target_os = "linux")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    backup_copy: Option<platform::FileIdentity>,
    id: String,
    target: PathBuf,
    backup: Option<Version>,
    consume: Option<String>,
    cross_device: bool,
    original: Option<platform::Stamp>,
    staged: Option<platform::Stamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_id: Option<platform::FileIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retained_copy: Option<platform::Stamp>,
    #[serde(default)]
    atomic_replace: bool,
}

impl Pending {
    fn stage(&self) -> PathBuf {
        self.target
            .with_file_name(format!(".shadowless-recovery-{}.tmp", self.id))
    }

    fn displaced(&self) -> PathBuf {
        self.target
            .with_file_name(format!(".shadowless-recovery-{}.original", self.id))
    }

    fn parent_available(&self) -> io::Result<bool> {
        let parent = self.target.parent().unwrap();
        match fs::canonicalize(parent) {
            Ok(path) if path == parent => {
                if let Some(expected) = self.parent_id {
                    return match platform::path_identity(parent) {
                        Ok(identity) => Ok(identity == expected),
                        Err(error) if parent_missing(&error) => Ok(false),
                        Err(error) => Err(error),
                    };
                }
                match fs::metadata(parent) {
                    Ok(meta) => Ok(meta.is_dir()),
                    Err(error) if parent_missing(&error) => Ok(false),
                    Err(error) => Err(error),
                }
            }
            Ok(_) => Ok(false),
            Err(error) if parent_missing(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Index {
    version: u32,
    clips_root: PathBuf,
    entries: Vec<Version>,
    pending: Option<Pending>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    deferred: Vec<Pending>,
}

impl Index {
    fn new(clips_root: PathBuf) -> Self {
        Self {
            version: INDEX_VERSION,
            clips_root,
            entries: Vec::new(),
            pending: None,
            deferred: Vec::new(),
        }
    }

    fn journals(&self) -> impl Iterator<Item = &Pending> {
        self.pending.iter().chain(&self.deferred)
    }

    fn consumes(&self, id: &str) -> bool {
        self.journals()
            .any(|pending| pending.consume.as_deref() == Some(id))
    }
}

/// Free bytes on the volume holding `path` (used by Core's export pre-flight).
pub fn free_space(path: &Path) -> io::Result<u64> {
    platform::free_space(path)
}

/// Conservative upper bound of an export of `source_len` bytes: a trim/export never needs more than the
/// source plus 5 % (stream copy is smaller; a re-encode with default settings stays within the source bitrate).
pub fn export_bound(source_len: u64) -> u64 {
    source_len.saturating_add(source_len / 20)
}

#[derive(Debug, Clone)]
pub struct RecoveryStore {
    clips: PathBuf,
    dir: PathBuf,
    retention: Retention,
    session: RecoverySession,
    boot_id: Option<String>,
    now: fn() -> u64,
    free_space: fn(&Path) -> io::Result<u64>,
    changed: Arc<AtomicBool>,
    repaired_clip: Arc<AtomicBool>,
}

impl RecoveryStore {
    /// The default store lives under the clips root. A configured directory can be on
    /// another filesystem and must have an existing parent.
    pub fn new(clips: &Path, configured: Option<&Path>, retention: Retention) -> io::Result<Self> {
        static SESSION: OnceLock<RecoverySession> = OnceLock::new();
        let clips = fs::canonicalize(clips)?;
        if !clips.is_dir() {
            return Err(invalid("Clips path is not a directory"));
        }
        let dir = match configured {
            Some(path) => {
                let leaf = path
                    .file_name()
                    .ok_or_else(|| invalid("Invalid recovery folder"))?;
                let parent = path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .ok_or_else(|| invalid("Recovery folder needs an existing parent"))?;
                fs::canonicalize(parent)?.join(leaf)
            }
            None => clips.join(STORE_NAME),
        };
        if clips.starts_with(&dir) {
            return Err(invalid("Recovery folder cannot contain the clips root"));
        }
        Ok(Self {
            clips,
            dir,
            retention,
            session: SESSION.get_or_init(RecoverySession::default).clone(),
            boot_id: platform::boot_id(),
            now: unix_seconds,
            free_space: platform::free_space,
            changed: Arc::new(AtomicBool::new(false)),
            repaired_clip: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn with_session(mut self, session: RecoverySession) -> Self {
        self.session = session;
        self
    }

    pub fn with_free_space(mut self, free_space: fn(&Path) -> io::Result<u64>) -> Self {
        self.free_space = free_space;
        self
    }

    /// A journal repair, a sweep or an explicit operation changed the available versions.
    pub fn changed(&self) -> bool {
        self.changed.load(Ordering::Relaxed)
    }

    pub fn repaired_clip(&self) -> bool {
        self.repaired_clip.load(Ordering::Relaxed)
    }

    pub fn list(&self) -> Result<Vec<RecoveryEntry>, MediaError> {
        let Some(mut store) = self.lock(false)? else {
            return Ok(Vec::new());
        };
        store.sweep(false)?;
        let mut entries: Vec<_> = store
            .index
            .entries
            .iter()
            .rev()
            .map(|version| {
                let mut entry = version.entry.clone();
                entry.pending = store.index.consumes(&entry.version_id)
                    || version.spool_cleanup_pending(&self.clips);
                entry
            })
            .collect();
        entries.extend(store.index.deferred.iter().filter_map(|pending| {
            let mut entry = pending.backup.as_ref()?.entry.clone();
            entry.pending = true;
            Some(entry)
        }));
        Ok(entries)
    }

    /// Lookup for a preview: the stored data file and the original name of a restorable version. Unknown, pending, missing
    /// or non-regular (symlink etc.) data is refused and the preview itself writes nothing; opening the store runs the same
    /// journal recovery as any other store access (`list`), so a preview can complete an interrupted transaction like a list would.
    /// Known limit: the file is reopened by path after this check (a local writer racing the store directory could swap it).
    pub fn preview_source(&self, id: &str) -> Result<(PathBuf, String), MediaError> {
        if !valid_version_id(id) {
            return Err(invalid("Invalid recovery version ID").into());
        }
        let Some(store) = self.lock(false)? else {
            return Err(missing_version().into());
        };
        let entry = store.index.entries.iter().find(|v| v.entry.version_id == id).ok_or_else(missing_version)?;
        if store.index.consumes(id) {
            return Err(invalid("This version belongs to an unfinished operation").into());
        }
        let name = entry.entry.original_name.clone();
        // `data_path` verified a regular, non-link file; its handle-relative path dies with the lock, so hand out the real one.
        store.data_path(id)?;
        Ok((self.dir.join(format!("{id}.clip")), name))
    }

    pub fn usage(&self) -> Result<RecoveryUsage, MediaError> {
        let entries = self.list()?;
        Ok(RecoveryUsage {
            bytes: entries
                .iter()
                .fold(0u64, |bytes, entry| bytes.saturating_add(entry.size)),
            count: entries.len(),
        })
    }

    pub fn sweep(&self) -> Result<usize, MediaError> {
        match self.lock(false)? {
            Some(mut store) => store.sweep(false),
            None => Ok(0),
        }
    }

    pub fn end_session(&self) -> Result<usize, MediaError> {
        let Some(mut store) = self.lock(false)? else {
            return Ok(0);
        };
        let removed = store.sweep(true)?;
        store.verify_directory()?;
        self.session.release(&store.dir, store.identity)?;
        Ok(removed)
    }

    pub fn delete(&self, version_id: &str) -> Result<(), MediaError> {
        let mut store = self.existing()?;
        store.sweep(false)?;
        if store.version(version_id)?.spool_cleanup_pending(&self.clips) {
            return Err(io::Error::new(ErrorKind::WouldBlock, "Spool cleanup is pending").into());
        }
        store.remove(|version| version.entry.version_id == version_id)?;
        Ok(())
    }

    pub fn empty(&self, confirmation: &str) -> Result<(), MediaError> {
        if confirmation != "confirm=EMPTY" {
            return Err(invalid("Emptying recovery requires confirm=EMPTY").into());
        }
        if let Some(mut store) = self.lock(false)? {
            store.remove(|_| true)?;
        }
        Ok(())
    }

    pub fn restore(
        &self,
        version_id: &str,
        as_copy: Option<&Path>,
        cancel: &CancellationToken,
    ) -> Result<PathBuf, MediaError> {
        self.restore_at_boundaries(version_id, as_copy, cancel, |_, _| Ok(()))
    }

    fn restore_at_boundaries(
        &self,
        version_id: &str,
        as_copy: Option<&Path>,
        cancel: &CancellationToken,
        checkpoint: impl FnMut(PublicationStep, &mut Replacement<'_>) -> Result<(), MediaError>,
    ) -> Result<PathBuf, MediaError> {
        cancel.check()?;
        let mut store = self.existing()?;
        store.sweep(false)?;
        let version = store.version(version_id)?.clone();
        if as_copy.is_none() && version.spool_cleanup_pending(&self.clips) {
            return Err(io::Error::new(ErrorKind::WouldBlock, "Spool cleanup is pending").into());
        }
        let data = store.data_path(version_id)?;
        let Some(data_info) = regular_file(&data)? else {
            return Err(missing_version().into());
        };
        if data_info.len() != version.entry.size {
            return Err(invalid("Recovery file size differs from the index").into());
        }
        if let Some(path) = as_copy {
            let path = self.copy_path(path)?;
            if regular_file(&path)?.is_some() {
                return Err(io::Error::new(
                    ErrorKind::AlreadyExists,
                    "The copy destination already exists",
                )
                .into());
            }
            let parent = path.parent().unwrap();
            self.check_space(parent, data_info.len())?;
            let stage = WorkFile::new(parent, ".shadowless-recovery-copy-")?;
            copy_data(&data, &stage.file, cancel)?;
            cancel.check()?;
            platform::rename(&stage.path, &path, false)?;
            if let Err(error) = platform::sync_dir(parent) {
                eprintln!("Shadowless: recovery copy directory sync failed: {error}");
            }
            return Ok(path);
        }

        let target = self.clip_path_lexical(&version.entry.original_path)?;
        store.check_target(&target)?;
        self.ensure_clip_parent(target.parent().unwrap())?;
        let current = regular_file(&target)?;
        let stamp = current
            .as_ref()
            .map(|meta| platform::stamp(&target, meta))
            .transpose()?;
        let parent = target.parent().unwrap();
        let cross_device = !platform::same_filesystem(parent, &store.dir)?;
        // A repaired clip can already be linked to its recovery version.
        // Renaming another link to the same inode over it would be a no-op.
        let same_file = if let Some(stamp) = stamp.as_ref().filter(|_| !cross_device) {
            platform::path_identity(&data)? == stamp.identity
        } else {
            false
        };
        if cross_device || same_file {
            self.check_space(parent, data_info.len())?;
        }
        let backup = current
            .as_ref()
            .map(|meta| self.version_for(&target, meta.len(), "restore"))
            .transpose()?;
        store.check_space(parent, 0, cross_device, current.as_ref())?;
        let transaction =
            store.begin(target, backup, Some(version_id.into()), cross_device, stamp)?;
        if cross_device || same_file {
            let stage = open_new(&transaction.path)?;
            copy_data(&data, &stage, cancel)?;
        } else {
            // Keep the indexed name until publication is durable. This stages a move
            // without duplicating bytes or moving the recovery version prematurely.
            if let Err(error) = fs::hard_link(&data, &transaction.path) {
                if !hard_link_unavailable(&error) {
                    return Err(error.into());
                }
                self.check_space(transaction.path.parent().unwrap(), data_info.len())?;
                let stage = open_new(&transaction.path)?;
                copy_data(&data, &stage, cancel)?;
            }
        }
        transaction.publish_at_boundaries(cancel, copy_data, checkpoint)
    }

    pub(crate) fn begin_replace(
        &self,
        source: &Path,
        estimate: u64,
    ) -> Result<Replacement<'_>, MediaError> {
        let source = self.clip_path(source)?;
        let original =
            regular_file(&source)?.ok_or_else(|| invalid("Original clip does not exist"))?;
        let stamp = platform::stamp(&source, &original)?;
        let parent = source.parent().unwrap();
        let backup = self.version_for(&source, original.len(), "replace")?;
        let probe = match directory(&self.dir)? {
            true => self.dir.as_path(),
            false => self.dir.parent().unwrap(),
        };
        let cross_device = !platform::same_filesystem(parent, probe)?;
        // Check before creating the directory, taking the lock, running a sweep or launching FFmpeg.
        self.preflight(
            parent,
            probe,
            estimate,
            cross_device,
            Some(&original),
            index_bytes(probe, &self.dir)?,
        )?;
        let mut store = self.lock(true)?.expect("created recovery store");
        let cross_device = !platform::same_filesystem(parent, &store.dir)?;
        store.check_space(parent, estimate, cross_device, Some(&original))?;
        store.sweep(false)?;
        let replacement = store.begin(source, Some(backup), None, cross_device, Some(stamp))?;
        open_new(&replacement.path)?;
        Ok(replacement)
    }

    fn preflight(
        &self,
        parent: &Path,
        probe: &Path,
        estimate: u64,
        cross_device: bool,
        original: Option<&Metadata>,
        index_size: u64,
    ) -> Result<(), MediaError> {
        let overhead = index_size.saturating_add(INDEX_HEADROOM);
        if cross_device {
            self.check_space(parent, estimate)?;
            self.check_space(
                probe,
                overhead.saturating_add(original.map_or(0, Metadata::len)),
            )
        } else {
            self.check_space(parent, estimate.saturating_add(overhead))?;
            self.check_space(probe, overhead)
        }
    }

    fn check_space(&self, path: &Path, needed: u64) -> Result<(), MediaError> {
        if needed > 0 {
            let available = (self.free_space)(path)?;
            if available < needed {
                return Err(MediaError::InsufficientSpace { needed, available });
            }
        }
        Ok(())
    }

    fn existing(&self) -> Result<LockedStore<'_>, MediaError> {
        self.lock(false)?.ok_or_else(|| missing_version().into())
    }

    fn lock(&self, create: bool) -> Result<Option<LockedStore<'_>>, MediaError> {
        if !directory(&self.dir)? {
            if !create {
                return Ok(None);
            }
            platform::create_store(&self.dir)?;
            platform::sync_dir(self.dir.parent().unwrap())?;
        }
        if !directory(&self.dir)? || fs::canonicalize(&self.dir)? != self.dir {
            return Err(invalid("Invalid recovery directory").into());
        }
        let directory = platform::open_store(&self.dir)?;
        let identity = platform::handle_identity(&directory)?;
        let dir = platform::store_io_path(&directory, &self.dir);
        let lock_path = dir.join("lock");
        regular_file(&lock_path)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;
        lock.try_lock().map_err(|error| match error {
            fs::TryLockError::WouldBlock => {
                io::Error::new(ErrorKind::WouldBlock, "The recovery store is busy")
            }
            fs::TryLockError::Error(error) => error,
        })?;
        let lock = StoreLock(lock);
        verify_store_directory(&dir, identity)?;
        let path = dir.join(INDEX_NAME);
        let index = if regular_file(&path)?.is_some() {
            serde_json::from_reader(io::BufReader::new(File::open(path)?))
                .map_err(io::Error::other)?
        } else {
            Index::new(self.clips.clone())
        };
        let mut store = LockedStore {
            config: self,
            _lock: lock,
            directory,
            dir,
            identity,
            index,
        };
        store.validate()?;
        store.repair()?;
        Ok(Some(store))
    }

    fn clip_path(&self, path: &Path) -> io::Result<PathBuf> {
        let path = self.clip_path_lexical(path)?;
        let parent = path.parent().unwrap();
        if fs::canonicalize(parent)? != parent {
            return Err(invalid("Recovery clip folder is linked or noncanonical"));
        }
        Ok(path)
    }

    fn clip_path_lexical(&self, path: &Path) -> io::Result<PathBuf> {
        let absolute = self.clips.join(path);
        let relative = absolute
            .strip_prefix(&self.clips)
            .map_err(|_| invalid("Path is outside the clips root"))?;
        if relative.file_name().is_none() || relative.components().any(|c| {
            !matches!(c, Component::Normal(name) if !name.to_string_lossy().starts_with(".shadowless-recovery")
                && (!cfg!(windows) || (!name.to_string_lossy().contains(':') && !name.to_string_lossy().ends_with(['.', ' ']))))
        }) || absolute.starts_with(&self.dir) {
            return Err(invalid("Invalid recovery clip path"));
        }
        Ok(absolute)
    }

    fn ensure_clip_parent(&self, path: &Path) -> io::Result<()> {
        if path == self.clips {
            return Ok(());
        }
        self.ensure_clip_parent(
            path.parent()
                .ok_or_else(|| invalid("Invalid clip parent"))?,
        )?;
        if !directory(path)? {
            match fs::create_dir(path) {
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                result => result?,
            }
            platform::sync_dir(path.parent().unwrap())?;
        }
        if fs::canonicalize(path)? != path {
            return Err(invalid("Recovery clip folder is linked or noncanonical"));
        }
        Ok(())
    }

    fn copy_path(&self, path: &Path) -> io::Result<PathBuf> {
        if !path.is_absolute() {
            return self.clip_path(path);
        }
        let name = path
            .file_name()
            .ok_or_else(|| invalid("Invalid copy destination"))?;
        let name_text = name.to_string_lossy();
        if name_text.starts_with(".shadowless-recovery")
            || (cfg!(windows) && (name_text.contains(':') || name_text.ends_with(['.', ' '])))
        {
            return Err(invalid("Invalid copy destination"));
        }
        let parent = fs::canonicalize(
            path.parent()
                .ok_or_else(|| invalid("Invalid copy destination"))?,
        )?;
        let target = parent.join(name);
        if target.starts_with(&self.dir) {
            return Err(invalid("Copy destination is inside the recovery store"));
        }
        Ok(target)
    }

    fn version_for(&self, path: &Path, size: u64, reason: &str) -> io::Result<Version> {
        let replaced_at = (self.now)();
        let expires_at = match self.retention {
            Retention::Day => Some(replaced_at.saturating_add(86_400)),
            Retention::ThreeDays => Some(replaced_at.saturating_add(3 * 86_400)),
            Retention::Week => Some(replaced_at.saturating_add(7 * 86_400)),
            _ => None,
        };
        let original_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| invalid("Clip name must be UTF-8"))?;
        Ok(Version {
            #[cfg(target_os = "linux")]
            spool: None,
            #[cfg(target_os = "linux")]
            spool_committed: None,
            entry: RecoveryEntry {
                version_id: new_id(),
                original_path: path.to_owned(),
                original_name: original_name.into(),
                replaced_at,
                size,
                expires_at,
                replaced_by: path.to_owned(),
                reason: reason.into(),
                pending: false,
            },
            session_id: (self.retention == Retention::Session)
                .then(|| self.session.id().to_owned()),
            boot_id: if self.retention == Retention::Boot {
                Some(
                    self.boot_id
                        .clone()
                        .ok_or_else(|| io::Error::other("Boot identity is unavailable"))?,
                )
            } else {
                None
            },
        })
    }
}

struct LockedStore<'a> {
    config: &'a RecoveryStore,
    _lock: StoreLock,
    directory: File,
    dir: PathBuf,
    identity: platform::FileIdentity,
    index: Index,
}

struct StoreLock(File);

impl Drop for StoreLock {
    fn drop(&mut self) {
        // On Unix, a concurrent fork can briefly share this file description
        // until exec closes its descriptor. Unlock even if that copy is still open.
        if let Err(error) = self.0.unlock() {
            eprintln!("Shadowless: recovery store unlock failed: {error}");
        }
    }
}

impl<'a> LockedStore<'a> {
    fn verify_directory(&self) -> io::Result<()> {
        verify_store_directory(&self.dir, self.identity)
    }

    fn validate(&self) -> io::Result<()> {
        if self.index.version != INDEX_VERSION {
            return Err(invalid("Unsupported recovery index version"));
        }
        if self.index.clips_root != self.config.clips {
            return Err(invalid("Recovery store belongs to another clips root"));
        }
        let mut ids = HashSet::new();
        for version in &self.index.entries {
            let id = &version.entry.version_id;
            if !valid_version_id(id) || !ids.insert(id) {
                return Err(invalid("Invalid or duplicate recovery version ID"));
            }
        }
        let mut targets = HashSet::new();
        let mut journal_ids = HashSet::new();
        let mut consumed = HashSet::new();
        let mut backups = HashSet::new();
        for pending in self.index.journals() {
            if !valid_version_id(&pending.id)
                || !journal_ids.insert(&pending.id)
                || !targets.insert(&pending.target)
                || pending
                    .consume
                    .as_ref()
                    .is_some_and(|id| !ids.contains(id) || !consumed.insert(id))
                || pending.backup.as_ref().is_some_and(|version| {
                    !valid_version_id(&version.entry.version_id)
                        || ids.contains(&version.entry.version_id)
                        || !backups.insert(&version.entry.version_id)
                        || version.entry.original_path != pending.target
                })
                || pending.backup.is_none() && pending.consume.is_none()
                || self.config.clip_path_lexical(&pending.target)? != pending.target
            {
                return Err(invalid("Invalid recovery transaction"));
            }
        }
        Ok(())
    }

    fn check_space(
        &self,
        parent: &Path,
        estimate: u64,
        cross_device: bool,
        original: Option<&Metadata>,
    ) -> Result<(), MediaError> {
        self.verify_directory()?;
        let dir = &self.dir;
        self.config.preflight(
            parent,
            dir,
            estimate,
            cross_device,
            original,
            index_bytes(dir, dir)?,
        )
    }

    fn version(&self, id: &str) -> io::Result<&Version> {
        if self.index.journals().any(|pending| {
            pending.consume.as_deref() == Some(id)
                || pending
                    .backup
                    .as_ref()
                    .is_some_and(|backup| backup.entry.version_id == id)
        }) {
            return Err(io::Error::new(
                ErrorKind::WouldBlock,
                "Recovery version is pending",
            ));
        }
        self.index
            .entries
            .iter()
            .find(|v| v.entry.version_id == id)
            .ok_or_else(missing_version)
    }

    fn data_path(&self, id: &str) -> io::Result<PathBuf> {
        if !valid_version_id(id) {
            return Err(invalid("Invalid recovery version ID"));
        }
        self.verify_directory()?;
        let path = self.dir.join(format!("{id}.clip"));
        regular_file(&path)?;
        Ok(path)
    }

    fn unlink_data(&self, path: &Path) -> io::Result<()> {
        self.verify_directory()?;
        if path.parent() != Some(self.dir.as_path()) {
            return Err(invalid("Recovery data path leaves the store"));
        }
        if regular_file(path)?.is_some() {
            platform::unlink_store_file(&self.directory, path)?;
        }
        Ok(())
    }

    fn save(&self) -> io::Result<()> {
        #[cfg(all(test, target_os = "linux"))]
        if self.index.pending.is_none()
            && self.index.entries.iter().any(|entry| entry.spool.is_some())
            && spool::FAIL_SPOOL_INDEX_SAVE.replace(false)
        {
            return Err(io::Error::other("Injected spool index save failure"));
        }
        self.verify_directory()?;
        let dir = &self.dir;
        let stage = WorkFile::new(dir, ".index-")?;
        let mut writer = io::BufWriter::new(&stage.file);
        serde_json::to_writer(&mut writer, &self.index).map_err(io::Error::other)?;
        std::io::Write::flush(&mut writer)?;
        stage.file.sync_all()?;
        platform::rename(&stage.path, &dir.join(INDEX_NAME), true)?;
        platform::sync_dir(dir)
    }

    fn sweep(&mut self, end_session: bool) -> Result<usize, MediaError> {
        self.verify_directory()?;
        let now = (self.config.now)();
        let current_session = self.config.session.id();
        let boot = self.config.boot_id.clone();
        let mut expired_sessions = HashSet::new();
        for id in self
            .index
            .entries
            .iter()
            .filter_map(|version| version.session_id.as_deref())
        {
            if id != current_session
                && !expired_sessions.contains(id)
                && !session::is_live(&self.dir, id)?
            {
                expired_sessions.insert(id.to_owned());
            }
        }
        let ending = end_session.then(|| current_session.to_owned());
        let removed = self.remove(|version| {
            version.entry.expires_at.is_some_and(|expiry| expiry <= now)
                || version
                    .session_id
                    .as_ref()
                    .is_some_and(|id| expired_sessions.contains(id) || Some(id) == ending.as_ref())
                || version
                    .boot_id
                    .as_ref()
                    .zip(boot.as_ref())
                    .is_some_and(|(a, b)| a != b)
        })?;
        for id in expired_sessions {
            self.unlink_data(&session::marker(&self.dir, &id)?)?;
        }
        Ok(removed)
    }

    fn remove(&mut self, selected: impl Fn(&Version) -> bool) -> io::Result<usize> {
        // Validate the entire set before deleting anything. Missing data can result from
        // interruption after a previous unlink but before the new index was committed.
        let mut removals = Vec::new();
        for version in &self.index.entries {
            if self.index.consumes(&version.entry.version_id)
                || version.spool_cleanup_pending(&self.config.clips)
            {
                continue;
            }
            let path = self.data_path(&version.entry.version_id)?;
            if selected(version) || regular_file(&path)?.is_none() {
                removals.push((version.entry.version_id.clone(), path));
            }
        }
        if removals.is_empty() {
            return Ok(0);
        }
        for (_, path) in &removals {
            self.unlink_data(path)?;
            self.config.changed.store(true, Ordering::Relaxed);
        }
        platform::sync_dir(&self.dir)?;
        let ids: HashSet<_> = removals.iter().map(|(id, _)| id).collect();
        self.index
            .entries
            .retain(|v| !ids.contains(&v.entry.version_id));
        self.save()?;
        Ok(removals.len())
    }

    fn begin(
        mut self,
        target: PathBuf,
        backup: Option<Version>,
        consume: Option<String>,
        cross_device: bool,
        original: Option<platform::Stamp>,
    ) -> Result<Replacement<'a>, MediaError> {
        self.check_target(&target)?;
        if file_stamp(&target)? != original {
            return Err(invalid("The original changed before recovery staging").into());
        }
        let pending = Pending {
            #[cfg(target_os = "linux")]
            spool_work: None,
            #[cfg(target_os = "linux")]
            quarantine: None,
            #[cfg(target_os = "linux")]
            backup_copy: None,
            id: new_id(),
            parent_id: Some(platform::path_identity(target.parent().unwrap())?),
            retained_copy: None,
            atomic_replace: false,
            target,
            backup,
            consume,
            cross_device,
            original,
            staged: None,
        };
        let path = pending.stage();
        if regular_file(&path)?.is_some() || regular_file(&pending.displaced())?.is_some() {
            return Err(invalid("Recovery staging path already exists").into());
        }
        if let Some(backup) = &pending.backup {
            if regular_file(&self.data_path(&backup.entry.version_id)?)?.is_some() {
                return Err(invalid("Recovery version already exists").into());
            }
        }
        if pending
            .backup
            .as_ref()
            .is_some_and(|backup| backup.session_id.is_some())
        {
            self.config.session.activate(&self.dir, self.identity)?;
        }
        self.index.pending = Some(pending);
        let replacement = Replacement {
            store: self,
            path,
            committed: false,
        };
        replacement.store.save()?;
        Ok(replacement)
    }

    fn check_target(&self, target: &Path) -> io::Result<()> {
        if self
            .index
            .journals()
            .any(|pending| pending.target == target)
        {
            return Err(io::Error::new(
                ErrorKind::WouldBlock,
                "Clip recovery is pending",
            ));
        }
        Ok(())
    }

    fn repair(&mut self) -> io::Result<()> {
        let journals: Vec<_> = self.index.journals().cloned().collect();
        for pending in journals {
            let active = self
                .index
                .pending
                .as_ref()
                .is_some_and(|p| p.id == pending.id);
            #[cfg(target_os = "linux")]
            if pending.spool_work.is_some() {
                let mut pending = pending;
                if let Err(error) = self.reconcile_spool(&mut pending) {
                    if !spool::transaction_conflict(&error) {
                        return Err(error);
                    }
                    if active {
                        eprintln!(
                            "Shadowless: deferred spool recovery for {}: {error}",
                            pending.target.display()
                        );
                    }
                    self.defer_active(&pending)?;
                }
                continue;
            }
            if !pending.parent_available()? {
                self.defer_active(&pending)?;
                continue;
            }
            let stage_exists = regular_file(&pending.stage())?.is_some();
            let target = file_stamp(&pending.target)?;
            let published = !stage_exists && pending.staged.is_some() && target == pending.staged;
            // Older journals lack a parent identity. After deferral, require
            // evidence from the clip folder before acting on a reappearing path.
            if !active
                && pending.parent_id.is_none()
                && !published
                && !stage_exists
                && !(target.is_some() && target == pending.original)
                && regular_file(&pending.displaced())?.is_none()
            {
                continue;
            }
            if published {
                self.finish(&pending)?;
            } else {
                self.abort(&pending)?;
                if target.is_none() && file_stamp(&pending.target)?.is_some() {
                    self.config.repaired_clip.store(true, Ordering::Relaxed);
                }
            }
            if !active {
                self.config.changed.store(true, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    fn defer_active(&mut self, pending: &Pending) -> io::Result<()> {
        if self.index.pending.as_ref().is_some_and(|p| p.id == pending.id) {
            self.index.deferred.push(self.index.pending.take().unwrap());
            self.save()?;
            self.config.changed.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    fn finish(&mut self, pending: &Pending) -> io::Result<()> {
        self.verify_directory()?;
        check_pending_parent(pending)?;
        platform::sync_dir(pending.target.parent().unwrap())?;
        platform::sync_dir(&self.dir)?;
        if let Some(backup) = &pending.backup {
            let path = self.data_path(&backup.entry.version_id)?;
            if !regular_file(&path)?.is_some_and(|file| file.len() == backup.entry.size) {
                return Err(invalid("Published clip is missing its recovery version"));
            }
            if pending.atomic_replace && file_stamp(&path)? != pending.retained_copy {
                return Err(invalid("Published clip's recovery version has changed"));
            }
        }
        if pending.cross_device {
            let displaced = pending.displaced();
            if let Some(stamp) = file_stamp(&displaced)? {
                if Some(stamp) != pending.original {
                    return Err(invalid("The displaced clip differs from the recovery copy"));
                }
                unlink(&displaced)?;
                platform::sync_dir(pending.target.parent().unwrap())?;
            }
        }
        if let Some(id) = &pending.consume {
            self.unlink_data(&self.data_path(id)?)?;
            platform::sync_dir(&self.dir)?;
            self.index
                .entries
                .retain(|version| &version.entry.version_id != id);
        }
        if let Some(backup) = &pending.backup {
            self.index.entries.push(backup.clone());
        }
        self.clear_journal(pending);
        self.config.changed.store(true, Ordering::Relaxed);
        self.save()
    }

    fn abort(&mut self, pending: &Pending) -> io::Result<()> {
        self.verify_directory()?;
        check_pending_parent(pending)?;
        if let Some(backup) = &pending.backup {
            let data = self.data_path(&backup.entry.version_id)?;
            if pending.atomic_replace {
                if self.abort_atomic(pending, &data)? {
                    self.index.entries.push(backup.clone());
                    self.config.changed.store(true, Ordering::Relaxed);
                }
            } else if pending.cross_device {
                if self.abort_cross_device(pending, backup, &data)? {
                    self.index.entries.push(backup.clone());
                    self.config.changed.store(true, Ordering::Relaxed);
                }
            } else if regular_file(&data)?.is_some() {
                if file_stamp(&pending.target)?.is_none() {
                    platform::rename(&data, &pending.target, false)?;
                    self.config.changed.store(true, Ordering::Relaxed);
                } else {
                    // An external writer filled the gap. Preserve both files.
                    self.index.entries.push(backup.clone());
                    self.config.changed.store(true, Ordering::Relaxed);
                }
            }
        }
        platform::sync_dir(pending.target.parent().unwrap())?;
        platform::sync_dir(&self.dir)?;
        unlink(&pending.stage())?;
        platform::sync_dir(pending.target.parent().unwrap())?;
        self.clear_journal(pending);
        self.save()
    }

    fn clear_journal(&mut self, pending: &Pending) {
        if self
            .index
            .pending
            .as_ref()
            .is_some_and(|p| p.id == pending.id)
        {
            self.index.pending = None;
        } else {
            self.index.deferred.retain(|p| p.id != pending.id);
        }
    }

    fn abort_atomic(&self, pending: &Pending, data: &Path) -> io::Result<bool> {
        self.unlink_data(&data.with_extension("copy"))?;
        let Some(backup) = file_stamp(data)? else { return Ok(false) };
        let target = file_stamp(&pending.target)?;
        if target.as_ref().zip(pending.original.as_ref())
            .is_some_and(|(target, original)| target.identity == original.identity)
        {
            self.unlink_data(data)?;
            return Ok(false);
        }
        // A writer outside Core changed the path, or filesystem recovery lost
        // the name. Keep the known durable version available in Recovery.
        if pending.retained_copy.as_ref() == Some(&backup) {
            if target.is_none() {
                let stage = pending.stage();
                unlink(&stage)?;
                let linked = !pending.cross_device && match fs::hard_link(data, &stage) {
                    Ok(()) => true,
                    Err(error) if hard_link_unavailable(&error) => false,
                    Err(error) => return Err(error),
                };
                if !linked {
                    copy_data(data, &open_new(&stage)?, &CancellationToken::new())
                        .map_err(io::Error::other)?;
                }
                platform::rename(&stage, &pending.target, false)?;
                platform::sync_dir(pending.target.parent().unwrap())?;
                self.config.changed.store(true, Ordering::Relaxed);
                return Ok(true);
            }
            return Ok(true);
        }
        Err(invalid("Cannot verify the backup after the original clip changed"))
    }

    // Keep a recovery version only when an external writer occupies the target
    // and the copy can be verified against the displaced original.
    fn abort_cross_device(
        &mut self,
        pending: &Pending,
        backup: &Version,
        data: &Path,
    ) -> io::Result<bool> {
        let displaced = pending.displaced();
        let target = file_stamp(&pending.target)?;
        let mut keep_copy = false;
        if file_stamp(&displaced)?.is_some() {
            if target.is_none() {
                platform::rename(&displaced, &pending.target, false)?;
                platform::sync_dir(pending.target.parent().unwrap())?;
                self.config.changed.store(true, Ordering::Relaxed);
            } else {
                verify_cross_device_copy(pending, backup, data)?;
                let retained = file_stamp(data)?
                    .ok_or_else(|| invalid("The verified recovery copy is missing"))?;
                if pending.retained_copy.as_ref() != Some(&retained) {
                    let journal = self
                        .index
                        .pending
                        .iter_mut()
                        .chain(&mut self.index.deferred)
                        .find(|journal| journal.id == pending.id)
                        .expect("active recovery journal");
                    journal.retained_copy = Some(retained);
                    // Preserve validation across a crash after removing the
                    // displaced original and before clearing the journal.
                    self.save()?;
                    verify_cross_device_copy(pending, backup, data)?;
                }
                unlink(&displaced)?;
                keep_copy = true;
            }
        } else if let Some(retained) = &pending.retained_copy {
            if retained.size != backup.entry.size || file_stamp(data)?.as_ref() != Some(retained) {
                return Err(invalid(
                    "The verified recovery copy changed during rollback",
                ));
            }
            keep_copy = true;
        } else if regular_file(data)?.is_some()
            && !target
                .as_ref()
                .zip(pending.original.as_ref())
                .is_some_and(|(target, original)| target.identity == original.identity)
        {
            return Err(invalid(
                "The original is unavailable during recovery rollback",
            ));
        }
        if !keep_copy {
            self.unlink_data(data)?;
        }
        self.unlink_data(&data.with_extension("copy"))?;
        Ok(keep_copy)
    }
}

/// Holds the store lock across staging, verification and publication.
pub(crate) struct Replacement<'a> {
    store: LockedStore<'a>,
    path: PathBuf,
    committed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PublicationStep {
    StageDurable,
    JournalDurable,
    BackupPrepared,
    BackupNamed,
    BackupDurable,
    Replaced,
}

impl Replacement<'_> {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn publish(self, cancel: &CancellationToken) -> Result<PathBuf, MediaError> {
        self.publish_with_copy(cancel, copy_data)
    }

    fn publish_with_copy(
        self,
        cancel: &CancellationToken,
        copy_original: impl FnOnce(&Path, &File, &CancellationToken) -> Result<(), MediaError>,
    ) -> Result<PathBuf, MediaError> {
        self.publish_at_boundaries(cancel, copy_original, |_, _| Ok(()))
    }

    fn publish_at_boundaries(
        mut self,
        cancel: &CancellationToken,
        copy_original: impl FnOnce(&Path, &File, &CancellationToken) -> Result<(), MediaError>,
        mut checkpoint: impl FnMut(PublicationStep, &mut Self) -> Result<(), MediaError>,
    ) -> Result<PathBuf, MediaError> {
        cancel.check()?;
        let mut pending = self.store.index.pending.clone().expect("active journal");
        check_pending_parent(&pending)?;
        if regular_file(&self.path)?.is_none() {
            return Err(invalid("Missing staged video").into());
        }
        if pending.consume.is_none() {
            // A restore stages an already durable recovery file or a copy that was flushed.
            OpenOptions::new()
                .write(true)
                .open(&self.path)?
                .sync_all()?;
        }
        let parent = pending.target.parent().unwrap();
        platform::sync_dir(parent)?;
        checkpoint(PublicationStep::StageDurable, &mut self)?;
        let original = file_stamp(&pending.target)?;
        if original != pending.original {
            return Err(invalid("The original changed during export or restore").into());
        }
        if let Some(backup) = &mut pending.backup {
            let replaced_at = (self.store.config.now)();
            backup.entry.expires_at = backup.entry.expires_at.map(|expires_at| {
                replaced_at.saturating_add(expires_at.saturating_sub(backup.entry.replaced_at))
            });
            backup.entry.replaced_at = replaced_at;
        }
        pending.staged = file_stamp(&self.path)?;
        pending.atomic_replace = true;
        self.store.index.pending = Some(pending.clone());
        self.store.save()?;
        checkpoint(PublicationStep::JournalDurable, &mut self)?;
        if let Some(backup) = &pending.backup {
            let data = self.store.data_path(&backup.entry.version_id)?;
            let copy = data.with_extension("copy");
            cancel.check()?;
            let linked = !pending.cross_device && match fs::hard_link(&pending.target, &copy) {
                Ok(()) => match platform::sync_existing_file(&copy) {
                    Ok(()) => true,
                    Err(error) if hard_link_unavailable(&error) => {
                        self.store.unlink_data(&copy)?;
                        false
                    }
                    Err(error) => return Err(error.into()),
                },
                Err(error) if hard_link_unavailable(&error) => false,
                Err(error) => return Err(replace_error(error)),
            };
            if !linked {
                self.store.config.check_space(&self.store.dir, backup.entry.size)?;
                copy_original(&pending.target, &open_new(&copy)?, cancel)?;
            }
            let stamp = file_stamp(&copy)?.filter(|stamp| stamp.size == backup.entry.size)
                .ok_or_else(|| invalid("The recovery backup has the wrong size"))?;
            if (linked && Some(&stamp) != original.as_ref()) || file_stamp(&pending.target)? != original {
                return Err(invalid("The original changed while preparing its recovery version").into());
            }
            checkpoint(PublicationStep::BackupPrepared, &mut self)?;
            platform::rename(&copy, &data, false)?;
            checkpoint(PublicationStep::BackupNamed, &mut self)?;
            platform::sync_dir(&self.store.dir)?;
            pending.retained_copy = Some(stamp);
            self.store.index.pending = Some(pending.clone());
            self.store.save()?;
            checkpoint(PublicationStep::BackupDurable, &mut self)?;
        }
        let waiting = Instant::now();
        loop {
            cancel.check()?;
            check_pending_parent(&pending)?;
            self.store.verify_directory()?;
            if file_stamp(&pending.target)? != original || file_stamp(&self.path)? != pending.staged {
                return Err(invalid("A clip changed before publication").into());
            }
            match platform::rename(&self.path, &pending.target, original.is_some()) {
                Ok(()) => break,
                // A player, a thumbnail or an antivirus scan may be about to close the clip. Every attempt checks it again.
                Err(error) if in_use(&error) && waiting.elapsed() < IN_USE_WAIT => std::thread::sleep(Duration::from_millis(50)),
                Err(error) => return Err(replace_error(error)),
            }
        }
        self.committed = true;
        checkpoint(PublicationStep::Replaced, &mut self)?;
        self.store.config.changed.store(true, Ordering::Relaxed);
        // Publication is the commit point. If housekeeping fails, the durable
        // journal still describes both files and the next access finishes it.
        if let Err(error) = self.store.finish(&pending) {
            eprintln!("Shadowless: recovery journal finalization deferred: {error}");
        }
        Ok(pending.target)
    }
}

fn hard_link_unavailable(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::Unsupported | ErrorKind::PermissionDenied | ErrorKind::CrossesDevices)
        || cfg!(windows) && matches!(error.raw_os_error(), Some(1 | 50))
}

impl Drop for Replacement<'_> {
    fn drop(&mut self) {
        if !self.committed {
            if let Some(pending) = self.store.index.pending.clone() {
                if let Err(error) = self.store.abort(&pending) {
                    eprintln!("Shadowless: recovery rollback deferred: {error}");
                }
            }
        }
    }
}

/// Windows refuses to replace a file that is still open elsewhere.
fn in_use(error: &io::Error) -> bool {
    cfg!(windows) && matches!(error.raw_os_error(), Some(5 | 32 | 33))
}

fn replace_error(error: io::Error) -> MediaError {
    if in_use(&error) {
        MediaError::InUse
    } else {
        error.into()
    }
}

fn verify_cross_device_copy(pending: &Pending, backup: &Version, copy: &Path) -> io::Result<()> {
    if !regular_file(copy)?.is_some_and(|meta| meta.len() == backup.entry.size)
        || file_stamp(&pending.displaced())? != pending.original
    {
        return Err(invalid("The displaced clip differs from the recovery copy"));
    }
    Ok(())
}

fn copy_data(path: &Path, mut output: &File, cancel: &CancellationToken) -> Result<(), MediaError> {
    use std::io::{Read, Write};
    let mut source = File::open(path)?;
    let mut buffer = vec![0; 1024 * 1024];
    loop {
        cancel.check()?;
        let read = source.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        output.write_all(&buffer[..read])?;
    }
    #[cfg(unix)]
    output.set_permissions(source.metadata()?.permissions())?;
    output.sync_all()?;
    Ok(())
}

fn index_bytes(probe: &Path, store: &Path) -> io::Result<u64> {
    if probe == store {
        return Ok(regular_file(&store.join(INDEX_NAME))?.map_or(0, |meta| meta.len()));
    }
    Ok(0)
}

fn verify_store_directory(path: &Path, identity: platform::FileIdentity) -> io::Result<()> {
    if platform::path_identity(path)? != identity {
        return Err(invalid("The recovery directory changed while in use"));
    }
    Ok(())
}

fn parent_missing(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

fn check_pending_parent(pending: &Pending) -> io::Result<()> {
    if !pending.parent_available()? {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            "Pending clip folder is unavailable",
        ));
    }
    Ok(())
}

struct WorkFile {
    file: File,
    path: PathBuf,
}

impl WorkFile {
    fn new(parent: &Path, prefix: &str) -> io::Result<Self> {
        let path = parent.join(format!("{prefix}{}.tmp", new_id()));
        Ok(Self {
            file: open_new(&path)?,
            path,
        })
    }
}

impl Drop for WorkFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn open_new(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

fn regular_file(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && !platform::is_link(&meta) => Ok(Some(meta)),
        Ok(_) => Err(invalid(
            "Expected a regular file without a symlink or junction",
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn file_stamp(path: &Path) -> io::Result<Option<platform::Stamp>> {
    regular_file(path)?
        .map(|meta| platform::stamp(path, &meta))
        .transpose()
}

fn directory(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && !platform::is_link(&meta) => Ok(true),
        Ok(_) => Err(invalid("Expected an unlinked recovery directory")),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn unlink(path: &Path) -> io::Result<()> {
    if regular_file(path)?.is_some() {
        fs::remove_file(path)?;
    }
    Ok(())
}

pub fn valid_version_id(id: &str) -> bool {
    id.len() == 56
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn new_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{nanos:032x}{:08x}{:016x}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

fn missing_version() -> io::Error {
    io::Error::new(ErrorKind::NotFound, "Recovery version not found")
}

pub(crate) fn export_estimate(
    source_size: u64,
    duration: std::time::Duration,
    video_kbps: Option<u32>,
    reencode_video: bool,
    encoded_audio_tracks: Option<usize>,
) -> u64 {
    // Stream copy can include preroll up to the preceding keyframe. Use the whole
    // input size as a floor. CRF and VBR sizes are estimates, not hard limits.
    let rate = u64::from(video_kbps.unwrap_or(if reencode_video { 20_000 } else { 0 }))
        .saturating_add((encoded_audio_tracks.unwrap_or(0) as u64).saturating_mul(192));
    let encoded_bytes = rate
        .saturating_mul(125)
        .saturating_mul(duration.as_secs().saturating_add(1));
    let base = source_size.saturating_add(encoded_bytes);
    base.saturating_add(base / 4)
}

pub(crate) fn verify_export(
    output: &crate::ClipInfo,
    expected_audio: usize,
    length: std::time::Duration,
    source_duration: std::time::Duration,
    precise_video: bool,
) -> Result<(), MediaError> {
    use crate::StreamKind;
    use std::time::Duration;

    let video = output
        .video()
        .filter(|v| v.width > 0 && v.height > 0 && !v.codec.is_empty());
    let audio = output
        .streams
        .iter()
        .filter(|stream| {
            stream.kind == StreamKind::Audio
                && stream.channels.is_some_and(|n| n > 0)
                && stream.codec.as_ref().is_some_and(|codec| !codec.is_empty())
        })
        .count();
    // Fast mode can include an entire GOP of preroll. Precise mode still needs
    // room for frame rounding and audio encoder delay.
    let tolerance = Duration::from_millis(500);
    let maximum = if precise_video {
        length
    } else {
        source_duration
    };
    let video_count = output
        .streams
        .iter()
        .filter(|stream| stream.kind == StreamKind::Video)
        .count();
    let audio_count = output
        .streams
        .iter()
        .filter(|stream| stream.kind == StreamKind::Audio)
        .count();
    // The MP4 muxer can add a timed data stream for embedded chapter markers.
    let unexpected_data = output.streams.iter().any(|stream| {
        stream.kind == StreamKind::Other && stream.codec.as_deref() != Some("bin_data")
    });
    if video.is_none()
        || video_count != 1
        || audio != expected_audio
        || audio_count != expected_audio
        || unexpected_data
        || output.duration > maximum.saturating_add(tolerance)
        || output.duration.saturating_add(tolerance) < length
    {
        return Err(MediaError::InvalidExport);
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod lock_tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, RecoveryStore, PathBuf) {
        let clips = tempfile::tempdir().unwrap();
        let store = RecoveryStore::new(clips.path(), None, Retention::Manual).unwrap();
        let original = store.clips.join("clip.mp4");
        fs::write(&original, b"original").unwrap();
        (clips, store, original)
    }

    #[test]
    fn cancelled_replacement_unlocks_with_an_inherited_descriptor() {
        let (_clips, store, original) = fixture();
        let replacement = store.begin_replace(&original, 1024).unwrap();
        let stage = replacement.path().to_owned();
        fs::write(&stage, b"partial export").unwrap();
        // A duplicate shares the flock just like a descriptor inherited by a
        // child between fork and exec. Keep it open across the next store access.
        let inherited = replacement.store._lock.0.try_clone().unwrap();
        assert!(matches!(
            store.list(),
            Err(MediaError::Io(error)) if error.kind() == ErrorKind::WouldBlock
        ));

        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(matches!(
            replacement.publish(&cancel),
            Err(MediaError::Cancelled)
        ));
        assert_eq!(fs::read(&original).unwrap(), b"original");
        assert!(!stage.exists());
        let index: Index =
            serde_json::from_reader(File::open(store.dir.join(INDEX_NAME)).unwrap()).unwrap();
        assert!(index.pending.is_none());
        assert!(store.list().unwrap().is_empty());
        drop(inherited);
    }

    #[test]
    fn published_replacement_unlocks_with_an_inherited_descriptor() {
        let (_clips, store, original) = fixture();
        let replacement = store.begin_replace(&original, 1024).unwrap();
        fs::write(replacement.path(), b"edited").unwrap();
        let inherited = replacement.store._lock.0.try_clone().unwrap();

        replacement.publish(&CancellationToken::new()).unwrap();
        assert_eq!(fs::read(&original).unwrap(), b"edited");
        let entries = store.list().unwrap();
        assert_eq!(entries.len(), 1);
        store
            .restore(&entries[0].version_id, None, &CancellationToken::new())
            .unwrap();
        assert_eq!(fs::read(&original).unwrap(), b"original");
        drop(inherited);
    }
}
