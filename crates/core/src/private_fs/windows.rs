use crate::win_security::{owned, verify_private, wide, PrivateAcl};
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
use windows_sys::Win32::Security::Authorization::SE_FILE_OBJECT;
use windows_sys::Win32::Storage::FileSystem::{
    CreateDirectoryW, CreateFileW, GetFileInformationByHandle, GetFileType,
    BY_HANDLE_FILE_INFORMATION, CREATE_NEW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_DISK, OPEN_ALWAYS,
    OPEN_EXISTING, READ_CONTROL,
};

pub(crate) fn create_private_directory(path: &Path, acl: &PrivateAcl) -> io::Result<()> {
    let name = wide(path.as_os_str())?;
    let create = || {
        // SAFETY: name is terminated and the security descriptor is live.
        if unsafe { CreateDirectoryW(name.as_ptr(), &acl.attributes()) } != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    };
    match create() {
        Err(err) if err.kind() == ErrorKind::NotFound => {
            let parent = path.parent().ok_or(err)?;
            create_private_directory(parent, acl)?;
            match create() {
                Err(err) if err.kind() == ErrorKind::AlreadyExists => Ok(()),
                other => other,
            }
        }
        Err(err) if err.kind() == ErrorKind::AlreadyExists => Ok(()),
        other => other,
    }
}

pub(crate) fn open_private_directory(path: &Path, sid: &str) -> io::Result<File> {
    let path = wide(path.as_os_str())?;
    let file = unsafe {
        // SAFETY: path is terminated. A non-delete sharing mode holds the directory in place.
        owned(CreateFileW(
            path.as_ptr(),
            READ_CONTROL | FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        ))
    }?;
    let file = File::from(file);
    verify_entry(&file, true, sid)?;
    Ok(file)
}

pub(crate) enum FileMode<'a> {
    Read,
    Create(&'a PrivateAcl),
    Lock(&'a PrivateAcl),
}

pub(crate) fn private_file(path: &Path, sid: &str, mode: FileMode<'_>) -> io::Result<File> {
    let path = wide(path.as_os_str())?;
    let (access, share, disposition, attributes) = match mode {
        FileMode::Read => (
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            OPEN_EXISTING,
            None,
        ),
        FileMode::Create(acl) => (GENERIC_WRITE, 0, CREATE_NEW, Some(acl.attributes())),
        FileMode::Lock(acl) => (
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            OPEN_ALWAYS,
            Some(acl.attributes()),
        ),
    };
    // SAFETY: the path is terminated and any supplied security descriptor remains live.
    let file = unsafe {
        owned(CreateFileW(
            path.as_ptr(),
            access | READ_CONTROL | FILE_READ_ATTRIBUTES,
            share,
            attributes.as_ref().map_or(null(), |attributes| attributes),
            disposition,
            FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        ))
    }?;
    let file = File::from(file);
    verify_entry(&file, false, sid)?;
    Ok(file)
}

fn verify_entry(file: &File, directory: bool, sid: &str) -> io::Result<()> {
    let handle = file.as_raw_handle();
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the file is live and info is writable.
    unsafe {
        if GetFileType(handle) != FILE_TYPE_DISK {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "Core requires a disk file",
            ));
        }
        if GetFileInformationByHandle(handle, &mut info) == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0) != directory
        || (!directory && info.nNumberOfLinks != 1)
    {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "Core requires a private directory or regular file",
        ));
    }
    verify_private(file, SE_FILE_OBJECT, sid)
}
