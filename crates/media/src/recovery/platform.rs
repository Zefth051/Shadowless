use std::fs::{self, File, Metadata};
use std::io;
use std::path::Path;
use std::time::SystemTime;

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Stamp {
    pub size: u64,
    modified: SystemTime,
    pub identity: FileIdentity,
}

pub(super) type FileIdentity = (u64, u64);

pub(super) fn path_identity(path: &Path) -> io::Result<FileIdentity> {
    identity(path, &path.metadata()?)
}

pub(super) fn sync_existing_file(path: &Path) -> io::Result<()> {
    // FlushFileBuffers requires a handle with write access on Windows.
    fs::OpenOptions::new().read(true).write(cfg!(windows)).open(path)?.sync_all()
}

pub(super) fn stamp(path: &Path, metadata: &Metadata) -> io::Result<Stamp> {
    Ok(Stamp {
        size: metadata.len(),
        modified: metadata.modified()?,
        identity: identity(path, metadata)?,
    })
}

#[cfg(unix)]
pub(super) fn is_link(meta: &Metadata) -> bool {
    meta.file_type().is_symlink()
}

#[cfg(unix)]
pub(super) fn create_store(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

#[cfg(unix)]
pub(super) fn free_space(path: &Path) -> io::Result<u64> {
    let path = c_path(path)?;
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: path is NUL terminated and stats is writable.
    if unsafe { libc::statvfs(path.as_ptr(), &mut stats) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((stats.f_bavail as u64).saturating_mul(stats.f_frsize as u64))
}

#[cfg(unix)]
fn c_path(path: &Path) -> io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)
}

#[cfg(unix)]
fn identity(_path: &Path, meta: &Metadata) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(unix)]
pub(super) fn handle_identity(file: &File) -> io::Result<FileIdentity> {
    identity(Path::new(""), &file.metadata()?)
}

#[cfg(unix)]
pub(super) fn same_filesystem(a: &Path, b: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    if a.metadata()?.dev() != b.metadata()?.dev() {
        return Ok(false);
    }
    #[cfg(target_os = "linux")]
    if let (Some(a), Some(b)) = (mount_id(a), mount_id(b)) {
        return Ok(a == b);
    }
    Ok(true)
}

#[cfg(target_os = "linux")]
fn mount_id(path: &Path) -> Option<u64> {
    let path = c_path(path).ok()?;
    let mut stats: libc::statx = unsafe { std::mem::zeroed() };
    // SAFETY: path is NUL terminated and stats is writable.
    let result = unsafe {
        libc::statx(
            libc::AT_FDCWD,
            path.as_ptr(),
            0,
            libc::STATX_MNT_ID,
            &mut stats,
        )
    };
    (result == 0 && stats.stx_mask & libc::STATX_MNT_ID != 0).then_some(stats.stx_mnt_id)
}

#[cfg(unix)]
pub(super) fn sync_dir(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

#[cfg(target_os = "linux")]
pub(super) fn boot_id() -> Option<String> {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(super) fn boot_id() -> Option<String> {
    None
}

#[cfg(target_os = "linux")]
pub(super) fn rename(from: &Path, to: &Path, replace: bool) -> io::Result<()> {
    if replace {
        return fs::rename(from, to);
    }
    let from = c_path(from)?;
    let to = c_path(to)?;
    // SAFETY: both path pointers are NUL terminated.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(super) fn rename(from: &Path, to: &Path, replace: bool) -> io::Result<()> {
    if replace {
        fs::rename(from, to)
    } else {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Atomic no-clobber rename is unavailable",
        ))
    }
}

#[cfg(windows)]
fn wide(path: &Path) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    let mut name: Vec<_> = path.as_os_str().encode_wide().collect();
    if name.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Path contains NUL",
        ));
    }
    name.push(0);
    Ok(name)
}

#[cfg(windows)]
pub(super) fn is_link(meta: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(windows)]
pub(super) fn create_store(path: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN};
    match fs::create_dir(path) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
        result => result?,
    }
    let path = wide(path)?;
    // SAFETY: path is NUL terminated.
    if unsafe { SetFileAttributesW(path.as_ptr(), FILE_ATTRIBUTE_HIDDEN) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn free_space(path: &Path) -> io::Result<u64> {
    use std::ptr::null_mut;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let path = wide(path)?;
    let mut available = 0;
    // SAFETY: path is NUL terminated and available is writable.
    if unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut available, null_mut(), null_mut()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(available)
}

#[cfg(windows)]
fn identity(path: &Path, _meta: &Metadata) -> io::Result<(u64, u64)> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
    };
    let file = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    handle_identity(&file)
}

#[cfg(windows)]
pub(super) fn handle_identity(file: &File) -> io::Result<FileIdentity> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file is live and info is writable.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        u64::from(info.dwVolumeSerialNumber),
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

#[cfg(windows)]
pub(super) fn same_filesystem(a: &Path, b: &Path) -> io::Result<bool> {
    Ok(identity(a, &a.metadata()?)?.0 == identity(b, &b.metadata()?)?.0)
}

#[cfg(windows)]
pub(super) fn sync_dir(_path: &Path) -> io::Result<()> {
    // Windows does not expose a portable directory fsync. File buffers are
    // flushed separately and renames use MOVEFILE_WRITE_THROUGH.
    Ok(())
}

#[cfg(windows)]
pub(super) fn rename(from: &Path, to: &Path, replace: bool) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };
    let from = wide(from)?;
    let to = wide(to)?;
    let flags = MOVEFILE_WRITE_THROUGH
        | if replace {
            MOVEFILE_REPLACE_EXISTING
        } else {
            0
        };
    // SAFETY: both path pointers are NUL terminated.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), flags) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn boot_id() -> Option<String> {
    #[link(name = "ntdll")]
    extern "system" {
        fn NtQuerySystemInformation(
            class: u32,
            data: *mut u64,
            size: u32,
            written: *mut u32,
        ) -> i32;
    }
    const SYSTEM_BOOT_ENVIRONMENT_INFORMATION: u32 = 90;
    // SYSTEM_BOOT_ENVIRONMENT_INFORMATION starts with the 16-byte boot GUID.
    let mut info = [0u64; 4];
    let mut written = 0;
    // SAFETY: the aligned 32-byte buffer and the written-length pointer are writable.
    let status = unsafe {
        NtQuerySystemInformation(
            SYSTEM_BOOT_ENVIRONMENT_INFORMATION,
            info.as_mut_ptr(),
            32,
            &mut written,
        )
    };
    (status >= 0 && written >= 16 && (info[0] != 0 || info[1] != 0))
        .then(|| format!("{:016x}{:016x}", info[0], info[1]))
}

#[cfg(unix)]
pub(super) fn open_store(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(target_os = "linux")]
pub(super) fn store_io_path(directory: &File, _path: &Path) -> std::path::PathBuf {
    use std::os::fd::AsRawFd;
    // The directory handle outlives every operation on this path, including
    // temporary-file cleanup. Linux resolves children relative to that handle.
    std::path::PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()))
}

#[cfg(not(target_os = "linux"))]
pub(super) fn store_io_path(_directory: &File, path: &Path) -> std::path::PathBuf {
    path.to_owned()
}

#[cfg(unix)]
pub(super) fn unlink_store_file(dir: &File, path: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let name = c_path(Path::new(path.file_name().expect("validated store file")))?;
    // SAFETY: the directory handle is live and the filename is NUL terminated.
    // Relative unlink cannot follow a swapped parent or dereference a final symlink.
    if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } == 0 {
        Ok(())
    } else {
        ignore_missing(io::Error::last_os_error())
    }
}

#[cfg(windows)]
pub(super) fn open_store(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    // Without delete sharing, the directory cannot be renamed while the store is in use.
    let dir = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let metadata = dir.metadata()?;
    if !metadata.is_dir() || is_link(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Expected a recovery directory without a junction",
        ));
    }
    Ok(dir)
}

#[cfg(windows)]
pub(super) fn unlink_store_file(_dir: &File, path: &Path) -> io::Result<()> {
    fs::remove_file(path).or_else(ignore_missing)
}

fn ignore_missing(error: io::Error) -> io::Result<()> {
    if error.kind() == io::ErrorKind::NotFound {
        Ok(())
    } else {
        Err(error)
    }
}
