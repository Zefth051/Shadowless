use super::core::{attach_io, request_io, Core, Feed, Inbox, Message};
use super::overlay_socket_path;
use crate::win_security::{current_user_sid, owned, verify_private, wide, PrivateAcl};
use contracts::{AudioPlan, CaptureBackend};
use std::io::{self, ErrorKind, Read, Write};
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_BUSY,
    ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, HANDLE, WAIT_FAILED, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::SE_KERNEL_OBJECT;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
    FILE_READ_DATA, FILE_WRITE_DATA, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, READ_CONTROL,
    SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, SYNCHRONIZE,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, WaitNamedPipeW, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, SetEvent, WaitForMultipleObjects, WaitForSingleObject, INFINITE,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

const PIPE_PREFIX: &str = r"\\.\pipe\";
const WRITE_TIMEOUT_MS: u32 = 1_000;
const MAX_CLIENTS_PER_FEED: usize = 64;

/// Serve two local named pipes, using a fully qualified `\\.\pipe\<name>` control endpoint.
pub fn serve_with_audio(
    socket: &Path,
    backend: Box<dyn CaptureBackend>,
    audio: AudioPlan,
) -> io::Result<u64> {
    let control = pipe_name(socket)?;
    let overlay = pipe_name(&overlay_socket_path(socket))?;
    let sid = current_user_sid()?;
    let acl = PrivateAcl::new(&sid)?;
    let control_pipe = create_pipe(&control, &acl, true)?;
    let overlay_pipe = create_pipe(&overlay, &acl, true)?;
    let stop = Signal::new()?;
    let (core, inbox) = Core::new(backend, audio)?;

    thread::scope(|scope| {
        let stop = &stop;
        let spawned = (|| {
            for (name, pipe, feed) in [
                (control, control_pipe, Feed::Control),
                (overlay, overlay_pipe, Feed::Overlay),
            ] {
                let inbox = inbox.clone();
                let sid = &sid;
                thread::Builder::new().spawn_scoped(scope, move || {
                    listen(&name, pipe, feed, &inbox, sid, stop);
                })?;
            }
            Ok(())
        })();
        let result = spawned.and_then(move |()| core.run());
        stop.set();
        result
    })
}

/// Send one control command over a local named pipe.
pub fn request(socket: &Path, line: &str) -> io::Result<String> {
    request_io(connect(socket)?, line)
}

fn pipe_name(path: &Path) -> io::Result<Vec<u16>> {
    let name = wide(path.as_os_str())?;
    let prefix: Vec<_> = PIPE_PREFIX.encode_utf16().collect();
    if name.len() <= prefix.len() + 1
        || name.len() > 257
        || !name.iter().zip(&prefix).all(|(&unit, &expected)| {
            unit == expected
                || (unit <= 127 && (unit as u8).to_ascii_lowercase() as u16 == expected)
        })
        || name[prefix.len()..]
            .iter()
            .any(|unit| [u16::from(b'/'), u16::from(b'\\')].contains(unit))
    {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "Expected a local Windows named-pipe path",
        ));
    }
    Ok(name)
}

fn create_pipe(name: &[u16], acl: &PrivateAcl, first: bool) -> io::Result<OwnedHandle> {
    let mut access = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if first {
        access |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    // SAFETY: name is terminated and the security descriptor remains live during creation.
    let result = unsafe {
        owned(CreateNamedPipeW(
            name.as_ptr(),
            access,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            4096,
            4096,
            0,
            &acl.attributes(),
        ))
    };
    result.map_err(|err| {
        if first && err.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
            io::Error::new(ErrorKind::AddrInUse, err)
        } else {
            err
        }
    })
}

fn connect(path: &Path) -> io::Result<PipeStream> {
    let name = pipe_name(path)?;
    let sid = current_user_sid()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // SAFETY: name is terminated. Identification lets the server inspect the client SID.
        let pipe = unsafe {
            owned(CreateFileW(
                name.as_ptr(),
                FILE_READ_DATA | FILE_WRITE_DATA | READ_CONTROL | SYNCHRONIZE,
                0,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                null_mut(),
            ))
        };
        match pipe {
            Ok(pipe) => {
                verify_private(&pipe, SE_KERNEL_OBJECT, &sid)?;
                return Ok(PipeStream {
                    pipe: Arc::new(pipe),
                    read_stop: None,
                    read_timeout: INFINITE,
                });
            }
            Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                let remaining = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis() as u32;
                if remaining == 0 {
                    return Err(io::Error::new(ErrorKind::TimedOut, err));
                }
                // SAFETY: name is terminated. Another client can win the next open.
                if unsafe { WaitNamedPipeW(name.as_ptr(), remaining) } == 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Err(err) => return Err(err),
        }
    }
}

fn listen(
    name: &[u16],
    mut pipe: OwnedHandle,
    feed: Feed,
    inbox: &Inbox,
    sid: &str,
    stop: &Signal,
) {
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    let result = (|| {
        let acl = PrivateAcl::new(sid)?;
        while !stop.is_set() {
            let joined = io_operation(&pipe, Some(stop), INFINITE, |handle, operation| {
                // SAFETY: the server handle and overlapped state stay live through completion.
                unsafe { ConnectNamedPipe(handle, operation) }
            });
            if stop.is_set() {
                break;
            }
            let connected = match joined {
                Ok(_) => true,
                Err(err) => match err.raw_os_error().map(|code| code as u32) {
                    Some(ERROR_PIPE_CONNECTED) => true,
                    Some(ERROR_NO_DATA) => false,
                    _ => return Err(err),
                },
            };
            // Keep the name claimed while handing off a connection.
            let next = create_pipe(name, &acl, false)?;
            workers.retain(|worker| !worker.is_finished());
            if connected && workers.len() < MAX_CLIENTS_PER_FEED * 2 {
                let pipe = Arc::new(pipe);
                let read_stop = Arc::new(Signal::new()?);
                let reader = PipeStream {
                    pipe: pipe.clone(),
                    read_stop: Some(read_stop.clone()),
                    read_timeout: INFINITE,
                };
                let writer = PipeStream {
                    pipe,
                    read_stop: None,
                    read_timeout: INFINITE,
                };
                workers.extend(attach_io(reader, writer, feed, inbox.clone(), move |_| {
                    // Closing the last handle leaves buffered replies available to the client.
                    read_stop.set();
                })?);
            }
            pipe = next;
        }
        Ok(())
    })();
    if let Err(err) = result {
        let _ = inbox.send(Message::ListenerFailed(err));
    }
    for worker in workers {
        let _ = worker.join();
    }
}

struct PipeStream {
    pipe: Arc<OwnedHandle>,
    read_stop: Option<Arc<Signal>>,
    read_timeout: u32,
}

impl Read for PipeStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = buf.len().min(u32::MAX as usize) as u32;
        let result = io_operation(
            &self.pipe,
            self.read_stop.as_deref(),
            self.read_timeout,
            |handle, op| {
                // SAFETY: buf and the overlapped state live until the operation completes.
                unsafe { ReadFile(handle, buf.as_mut_ptr(), len, null_mut(), op) }
            },
        );
        match result {
            Err(err)
                if matches!(
                    err.raw_os_error().map(|code| code as u32),
                    Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED | ERROR_NO_DATA)
                ) =>
            {
                Ok(0)
            }
            other => other,
        }
    }
}

impl Write for PipeStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let len = buf.len().min(u32::MAX as usize) as u32;
        io_operation(&self.pipe, None, WRITE_TIMEOUT_MS, |handle, op| {
            // SAFETY: buf and the overlapped state live until the operation completes.
            unsafe { WriteFile(handle, buf.as_ptr(), len, null_mut(), op) }
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Signal(OwnedHandle);

impl Signal {
    fn new() -> io::Result<Self> {
        // SAFETY: creates an unnamed manual-reset event with a non-inheritable handle.
        unsafe { owned(CreateEventW(null(), 1, 0, null())).map(Self) }
    }

    fn set(&self) {
        // SAFETY: the event handle is live while self is borrowed.
        unsafe { SetEvent(self.0.as_raw_handle()) };
    }

    fn is_set(&self) -> bool {
        // SAFETY: the event handle is live while self is borrowed.
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), 0) == WAIT_OBJECT_0 }
    }
}

fn io_operation(
    pipe: &OwnedHandle,
    stop: Option<&Signal>,
    timeout: u32,
    start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> BOOL,
) -> io::Result<usize> {
    let closing = || io::Error::new(ErrorKind::ConnectionAborted, "Core pipe is closing");
    if stop.is_some_and(Signal::is_set) {
        return Err(closing());
    }
    let ready = Signal::new()?;
    let mut operation = OVERLAPPED {
        hEvent: ready.0.as_raw_handle(),
        ..Default::default()
    };
    let operation = &raw mut operation;
    let handle = pipe.as_raw_handle();
    let mut count = 0;
    let completed = start(handle, operation) != 0;
    // SAFETY: all events and the operation stay alive until the kernel finishes.
    unsafe {
        let status = if completed {
            WAIT_OBJECT_0
        } else {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(err);
            }
            if let Some(stop) = stop {
                let events = [ready.0.as_raw_handle(), stop.0.as_raw_handle()];
                WaitForMultipleObjects(2, events.as_ptr(), 0, timeout)
            } else {
                WaitForSingleObject(ready.0.as_raw_handle(), timeout)
            }
        };
        if status == WAIT_OBJECT_0 {
            return if GetOverlappedResult(handle, operation, &mut count, 0) != 0 {
                Ok(count as usize)
            } else {
                Err(io::Error::last_os_error())
            };
        }
        let err = match status {
            WAIT_TIMEOUT => io::Error::new(ErrorKind::TimedOut, "Core pipe I/O timed out"),
            WAIT_FAILED => io::Error::last_os_error(),
            _ => closing(),
        };
        // Cancellation is asynchronous. Drain it before releasing the buffer or OVERLAPPED.
        CancelIoEx(handle, operation);
        GetOverlappedResult(handle, operation, &mut count, 1);
        Err(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MockBackend;
    use std::io::{BufRead, BufReader};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;

    const WAIT: Duration = Duration::from_secs(5);

    fn peer(path: &Path) -> BufReader<PipeStream> {
        let deadline = Instant::now() + WAIT;
        loop {
            match connect(path) {
                Ok(mut pipe) => {
                    pipe.read_timeout = WAIT.as_millis() as u32;
                    return BufReader::new(pipe);
                }
                Err(err) if err.kind() == ErrorKind::NotFound && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(err) => panic!("Could not connect to {}: {err}", path.display()),
            }
        }
    }

    fn line(peer: &mut BufReader<PipeStream>) -> String {
        let mut line = String::new();
        assert!(
            peer.read_line(&mut line).unwrap() > 0,
            "Unexpected pipe EOF"
        );
        line.trim_end().into()
    }

    fn command(path: &Path, command: &str) -> String {
        let mut client = peer(path);
        writeln!(client.get_mut(), "{command}").unwrap();
        line(&mut client)
    }

    #[test]
    fn reconnect_replays_current_state_and_keeps_the_backend_live() {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let control = std::path::PathBuf::from(format!(
            "{PIPE_PREFIX}shadowless-reconnect-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let overlay = overlay_socket_path(&control);
        let (result, done) = mpsc::channel();
        thread::spawn({
            let control = control.clone();
            move || {
                let _ = result.send(super::super::serve(
                    &control,
                    Box::new(MockBackend::new(std::env::temp_dir())),
                ));
            }
        });

        let mut view = peer(&overlay);
        // Both endpoints have an actual NT pipe descriptor with a single current-user ACE.
        let sid = current_user_sid().unwrap();
        verify_private(&*view.get_ref().pipe, SE_KERNEL_OBJECT, &sid).unwrap();
        verify_private(&*peer(&control).get_ref().pipe, SE_KERNEL_OBJECT, &sid).unwrap();
        for expected in [
            r#"{"ev":"replay","on":false}"#,
            r#"{"ev":"recording","on":false}"#,
            r#"{"ev":"interactive","on":false}"#,
            r#"{"ev":"toast-off"}"#,
        ] {
            assert_eq!(line(&mut view), expected);
        }
        assert_eq!(command(&control, "start"), "ok");
        assert_eq!(line(&mut view), r#"{"ev":"replay","on":true}"#);
        assert_eq!(command(&control, "interactive on"), "ok");
        assert_eq!(line(&mut view), r#"{"ev":"interactive","on":true}"#);
        drop(view);

        let mut view = peer(&overlay);
        for expected in [
            r#"{"ev":"replay","on":true}"#,
            r#"{"ev":"recording","on":false}"#,
            r#"{"ev":"interactive","on":true}"#,
            r#"{"ev":"toast-off"}"#,
        ] {
            assert_eq!(line(&mut view), expected);
        }
        let mut ui = peer(&control);
        writeln!(ui.get_mut(), "subscribe").unwrap();
        assert_eq!(line(&mut ui), "ok");
        writeln!(
            view.get_mut(),
            r#"{{"ev":"overlay-action","action":"save-30"}}"#
        )
        .unwrap();
        assert_eq!(
            line(&mut view),
            r#"{"ev":"clip-saved","text":"Clip saved"}"#
        );
        assert!(line(&mut ui).starts_with("event clip "));
        assert_eq!(command(&control, "quit"), "bye");
        assert!(done.recv_timeout(WAIT).unwrap().unwrap() >= 2);
    }
}
