use super::valid;
use crate::private_fs::windows::{
    create_private_directory, open_private_directory, private_file, FileMode,
};
use crate::win_security::{current_user_sid, wide, PrivateAcl};
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use windows_sys::Win32::Storage::FileSystem::{
    MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
};

const PRIMARY: &str = "restore_token";
const BACKUP: &str = "restore_token.bak";
const MAX_FILE_LEN: u64 = 1024;

/// Token storage in a Windows directory with a protected same-user ACL.
pub struct RestoreTokenStore {
    directory: PathBuf,
    sid: String,
}

impl RestoreTokenStore {
    pub fn open(directory: impl AsRef<Path>) -> io::Result<Self> {
        let directory = std::path::absolute(directory)?;
        let sid = current_user_sid()?;
        create_private_directory(&directory, &PrivateAcl::new(&sid)?)?;
        open_private_directory(&directory, &sid)?;
        Ok(Self { directory, sid })
    }

    pub fn load(&self) -> io::Result<Option<String>> {
        let _directory = open_private_directory(&self.directory, &self.sid)?;
        match self.read(PRIMARY)? {
            Some(token) => Ok(Some(token)),
            None => self.read(BACKUP),
        }
    }

    pub fn save(&self, token: &str) -> io::Result<()> {
        if !valid(token) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "Invalid portal restore token",
            ));
        }
        let _directory = open_private_directory(&self.directory, &self.sid)?;
        let acl = PrivateAcl::new(&self.sid)?;
        let lock = private_file(
            &self.directory.join(".lock"),
            &self.sid,
            FileMode::Lock(&acl),
        )?;
        lock.try_lock()?;

        let previous = self.read(PRIMARY)?;
        if previous.as_deref() == Some(token) {
            return Ok(());
        }
        let staged = self.stage(token, &acl)?;
        if let Some(previous) = previous {
            self.stage(&previous, &acl)?
                .replace(&self.directory.join(BACKUP))?;
        }
        staged.replace(&self.directory.join(PRIMARY))
    }

    pub fn adopt_from_gsr(&self, _path: &Path) -> io::Result<bool> {
        Err(io::Error::new(
            ErrorKind::Unsupported,
            "GSR is unavailable on Windows",
        ))
    }

    fn read(&self, name: &str) -> io::Result<Option<String>> {
        let file = match private_file(&self.directory.join(name), &self.sid, FileMode::Read) {
            Ok(file) => file,
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::NotFound | ErrorKind::PermissionDenied
                ) =>
            {
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        let mut bytes = Vec::new();
        file.take(MAX_FILE_LEN + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_FILE_LEN {
            return Ok(None);
        }
        Ok(std::str::from_utf8(&bytes)
            .ok()
            .map(str::trim)
            .filter(|token| valid(token))
            .map(str::to_owned))
    }

    fn stage(&self, token: &str, acl: &PrivateAcl) -> io::Result<StagedFile> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let path = self.directory.join(format!(
                ".tok.{}.{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let file = match private_file(&path, &self.sid, FileMode::Create(acl)) {
                Ok(file) => file,
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            };
            let staged = StagedFile(path);
            // Drop the exclusive file handle before cleaning up the staging path, even on error.
            let mut file = file;
            file.write_all(token.as_bytes())?;
            file.sync_all()?;
            return Ok(staged);
        }
    }
}

struct StagedFile(PathBuf);

impl StagedFile {
    fn replace(&self, destination: &Path) -> io::Result<()> {
        let source = wide(self.0.as_os_str())?;
        let destination = wide(destination.as_os_str())?;
        // SAFETY: both paths are terminated. A same-directory rename preserves the staged ACL.
        if unsafe {
            MoveFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win_security::verify_private;
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Security::Authorization::SE_FILE_OBJECT;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;

    #[test]
    fn directory_and_token_files_grant_access_only_to_current_user() {
        struct TempDir(PathBuf);
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let temp = TempDir(
            std::env::temp_dir().join(format!("shadowless-token-acl-{}", std::process::id())),
        );
        let store = RestoreTokenStore::open(&temp.0).unwrap();
        store.save("first-token").unwrap();
        store.save("second-token").unwrap();

        let sid = current_user_sid().unwrap();
        for path in [
            temp.0.clone(),
            temp.0.join(PRIMARY),
            temp.0.join(BACKUP),
            temp.0.join(".lock"),
        ] {
            let handle = OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(path)
                .unwrap();
            verify_private(&handle, SE_FILE_OBJECT, &sid).unwrap();
        }
        let public = temp.0.join("inherited");
        fs::create_dir(&public).unwrap();
        assert_eq!(
            RestoreTokenStore::open(public).err().unwrap().kind(),
            ErrorKind::PermissionDenied
        );
    }
}
