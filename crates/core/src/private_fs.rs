#[cfg(unix)]
use std::fs::{self, DirBuilder, File, Metadata};
#[cfg(not(windows))]
use std::io::{self, ErrorKind};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
#[cfg(unix)]
use std::path::Path;

#[cfg(unix)]
pub(crate) fn open_private_directory(path: &Path, recursive: bool) -> io::Result<File> {
    match DirBuilder::new()
        .mode(0o700)
        .recursive(recursive)
        .create(path)
    {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    open_existing_private_directory(path)
}

/// Open a private directory owned by the current user without creating it.
#[cfg(unix)]
pub fn open_existing_private_directory(path: &Path) -> io::Result<File> {
    let entry = fs::symlink_metadata(path)?;
    if !entry.is_dir() || entry.mode() & 0o7777 != 0o700 || entry.uid() != effective_uid() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "{} must be a private directory owned by Core's user (0700)",
                path.display()
            ),
        ));
    }
    let directory = File::open(path)?;
    if !same_inode(&directory.metadata()?, &entry) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "Core directory changed",
        ));
    }
    Ok(directory)
}

#[cfg(unix)]
pub(crate) fn same_inode(left: &Metadata, right: &Metadata) -> bool {
    left.dev() == right.dev() && left.ino() == right.ino()
}

#[cfg(unix)]
pub(crate) fn effective_uid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: geteuid takes no arguments and has no failure return.
    unsafe { geteuid() }
}

#[cfg(windows)]
#[path = "private_fs/windows.rs"]
pub(crate) mod windows;

#[cfg(not(any(unix, windows)))]
pub(crate) fn private_directory_unavailable() -> io::Error {
    io::Error::new(
        ErrorKind::Unsupported,
        "Private file storage is unavailable on this platform",
    )
}
