use crate::private_fs::{effective_uid, open_private_directory, same_inode};
use std::fs::{self, File, Metadata, Permissions, TryLockError};
use std::io::{self, ErrorKind};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

pub(super) fn lock_directory(socket: &Path) -> io::Result<File> {
    let directory = socket
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let directory = open_private_directory(directory, false)?;
    // Serialize startup and stale socket recovery within this runtime directory.
    match directory.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            return Err(io::Error::new(
                ErrorKind::AddrInUse,
                "Core socket directory is already in use",
            ));
        }
        Err(TryLockError::Error(error)) => return Err(error),
    }
    Ok(directory)
}

pub(super) struct Socket {
    pub(super) listener: UnixListener,
    path: PathBuf,
    entry: Metadata,
}

impl Socket {
    pub(super) fn bind(path: &Path) -> io::Result<Self> {
        match fs::symlink_metadata(path) {
            Ok(entry)
                if entry.file_type().is_socket()
                    && entry.mode() & 0o7777 == 0o600
                    && entry.uid() == effective_uid() =>
            {
                match UnixStream::connect(path) {
                    Err(err) if err.kind() == ErrorKind::ConnectionRefused => {
                        fs::remove_file(path)?
                    }
                    Err(err) => return Err(err),
                    Ok(_) => {
                        return Err(io::Error::new(
                            ErrorKind::AddrInUse,
                            "Core socket is active",
                        ))
                    }
                }
            }
            Ok(_) => {
                return Err(io::Error::new(
                    ErrorKind::AlreadyExists,
                    "Core socket path is occupied",
                ))
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }

        let listener = UnixListener::bind(path)?;
        let socket = Self {
            listener,
            path: path.into(),
            entry: fs::symlink_metadata(path)?,
        };
        fs::set_permissions(path, Permissions::from_mode(0o600))?;
        Ok(socket)
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        // On Linux shutdown wakes accept() on the duplicated Unix listener.
        if let Ok(listener) = self.listener.try_clone() {
            let fd: OwnedFd = listener.into();
            let _ = UnixStream::from(fd).shutdown(Shutdown::Both);
        }
        if let Ok(entry) = fs::symlink_metadata(&self.path) {
            if same_inode(&entry, &self.entry) {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}
