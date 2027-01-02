//! Ownership for temporary files used by trim, Replace, and merge.
//! The lease is created and locked before any artifacts are created.

use std::fs::{self, Metadata, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::path::Path;
use tempfile::{Builder, NamedTempFile};

const PREFIX: &str = ".shadowless-trim-owned-";
const ID_LEN: usize = 16;
const LEASE_SUFFIX: &str = ".lease";
const LEASE_SIGNATURE: &[u8] = b"Shadowless export lease v1\n";

#[derive(Clone, Copy)]
pub(crate) enum Artifact {
    Output,
    Concat,
    Metadata,
    Origin,
    Added,
}

impl Artifact {
    const ALL: [Self; 5] = [Self::Output, Self::Concat, Self::Metadata, Self::Origin, Self::Added];

    fn suffix(self) -> &'static str {
        match self {
            Self::Output => ".part",
            Self::Concat => ".txt",
            Self::Metadata => ".ffmeta",
            Self::Origin => ".origin",
            Self::Added => ".wav",
        }
    }
}

pub(crate) struct Staging(NamedTempFile);

impl Staging {
    pub(crate) fn new(parent: &Path) -> io::Result<Self> {
        let mut lease = Builder::new()
            .prefix(PREFIX)
            .rand_bytes(ID_LEN)
            .suffix(LEASE_SUFFIX)
            .tempfile_in(parent)?;
        lease.as_file().lock()?;
        // Sweeps recognize the lease only after it has been initialized
        // under the lock. No artifact can exist before this point.
        lease.write_all(LEASE_SIGNATURE)?;
        lease.as_file().sync_data()?;
        Ok(Self(lease))
    }

    /// The caller keeps the lease alive until all its artifacts are removed or published.
    pub(crate) fn create(&self, artifact: Artifact) -> io::Result<NamedTempFile> {
        let lease = self.0.path();
        Builder::new()
            .prefix(lease.file_stem().expect("staging lease has a stem"))
            .rand_bytes(0)
            .suffix(artifact.suffix())
            .tempfile_in(lease.parent().expect("staging lease has a parent"))
    }
}

/// Sweep one clip directory. An unrecognized name, missing lease, or lock error
/// cannot establish ownership, so the corresponding files are kept.
pub(super) fn sweep(parent: &Path) -> io::Result<()> {
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_prefix(PREFIX)?.strip_suffix(LEASE_SUFFIX))
        else {
            continue;
        };
        if id.len() != ID_LEN
            || !id.bytes().all(|byte| byte.is_ascii_alphanumeric())
            || !entry.metadata().is_ok_and(|meta| regular(&meta))
        {
            continue;
        }

        let lease = entry.path();
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let Ok(mut file) = options.open(&lease) else {
            continue;
        };
        if file.try_lock().is_err()
            || !file
                .metadata()
                .is_ok_and(|meta| regular(&meta) && meta.len() == LEASE_SIGNATURE.len() as u64)
        {
            continue;
        }
        let mut signature = [0; LEASE_SIGNATURE.len()];
        if file.read_exact(&mut signature).is_err() || signature != LEASE_SIGNATURE {
            continue;
        }

        let mut complete = true;
        for artifact in Artifact::ALL {
            let path = lease.with_extension(&artifact.suffix()[1..]);
            match path.symlink_metadata() {
                Ok(meta) if regular(&meta) => complete &= remove(&path)?,
                Ok(_) => complete = false,
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        if complete {
            remove(&lease)?;
        }
    }
    Ok(())
}

fn remove(path: &Path) -> io::Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(true),
        // A dying Windows process or virus scanner may still have the file open.
        // Keep the lease record so a subsequent sweep can retry.
        Err(error)
            if error.kind() == ErrorKind::PermissionDenied || error.raw_os_error() == Some(32) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

fn regular(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    meta.is_file()
}
