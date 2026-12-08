use super::{invalid, new_id, open_new, platform, regular_file, valid_version_id};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Clones share the creating Core's lifetime and its per-store session leases.
#[derive(Debug, Clone)]
pub struct RecoverySession(Arc<Session>);

#[derive(Debug)]
struct Session {
    id: String,
    leases: Mutex<HashMap<platform::FileIdentity, File>>,
}

impl Default for RecoverySession {
    fn default() -> Self {
        Self(Arc::new(Session {
            id: new_id(),
            leases: Mutex::new(HashMap::new()),
        }))
    }
}

impl RecoverySession {
    pub(super) fn id(&self) -> &str {
        &self.0.id
    }

    pub(super) fn activate(&self, dir: &Path, identity: platform::FileIdentity) -> io::Result<()> {
        let mut leases = self
            .0
            .leases
            .lock()
            .map_err(|_| io::Error::other("Recovery session lock poisoned"))?;
        if !leases.contains_key(&identity) {
            let path = marker(dir, self.id())?;
            let file = open_new(&path)?;
            file.lock()?;
            if let Err(error) = platform::sync_dir(dir) {
                drop(file);
                let _ = fs::remove_file(path);
                return Err(error);
            }
            leases.insert(identity, file);
        }
        Ok(())
    }

    pub(super) fn release(&self, dir: &Path, identity: platform::FileIdentity) -> io::Result<()> {
        let mut leases = self
            .0
            .leases
            .lock()
            .map_err(|_| io::Error::other("Recovery session lock poisoned"))?;
        if let Some(file) = leases.remove(&identity) {
            drop(file);
            match fs::remove_file(marker(dir, self.id())?) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                result => result?,
            }
        }
        Ok(())
    }
}

pub(super) fn marker(dir: &Path, id: &str) -> io::Result<PathBuf> {
    if !valid_version_id(id) {
        return Err(invalid("Invalid recovery session ID"));
    }
    Ok(dir.join(format!(".session-{id}")))
}

pub(super) fn is_live(dir: &Path, id: &str) -> io::Result<bool> {
    let path = marker(dir, id)?;
    if regular_file(&path)?.is_none() {
        return Ok(false);
    }
    let file = match OpenOptions::new().read(true).write(true).open(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        result => result?,
    };
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error),
    }
}
