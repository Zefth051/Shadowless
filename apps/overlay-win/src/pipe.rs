use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::ptr::null;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_READ_DATA, FILE_WRITE_DATA, SECURITY_IDENTIFICATION, SYNCHRONIZE,
};
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent};

const RETRY: Duration = Duration::from_millis(250);
const PIPE_PREFIX: &str = r"\\.\pipe\";

pub(super) enum Feed {
    Line(String),
    Disconnected(io::Result<()>),
}

pub(super) fn spawn(
    path: PathBuf,
    exit_with_core: bool,
) -> io::Result<(OwnedHandle, mpsc::Receiver<Feed>)> {
    let path_text = path.as_os_str().to_str().unwrap_or_default();
    let (prefix, name) = path_text
        .split_at_checked(PIPE_PREFIX.len())
        .unwrap_or_default();
    if !prefix.eq_ignore_ascii_case(PIPE_PREFIX) || name.is_empty() || name.contains(['\\', '/']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a local named pipe",
        ));
    }

    // An auto-reset event wakes the GUI thread without polling or doing pipe I/O on it.
    let event = unsafe { CreateEventW(null(), 0, 0, null()) };
    if event.is_null() {
        return Err(io::Error::last_os_error());
    }
    let event = unsafe { OwnedHandle::from_raw_handle(event) };
    let wake = event.try_clone()?;
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("overlay-feed".into())
        .spawn(move || {
            let send = |message| -> bool {
                tx.send(message).is_ok() && unsafe { SetEvent(wake.as_raw_handle()) != 0 }
            };
            loop {
                let result = connect(path.as_os_str()).and_then(|pipe| read_pipe(pipe, &send));
                if !send(Feed::Disconnected(result)) || exit_with_core {
                    break;
                }
                std::thread::sleep(RETRY);
            }
        })?;
    Ok((event, rx))
}

/// Sends one line to Core. Over its own connection: a write on the feed's would wait for its blocking read.
pub(super) fn send(path: &OsStr, line: &str) -> io::Result<()> {
    let mut pipe = connect(path)?;
    writeln!(pipe, "{line}")?;
    // Core drops a client it cannot greet, with everything it sent: stay until the line was read.
    std::thread::sleep(Duration::from_secs(1));
    Ok(())
}

fn connect(path: &OsStr) -> io::Result<File> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match OpenOptions::new()
            .access_mode(FILE_READ_DATA | FILE_WRITE_DATA | SYNCHRONIZE)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(path)
        {
            Err(error)
                if matches!(error.raw_os_error(), Some(code) if code == ERROR_PIPE_BUSY as i32 || code == ERROR_FILE_NOT_FOUND as i32)
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(RETRY);
            }
            result => return result,
        }
    }
}

fn read_pipe(mut pipe: File, send: &impl Fn(Feed) -> bool) -> io::Result<()> {
    pipe.write_all(b"{\"ev\":\"hello\"}\n")?;
    let mut reader = BufReader::new(pipe);
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        reader.read_until(b'\n', &mut bytes)?;
        if !bytes.ends_with(b"\n") {
            return Ok(());
        }
        if !send(Feed::Line(
            String::from_utf8_lossy(&bytes).trim().to_owned(),
        )) {
            return Ok(());
        }
    }
}
