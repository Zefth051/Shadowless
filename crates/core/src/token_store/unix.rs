use super::valid;
use crate::private_fs::{effective_uid, open_private_directory, same_inode};
use std::fs::{self, File, OpenOptions, Permissions, TryLockError};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const PRIMARY: &str = "restore_token";
const BACKUP: &str = "restore_token.bak";
const MAX_FILE_LEN: u64 = 1024;

/// The per-user portal token store. All Core instances sharing a portal
/// grant use the same dedicated directory, including across token rotation.
pub struct RestoreTokenStore {
    directory: PathBuf,
}

impl RestoreTokenStore {
    pub fn open(directory: impl AsRef<Path>) -> io::Result<Self> {
        let directory = std::path::absolute(directory)?;
        open_private_directory(&directory, true)?;
        Ok(Self { directory })
    }

    pub fn load(&self) -> io::Result<Option<String>> {
        open_private_directory(&self.directory, false)?;
        self.load_token()
    }

    pub fn save(&self, token: &str) -> io::Result<()> {
        let lock = self.lock(Duration::ZERO)?;
        self.save_token(token, &lock)
    }

    /// Imports a valid token written by GSR, whose file can have legacy permissions.
    pub fn adopt_from_gsr(&self, path: &Path) -> io::Result<bool> {
        let lock = self.lock(Duration::ZERO)?;
        self.adopt(path, false, &lock)
    }

    pub(crate) fn begin(&self, timeout: Duration) -> io::Result<PortalSession> {
        let lock = self.lock(timeout)?;
        let token = self.load_token()?.unwrap_or_default();
        let scratch = StagedFile::write(&self.directory, token.as_bytes())?;
        Ok(PortalSession { scratch, lock })
    }

    fn lock(&self, timeout: Duration) -> io::Result<File> {
        let directory = open_private_directory(&self.directory, false)?;
        let started = Instant::now();
        loop {
            match directory.try_lock() {
                Ok(()) => return Ok(directory),
                Err(TryLockError::Error(error)) => return Err(error),
                Err(TryLockError::WouldBlock) => {
                    let remaining = timeout.saturating_sub(started.elapsed());
                    if remaining.is_zero() {
                        return Err(io::Error::new(
                            ErrorKind::WouldBlock,
                            "Portal session is active",
                        ));
                    }
                    thread::sleep(Duration::from_millis(10).min(remaining));
                }
            }
        }
    }

    fn load_token(&self) -> io::Result<Option<String>> {
        match read_token(&self.directory.join(PRIMARY), true)? {
            Some(token) => Ok(Some(token)),
            None => read_token(&self.directory.join(BACKUP), true),
        }
    }

    fn save_token(&self, token: &str, lock: &File) -> io::Result<()> {
        if !valid(token) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "Invalid portal restore token",
            ));
        }
        let staged = StagedFile::write(&self.directory, token.as_bytes())?;
        if let Some(previous) = read_token(&self.directory.join(PRIMARY), true)? {
            if previous == token {
                return Ok(());
            }
            let backup = StagedFile::write(&self.directory, previous.as_bytes())?;
            fs::rename(&backup.0, self.directory.join(BACKUP))?;
        }
        fs::rename(&staged.0, self.directory.join(PRIMARY))?;
        lock.sync_all()
    }

    fn adopt(&self, source: &Path, private: bool, lock: &File) -> io::Result<bool> {
        let Some(token) = read_token(source, private)? else {
            return Ok(false);
        };
        if self.load_token()?.as_deref() != Some(&token) {
            self.save_token(&token, lock)?;
        }
        Ok(true)
    }
}

pub(crate) struct PortalSession {
    scratch: StagedFile,
    // Keep the directory locked until after the handoff file is removed.
    lock: File,
}

impl PortalSession {
    pub(crate) fn token_file(&self) -> &Path {
        &self.scratch.0
    }

    pub(crate) fn adopt(&self, store: &RestoreTokenStore) -> io::Result<bool> {
        store.adopt(self.token_file(), true, &self.lock)
    }
}

fn read_token(path: &Path, private: bool) -> io::Result<Option<String>> {
    let entry = match fs::symlink_metadata(path) {
        Ok(entry) => entry,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if !entry.is_file()
        || entry.uid() != effective_uid()
        || (private && entry.mode() & 0o7777 != 0o600)
    {
        return Ok(None);
    }
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if !same_inode(&entry, &file.metadata()?) {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE_LEN + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_LEN {
        return Ok(None);
    }
    Ok(std::str::from_utf8(&bytes)
        .ok()
        .map(str::trim)
        .filter(|t| valid(t))
        .map(str::to_owned))
}

struct StagedFile(PathBuf);

impl StagedFile {
    fn write(directory: &Path, contents: &[u8]) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let path = directory.join(format!(
                ".tok.{}.{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let mut file = match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(file) => file,
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            };
            let staged = Self(path);
            file.set_permissions(Permissions::from_mode(0o600))?;
            file.write_all(contents)?;
            file.sync_all()?;
            return Ok(staged);
        }
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
