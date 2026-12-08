use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::Path;

pub(crate) const OVERLAY_SUFFIX: &str = ".overlay";

#[derive(Debug)]
pub(crate) struct Stream(UnixStream);

impl Stream {
    pub(crate) fn connect(endpoint: &Path) -> io::Result<Self> {
        let parent = endpoint
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let directory = fs::symlink_metadata(parent)?;
        unsafe extern "C" {
            fn geteuid() -> u32;
        }
        // SAFETY: geteuid takes no arguments and has no failure return.
        let uid = unsafe { geteuid() };
        if !directory.is_dir() || directory.mode() & 0o7777 != 0o700 || directory.uid() != uid {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "Core requires a private socket directory (0700) owned by the current user",
            ));
        }
        let socket = fs::symlink_metadata(endpoint)?;
        if !socket.file_type().is_socket() || socket.uid() != uid {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "Core requires a socket owned by the current user",
            ));
        }
        Ok(Self(UnixStream::connect(endpoint)?))
    }

    pub(crate) fn cancellation(&mut self) -> io::Result<Cancellation> {
        self.0.try_clone().map(Cancellation)
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // The receiver may still hold its cancellation handle after the reader exits.
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

#[derive(Debug)]
pub(crate) struct Cancellation(UnixStream);

impl Cancellation {
    pub(crate) fn cancel(&self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}
