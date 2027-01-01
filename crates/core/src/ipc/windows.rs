use super::core::{attach_io, request_io, Core, Feed, Inbox, Message};
use super::overlay_socket_path;
use crate::win_security::{current_user_sid, owned, verify_private, wide, PrivateAcl};
use contracts::{AudioPlan, CaptureBackend};
use std::io::{self, ErrorKind, Read, Write};
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_BUSY,
    ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, GENERIC_READ, HANDLE, WAIT_FAILED,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::SE_KERNEL_OBJECT;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
    FILE_READ_DATA, FILE_WRITE_DATA, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, READ_CONTROL,
    SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, SYNCHRONIZE,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeServerProcessId, PeekNamedPipe, WaitNamedPipeW,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
    PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, SetEvent, WaitForMultipleObjects, WaitForSingleObject, INFINITE,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

pub(crate) const PIPE_PREFIX: &str = r"\\.\pipe\";
const WRITE_TIMEOUT_MS: u32 = 1_000;
const MAX_CLIENTS_PER_FEED: usize = 64;

/// Serve two local named pipes, using a fully qualified `\\.\pipe\<name>` control endpoint.
pub fn serve_with_audio(
    socket: &Path,
    backend: Box<dyn CaptureBackend>,
    audio: AudioPlan,
) -> io::Result<u64> {
    serve_inner(socket, backend, audio, None, None)
}

/// Serve Core IPC using the native Rust Windows capture engine (`shadowless-engine-win`).
pub fn serve_native(socket: &Path, clips_dir: Option<PathBuf>) -> io::Result<u64> {
    serve_native_with(socket, clips_dir, crate::paths::user_videos_dir)
}

fn serve_native_with(
    socket: &Path,
    clips_dir: Option<PathBuf>,
    videos: impl FnOnce() -> Option<PathBuf>,
) -> io::Result<u64> {
    // The engine and Core must share one folder: Core serves the library and files clips by game from it.
    // A stored `output_root` still overrides it for both, through the settings.
    let clips = native_clips_dir(clips_dir, videos)?;
    let backend = crate::native_win::WindowsNativeBackend::new(clips.clone());
    serve_inner(socket, Box::new(backend), AudioPlan::Mixed, None, Some(clips))
}

/// The explicit folder untouched, else the default recordings folder below the user's (possibly redirected) Videos.
fn native_clips_dir(
    explicit: Option<PathBuf>,
    videos: impl FnOnce() -> Option<PathBuf>,
) -> io::Result<PathBuf> {
    if let Some(dir) = explicit {
        return Ok(dir);
    }
    let videos = videos().ok_or_else(|| io::Error::new(ErrorKind::NotFound, "no videos folder"))?;
    let clips = crate::paths::legacy_default_clips(&videos);
    // Not fatal: a stored `output_root` may be in use instead, and saving creates the folder again.
    if let Err(error) = std::fs::create_dir_all(&clips) {
        shadowless_diagnostics::notice!("Shadowless: could not create the default clips folder: {error}");
    }
    Ok(clips)
}

fn game_catalog_path() -> Option<PathBuf> {
    let path = std::env::var_os("SHADOWLESS_GAME_CATALOG")
        .map(PathBuf::from)
        .or_else(|| Some(std::env::current_exe().ok()?.parent()?.join("game-catalog.json")))?;
    path.is_file().then_some(path)
}

fn serve_inner(
    socket: &Path,
    backend: Box<dyn CaptureBackend>,
    audio: AudioPlan,
    outcomes: Option<std::sync::mpsc::Receiver<contracts::Event>>,
    clips: Option<PathBuf>,
) -> io::Result<u64> {
    let settings_override = std::env::var_os("SHADOWLESS_SETTINGS").map(PathBuf::from);
    // Never the real profile: a running Shadowless holds its lock.
    #[cfg(test)]
    let test_profile = tempfile::tempdir()?;
    #[cfg(test)]
    let settings_override = settings_override.or_else(|| Some(test_profile.path().join("core-settings")));
    let layout = if settings_override.is_none() { crate::paths::current() } else { None };
    let profile = match &settings_override {
        Some(path) => {
            let candidates = crate::paths::var(&|name| std::env::var_os(name), "APPDATA")
                .map_or_else(Vec::new, |roaming| crate::paths::windows_legacy_configs(&roaming));
            Some(crate::Settings::lock_profile_refusing_legacy(path, &candidates)?)
        }
        None => {
            if layout.is_none() && crate::paths::Profile::current() == crate::paths::Profile::Production {
                return Err(io::Error::new(ErrorKind::NotFound, "APPDATA and LOCALAPPDATA are required for the settings profile"));
            }
            Core::prepare_windows_settings(layout.as_ref().map(|layout| layout.settings.as_path()))?
        }
    };
    let console = ConsoleShutdown::install()
        .map_err(|error| shadowless_diagnostics::notice!("Shadowless: could not register the console shutdown handler: {error}"))
        .ok();
    let shutdown = console.as_ref().map(|_| &SHUTDOWN);
    let control = pipe_name(socket)?;
    let overlay = pipe_name(&overlay_socket_path(socket))?;
    let sid = current_user_sid()?;
    let acl = PrivateAcl::new(&sid)?;
    let control_pipe = create_pipe(&control, &acl, true)?;
    let overlay_pipe = create_pipe(&overlay, &acl, true)?;
    let stop = Signal::new()?;
    let (core, inbox) = Core::new(backend, audio)?;
    let core = core.with_control_socket(socket.to_path_buf());
    // Only the native engine comes with a folder.
    let core = match clips {
        Some(dir) => {
            let mut core = core.with_clips_dir(dir);
            core.native_engine = true;
            core
        }
        None => core,
    };
    // Per-game clip folders & presence via shared game-identity detector (Win32 + Steam VDF + offline catalog).
    let core = {
        let explicit = game_catalog_path();
        let candidates = crate::game_detection::default_catalog_candidates(explicit.as_deref());
        let refs: Vec<&std::path::Path> = candidates.iter().map(PathBuf::as_path).collect();
        let detector = crate::game_detection::SharedGameDetector::new(&refs, None);
        let for_presence = detector.clone();
        core.with_shared_game_detector(detector).with_presence(crate::presence::Presence::start(
            move || for_presence.detect_display_name(),
            std::time::Duration::from_secs(5),
        ))
    };
    // Settings (shortcuts, audio, look) persist per user next to the other app data; tests/CI can point elsewhere.
    let core = match profile.as_ref() {
        Some(profile) => {
            let path = &profile.path;
            // A release migrates the 0.3 config.json once, before the settings load. Never with SHADOWLESS_SETTINGS
            // (tests, CI) and never in development, whose layout names no legacy file.
            if let Some(layout) = layout.as_ref().filter(|layout| layout.profile == crate::paths::Profile::Production) {
                let result = profile.migrate_legacy_candidates(layout.legacy_configs.iter().map(PathBuf::as_path), None);
                shadowless_diagnostics::notice!("Shadowless: {result}");
            }
            core.with_settings_path(path.clone())
        }
        None => core,
    };
    // Opt-in (the Windows launcher sets it) or implied by shortcuts the user stored:
    // tests and CI never register desktop-wide hotkeys.
    let core = if std::env::var_os("SHADOWLESS_GLOBAL_SHORTCUTS").is_some_and(|v| v == "1") || core.has_stored_shortcuts() {
        core.with_shortcuts("Shadowless")
    } else {
        core
    };
    thread::scope(|scope| {
        let stop = &stop;
        let spawned = (|| {
            if let Some(outcomes) = outcomes {
                let inbox = inbox.clone();
                thread::Builder::new().spawn_scoped(scope, move || {
                    for event in outcomes {
                        if inbox.send(Message::Backend(event)).is_err() {
                            break;
                        }
                    }
                })?;
            }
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
        let result = spawned.and_then(move |()| core.run_until_shutdown(shutdown));
        stop.set();
        result
    })
}

static SHUTDOWN: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_COMPLETE: AtomicBool = AtomicBool::new(false);
static CONSOLE_SERVERS: Mutex<usize> = Mutex::new(0);

// This is the only Windows Console API used by the Core.
#[link(name = "kernel32")]
extern "system" {
    fn SetConsoleCtrlHandler(handler: extern "system" fn(u32) -> BOOL, add: BOOL) -> BOOL;
}

struct ConsoleShutdown;

impl ConsoleShutdown {
    fn install() -> io::Result<Self> {
        let mut servers = CONSOLE_SERVERS.lock().unwrap();
        if *servers == 0 {
            SHUTDOWN.store(false, Ordering::Relaxed);
            SHUTDOWN_COMPLETE.store(false, Ordering::Relaxed);
            // SAFETY: the handler has static lifetime and uses the system calling convention.
            if unsafe { SetConsoleCtrlHandler(on_console_shutdown, 1) } == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        *servers += 1;
        Ok(Self)
    }
}

impl Drop for ConsoleShutdown {
    fn drop(&mut self) {
        let mut servers = CONSOLE_SERVERS.lock().unwrap();
        *servers -= 1;
        if *servers == 0 {
            SHUTDOWN_COMPLETE.store(true, Ordering::Release);
            // SAFETY: remove the same static handler registered above.
            unsafe { SetConsoleCtrlHandler(on_console_shutdown, 0) };
        }
    }
}

extern "system" fn on_console_shutdown(event: u32) -> BOOL {
    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;
    const CTRL_CLOSE_EVENT: u32 = 2;
    const CTRL_LOGOFF_EVENT: u32 = 5;
    const CTRL_SHUTDOWN_EVENT: u32 = 6;
    match event {
        CTRL_C_EVENT | CTRL_BREAK_EVENT => SHUTDOWN.store(true, Ordering::Relaxed),
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT => {
            SHUTDOWN.store(true, Ordering::Relaxed);
            // Windows can terminate the process when this callback returns.
            // Give the server time to reap workers within the console deadline.
            let deadline = Instant::now() + Duration::from_secs(4);
            while !SHUTDOWN_COMPLETE.load(Ordering::Acquire) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
        }
        _ => return 0,
    }
    1
}

/// Send one control command over a local named pipe.
pub fn request(socket: &Path, line: &str) -> io::Result<String> {
    request_io(connect(socket)?, line)
}

pub(crate) fn pipe_name(path: &Path) -> io::Result<Vec<u16>> {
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
        match open_client(
            &name,
            FILE_READ_DATA | FILE_WRITE_DATA | READ_CONTROL | SYNCHRONIZE,
        ) {
            Ok(pipe) => {
                verify_private(&pipe, SE_KERNEL_OBJECT, &sid)?;
                return Ok(PipeStream::new(pipe));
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

pub(crate) fn open_client(name: &[u16], access: u32) -> io::Result<OwnedHandle> {
    // SAFETY: callers pass a terminated name. Identification lets the server inspect the client SID.
    unsafe {
        owned(CreateFileW(
            name.as_ptr(),
            access,
            0,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            null_mut(),
        ))
    }
}

pub(crate) fn connect_to_child(name: &[u16], child_pid: u32) -> io::Result<PipeStream> {
    // PeekNamedPipe requires GENERIC_READ. Keep the write grant to data only.
    let pipe = open_client(name, GENERIC_READ | FILE_WRITE_DATA).map_err(|err| {
        if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) {
            io::Error::new(ErrorKind::WouldBlock, err)
        } else {
            err
        }
    })?;
    // EngineHost uses a current-user DACL. Authenticate the launched
    // process using the kernel's server PID before sending any protocol data.
    let mut server_pid = 0;
    // SAFETY: the pipe handle and output pointer are valid for the call.
    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut server_pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if server_pid != child_pid {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "EngineHost pipe belongs to a different process",
        ));
    }
    Ok(PipeStream::new(pipe))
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
                    deadline: None,
                };
                let writer = PipeStream {
                    pipe,
                    read_stop: None,
                    read_timeout: INFINITE,
                    deadline: None,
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

pub(crate) struct PipeStream {
    pipe: Arc<OwnedHandle>,
    read_stop: Option<Arc<Signal>>,
    read_timeout: u32,
    deadline: Option<Instant>,
}

impl PipeStream {
    pub(crate) fn new(pipe: OwnedHandle) -> Self {
        Self {
            pipe: Arc::new(pipe),
            read_stop: None,
            read_timeout: INFINITE,
            deadline: None,
        }
    }

    pub(crate) fn set_deadline(&mut self, deadline: Instant) {
        self.deadline = Some(deadline);
    }

    fn timeout(&self, per_io: u32) -> io::Result<u32> {
        match self.deadline {
            Some(deadline) => {
                let remaining = millis_until(deadline);
                if remaining == 0 {
                    return Err(io::Error::new(
                        ErrorKind::TimedOut,
                        "Core pipe I/O timed out",
                    ));
                }
                Ok(per_io.min(remaining))
            }
            None => Ok(per_io),
        }
    }

    pub(crate) fn pending_bytes(&self) -> io::Result<u32> {
        let mut available = 0;
        // SAFETY: the overlapped pipe handle is live and only available bytes are requested.
        if unsafe {
            PeekNamedPipe(
                self.pipe.as_raw_handle(),
                null_mut(),
                0,
                null_mut(),
                &mut available,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(available)
    }

    #[cfg(test)]
    pub(crate) fn drain_fixture(&self) -> io::Result<()> {
        use windows_sys::Win32::Storage::FileSystem::FlushFileBuffers;
        // SAFETY: the server handle is live. The fixture's owning job bounds the wait.
        if unsafe { FlushFileBuffers(self.pipe.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

pub(crate) fn millis_until(deadline: Instant) -> u32 {
    deadline
        .saturating_duration_since(Instant::now())
        .as_nanos()
        .div_ceil(1_000_000)
        .min(u128::from(INFINITE - 1)) as u32
}

impl Read for PipeStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = buf.len().min(u32::MAX as usize) as u32;
        let result = io_operation(
            &self.pipe,
            self.read_stop.as_deref(),
            self.timeout(self.read_timeout)?,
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
        io_operation(
            &self.pipe,
            None,
            self.timeout(WRITE_TIMEOUT_MS)?,
            |handle, op| {
                // SAFETY: buf and the overlapped state live until the operation completes.
                unsafe { WriteFile(handle, buf.as_ptr(), len, null_mut(), op) }
            },
        )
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
pub(crate) fn accept_engine_fixture(name: &str, deadline: Instant) -> io::Result<PipeStream> {
    let endpoint = pipe_name(Path::new(&format!("{PIPE_PREFIX}{name}")))?;
    let acl = PrivateAcl::new(&current_user_sid()?)?;
    let pipe = create_pipe(&endpoint, &acl, true)?;
    let connected = io_operation(&pipe, None, millis_until(deadline), |handle, op| {
        // SAFETY: the pipe and operation remain live through completion.
        unsafe { ConnectNamedPipe(handle, op) }
    });
    if let Err(err) = connected {
        if err.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32) {
            return Err(err);
        }
    }
    let mut pipe = PipeStream::new(pipe);
    pipe.set_deadline(deadline);
    Ok(pipe)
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

    #[test]
    fn explicit_clips_dir_wins_over_the_videos_default() {
        let root = tempfile::tempdir().unwrap();
        let explicit = root.path().join("chosen");
        let clips = native_clips_dir(Some(explicit.clone()), || panic!("Videos must not be consulted")).unwrap();
        assert_eq!(clips, explicit);
        let clips = native_clips_dir(None, || Some(root.path().to_owned())).unwrap();
        assert_eq!(clips, root.path().join("Shadowless"));
        assert!(clips.is_dir());
        assert_eq!(native_clips_dir(None, || None).unwrap_err().kind(), ErrorKind::NotFound);
    }

    /// The launcher passes no `--clips-dir`; Core must still know the folder the engine writes to.
    #[test]
    fn native_core_without_clips_dir_serves_the_default_library() {
        let root = tempfile::tempdir().unwrap();
        let videos = root.path().to_owned();
        let path = PathBuf::from(format!(r"\\.\pipe\shadowless-native-clips-{}", std::process::id()));
        let endpoint = path.clone();
        let server = thread::spawn(move || serve_native_with(&endpoint, None, || Some(videos)));
        let mut control = peer(&path);
        writeln!(control.get_mut(), "clips-dir").unwrap();
        let expected = crate::library::escape(&root.path().join("Shadowless").to_string_lossy());
        assert_eq!(line(&mut control), format!("clips-dir {expected}"));
        writeln!(control.get_mut(), "library").unwrap();
        assert!(line(&mut control).starts_with("library total=0"));
        writeln!(control.get_mut(), "quit").unwrap();
        assert_eq!(line(&mut control), "bye");
        drop(control);
        server.join().unwrap().unwrap();
    }

    /// Overlay frames minus the additive passive notifications (`{"ev":"toast",…}`, `saving`), like the Unix tests.
    fn overlay_line(peer: &mut BufReader<PipeStream>) -> String {
        loop {
            let text = line(peer);
            if !text.starts_with(r#"{"ev":"toast""#) && text != r#"{"ev":"saving"}"# {
                return text;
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
            assert_eq!(overlay_line(&mut view), expected);
        }
        assert_eq!(command(&control, "start"), "ok");
        assert_eq!(overlay_line(&mut view), r#"{"ev":"replay","on":true}"#);
        assert_eq!(command(&control, "interactive on"), "ok");
        assert_eq!(overlay_line(&mut view), r#"{"ev":"interactive","on":true}"#);
        drop(view);

        let mut view = peer(&overlay);
        for expected in [
            r#"{"ev":"replay","on":true}"#,
            r#"{"ev":"recording","on":false}"#,
            r#"{"ev":"interactive","on":true}"#,
            r#"{"ev":"toast-off"}"#,
        ] {
            assert_eq!(overlay_line(&mut view), expected);
        }
        let mut ui = peer(&control);
        writeln!(ui.get_mut(), "subscribe").unwrap();
        assert_eq!(line(&mut ui), "ok");
        // a dashboard subscribing while interactive is on is told so right away (core.rs control_input)
        assert_eq!(line(&mut ui), "event interactive on");
        writeln!(
            view.get_mut(),
            r#"{{"ev":"overlay-action","action":"save-30"}}"#
        )
        .unwrap();
        assert_eq!(
            overlay_line(&mut view),
            r#"{"ev":"clip-saved","text":"Clip saved"}"#
        );
        assert!(line(&mut ui).starts_with("event clip "));
        assert_eq!(command(&control, "quit"), "bye");
        assert!(done.recv_timeout(WAIT).unwrap().unwrap() >= 2);
    }
}
