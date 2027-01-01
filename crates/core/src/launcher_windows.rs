use crate::ipc::windows::{open_client, pipe_name, PipeStream};
use crate::launcher::{
    core_request, decide, describe, log_file, overlay_command_args, parse, read_reply,
    windows_app_args, windows_core_args, Action, Invocation, Verb, WindowsBundle, LEGACY_RUNNING,
    PROBE_TIMEOUT, START_TIMEOUT, USAGE,
};
use crate::paths::{self, Profile};
use crate::win_security::{
    current_user_sid, owned, verify_private, verify_private_mutex, wide, PrivateAcl,
};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::ptr::null_mut;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Foundation::{
    DuplicateHandle, DUPLICATE_SAME_ACCESS, ERROR_PIPE_BUSY, FILETIME, WAIT_ABANDONED,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::SE_KERNEL_OBJECT;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_READ_DATA, FILE_WRITE_DATA, READ_CONTROL, SYNCHRONIZE,
};
use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows_sys::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, GetProcessTimes, OpenMutexW, OpenProcess,
    QueryFullProcessImageNameW, ReleaseMutex, WaitForSingleObject, CREATE_NO_WINDOW,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, MB_ICONERROR, MB_OK,
};

const POLL_INTERVAL: Duration = Duration::from_millis(50);

pub fn main(args: impl IntoIterator<Item = String>) -> u8 {
    let args: Vec<_> = args.into_iter().collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        attach_parent_console();
        let _ = writeln!(io::stdout(), "{USAGE}");
        return 0;
    }
    let opened_by_hand = args.is_empty();
    let invocation = match parse(args) {
        Ok(invocation) => invocation,
        Err(error) => {
            report(&error);
            return 2;
        }
    };
    let mut core_running = false;
    match run(&invocation, &mut core_running) {
        Ok(()) => 0,
        Err(error) => {
            let error = error.to_string();
            report(&error);
            if core_running {
                if let Err(error) = toast(&error) {
                    report(&format!("Shadowless could not show the notification: {error}"));
                }
            } else if opened_by_hand {
                // Nothing is running that could show a notification, and nobody reads stderr of a double click.
                message(&error);
            }
            1
        }
    }
}

/// A GUI-subsystem process started from a terminal has no output handles until it joins that console.
fn attach_parent_console() {
    // SAFETY: no pointers; it fails harmlessly without a parent console. Redirected handles are kept.
    unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}

/// stderr for whoever called, launcher.log for later.
fn report(text: &str) {
    attach_parent_console();
    let _ = writeln!(io::stderr(), "{text}");
    let Some(layout) = paths::current() else { return };
    let logs = layout.logs();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |t| t.as_secs());
    let _ = fs::create_dir_all(&logs)
        .and_then(|()| log_file(&logs.join("launcher.log")))
        .and_then(|mut log| writeln!(log, "{now} {text}"));
}

fn toast(text: &str) -> io::Result<()> {
    let sid = current_user_sid()?;
    let control = pipe_name(&paths::windows_pipe_for_sid(Profile::current(), &sid))?;
    let command = format!("launcher-error {}", crate::library::escape(text));
    // The overlay may still be connecting after a cold start.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match request(&control, &sid, &command, Instant::now() + PROBE_TIMEOUT)? {
            (reply, _) if !reply.starts_with("err") => return Ok(()),
            (reply, _) if Instant::now() >= deadline => return Err(io::Error::other(reply)),
            _ => pause(deadline),
        }
    }
}

fn message(text: &str) {
    let text: Vec<_> = text.encode_utf16().chain([0]).collect();
    let title: Vec<_> = "Shadowless".encode_utf16().chain([0]).collect();
    // SAFETY: both strings are terminated and live until the dialog closes.
    unsafe { MessageBoxW(null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR) };
}

/// A running Core can be busy for a while answering a request: EngineHost allows 36 s for replay-start, and capture
/// readiness waits up to 5 s per method. A launch sent then must wait, not report that Shadowless did not answer.
/// An absent Core still fails at once (no pipe).
const COMMAND_TIMEOUT: Duration = Duration::from_secs(40);

fn run(invocation: &Invocation, core_running: &mut bool) -> io::Result<()> {
    let profile = Profile::current();
    let sid = current_user_sid()?;
    let socket = paths::windows_pipe_for_sid(profile, &sid);
    // Serialize the probes with startup so a second launch cannot forward while companions are starting.
    let _lock = LaunchLock::acquire(profile, &sid)?;
    let control = pipe_name(&socket)?;
    let core_pid = alive(&control, &sid, Instant::now() + COMMAND_TIMEOUT).map_err(|error| {
        io::Error::other(format!("Shadowless could not check its runtime: {error}"))
    })?;
    *core_running = core_pid.is_some();
    let legacy = core_pid.is_none() && profile == Profile::Production && legacy_running(&sid)?;
    let action = decide(invocation, core_pid.is_some(), legacy);
    let repair = match core_pid {
        Some(pid) if invocation.verb != Verb::Quit => repair_companions(&socket, &sid, pid)
            .map_err(|error| {
                io::Error::other(format!(
                    "Shadowless could not restore its companions: {error}"
                ))
            }),
        _ => Ok(false),
    };
    match action {
        Action::AlreadyRunning => repair.map(drop),
        Action::Forward(command) => {
            let command =
                command_after_repair(invocation.verb, command, matches!(repair, Ok(true)));
            send(&control, &sid, invocation, command).and(repair.map(drop))
        }
        Action::QuitLegacy => legacy_quit(&sid).map_err(|error| {
            io::Error::other(format!(
                "The previous Shadowless version did not accept quit: {error}"
            ))
        }),
        Action::RefuseLegacy => Err(io::Error::other(LEGACY_RUNNING)),
        Action::NotRunning => Err(io::Error::other("Shadowless is not running.")),
        Action::Start(command) => {
            start(&socket, &control, &sid).map_err(|error| {
                io::Error::other(format!("Shadowless could not start: {error}"))
            })?;
            *core_running = true;
            if let Some(command) = command {
                send(&control, &sid, invocation, command)?;
            }
            Ok(())
        }
    }
}

struct LaunchLock(OwnedHandle);

impl LaunchLock {
    fn acquire(profile: Profile, sid: &str) -> io::Result<Self> {
        let prefix = match profile {
            Profile::Production => r"Local\Shadowless.Launch.",
            Profile::Development => r"Local\ShadowlessDev.Launch.",
        };
        let name = wide(OsStr::new(&format!("{prefix}{sid}")))?;
        let acl = PrivateAcl::new(sid)?;
        // SAFETY: the name and descriptor live through creation. The handle is non-inheritable.
        let mutex = unsafe { owned(CreateMutexW(&acl.attributes(), 0, name.as_ptr()))? };
        verify_private_mutex(&mutex, sid)?;
        // SAFETY: the mutex is live and the lock is acquired and released on the same thread.
        match unsafe { WaitForSingleObject(mutex.as_raw_handle(), 12_000) } {
            WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Self(mutex)),
            WAIT_TIMEOUT => Err(io::Error::other("Another Shadowless instance is starting.")),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

impl Drop for LaunchLock {
    fn drop(&mut self) {
        // SAFETY: acquisition succeeded on this thread and the mutex handle is live.
        unsafe { ReleaseMutex(self.0.as_raw_handle()) };
    }
}

fn legacy_running(sid: &str) -> io::Result<bool> {
    let name = wide(OsStr::new(&format!(
        r"Local\Shadowless.SingleInstance.{sid}"
    )))?;
    // SAFETY: the name is terminated. Opening the mutex does not acquire it.
    match unsafe { owned(OpenMutexW(SYNCHRONIZE, 0, name.as_ptr())) } {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) if error.kind() == ErrorKind::PermissionDenied => Ok(true),
        Err(error) => Err(error),
    }
}

fn legacy_quit(sid: &str) -> io::Result<()> {
    let name = pipe_name(Path::new(&format!(r"\\.\pipe\Shadowless.Activate.{sid}")))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match open_client(&name, FILE_WRITE_DATA | SYNCHRONIZE) {
            Ok(pipe) => {
                let mut stream = PipeStream::new(pipe);
                stream.set_deadline(deadline);
                return stream.write_all(b"EXIT\r\n");
            }
            Err(error)
                if Instant::now() < deadline
                    && (error.kind() == ErrorKind::NotFound || pipe_busy(&error)) =>
            {
                pause(deadline)
            }
            Err(error) => return Err(error),
        }
    }
}

fn pipe_busy(error: &io::Error) -> bool {
    error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
}

fn pause(deadline: Instant) {
    thread::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())));
}

fn request(name: &[u16], sid: &str, command: &str, deadline: Instant) -> io::Result<(String, u32)> {
    let pipe = loop {
        match open_client(
            name,
            FILE_READ_DATA | FILE_WRITE_DATA | READ_CONTROL | SYNCHRONIZE,
        ) {
            Ok(pipe) => break pipe,
            Err(error) if pipe_busy(&error) && Instant::now() < deadline => pause(deadline),
            Err(error) => return Err(error),
        }
    };
    verify_private(&pipe, SE_KERNEL_OBJECT, sid)?;
    let mut pid = 0;
    // SAFETY: this is a connected pipe and pid points to writable storage.
    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut stream = PipeStream::new(pipe);
    stream.set_deadline(deadline);
    writeln!(stream, "{command}")?;
    read_reply(deadline, |chunk, _| stream.read(chunk)).map(|reply| (reply, pid))
}

fn alive(name: &[u16], sid: &str, deadline: Instant) -> io::Result<Option<u32>> {
    match request(name, sid, "caps", deadline) {
        Ok((reply, pid)) if reply.starts_with("caps ") => Ok(Some(pid)),
        Ok((reply, _)) => Err(io::Error::new(ErrorKind::InvalidData, reply)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn failure_reason(reply: &str) -> &str {
    match reply.trim().strip_prefix("err ").unwrap_or(reply.trim()) {
        "NotRunning" => "capture is not running",
        reason => reason,
    }
}

fn send(name: &[u16], sid: &str, invocation: &Invocation, command: &str) -> io::Result<()> {
    match request(name, sid, command, Instant::now() + COMMAND_TIMEOUT) {
        Ok((reply, _)) if !reply.starts_with("err") => Ok(()),
        Ok((reply, _)) => Err(io::Error::other(format!(
            "Shadowless could not {}: {}",
            describe(invocation.verb),
            failure_reason(&reply)
        ))),
        Err(error) => Err(io::Error::other(format!(
            "Shadowless did not answer: {error}"
        ))),
    }
}

fn start(socket: &Path, control: &[u16], sid: &str) -> io::Result<()> {
    let bundle = WindowsBundle::beside(&std::env::current_exe()?)?;
    let layout = paths::current()
        .ok_or_else(|| io::Error::other("APPDATA and LOCALAPPDATA are required"))?;
    let logs = layout.logs();
    fs::create_dir_all(&logs)?;
    let core_log = logs.join("core.log");
    let mut core = detached(
        Command::new(&bundle.core)
            .args(windows_core_args(socket))
            .env("SHADOWLESS_GLOBAL_SHORTCUTS", "1"),
        &core_log,
    )?;
    if let Err(error) = wait_for_core(control, sid, &mut core) {
        let _ = core.kill();
        let _ = core.wait();
        return Err(io::Error::other(format!(
            "{error}. See {}",
            core_log.display()
        )));
    }
    let result = start_companions(socket, sid, &bundle, &logs, core.id(), &core, true);
    if result.is_err() {
        let _ = request(control, sid, "quit", Instant::now() + PROBE_TIMEOUT);
    }
    result.map(drop)
}

fn repair_companions(socket: &Path, sid: &str, pid: u32) -> io::Result<bool> {
    // SAFETY: the PID came from the verified control pipe, and owned checks the returned handle.
    let core = unsafe { owned(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid))? };
    let mut image = vec![0u16; 32_768];
    let mut len = image.len() as u32;
    // SAFETY: the process handle stays open and image spans len UTF-16 code units.
    if unsafe {
        QueryFullProcessImageNameW(
            core.as_raw_handle(),
            PROCESS_NAME_WIN32,
            image.as_mut_ptr(),
            &mut len,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let exe = PathBuf::from(OsString::from_wide(&image[..len as usize]));
    let bundle = WindowsBundle::beside(&exe)?;
    let logs = paths::current()
        .ok_or_else(|| io::Error::other("APPDATA and LOCALAPPDATA are required"))?
        .logs();
    start_companions(socket, sid, &bundle, &logs, pid, &core, false)
}

fn missing_companions(app_alive: bool, overlay_alive: bool) -> (bool, bool) {
    (!app_alive, !overlay_alive)
}

fn command_after_repair(verb: Verb, command: &'static str, app_restarted: bool) -> &'static str {
    // Core may still think the crashed app was visible. A toggle should open the replacement.
    if app_restarted && verb == Verb::Toggle {
        core_request(Verb::Show)
    } else {
        command
    }
}

fn start_companions(
    socket: &Path,
    sid: &str,
    bundle: &WindowsBundle,
    logs: &Path,
    core_pid: u32,
    core: &impl AsRawHandle,
    cold_start: bool,
) -> io::Result<bool> {
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: the Core handle is live and each time has writable storage.
    if unsafe {
        GetProcessTimes(
            core.as_raw_handle(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let created = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
    let prefix = format!(r"Local\Shadowless.Companion.{sid}.{core_pid}.{created}");
    let app_marker = wide(OsStr::new(&format!("{prefix}.app")))?;
    let overlay_marker = wide(OsStr::new(&format!("{prefix}.overlay")))?;
    let (start_app, start_overlay) = missing_companions(
        companion_is_running(&app_marker, sid)?,
        companion_is_running(&overlay_marker, sid)?,
    );
    let mut app = start_app
        .then(|| {
            start_companion(
                &app_marker,
                sid,
                Command::new(&bundle.app).args(windows_app_args(socket)),
                &logs.join("app.log"),
            )
        })
        .transpose();
    if cold_start && app.is_err() {
        return app.map(|_| false);
    }
    let overlay = start_overlay
        .then(|| {
            let args = overlay_command_args(crate::overlay_socket_path(socket));
            start_companion(
                &overlay_marker,
                sid,
                Command::new(&bundle.overlay).args(args),
                &logs.join("overlay.log"),
            )
        })
        .transpose();
    if cold_start && overlay.is_err() {
        if let Ok(Some(app)) = &mut app {
            let _ = app.kill();
            let _ = app.wait();
        }
    }
    app.and(overlay).map(|_| start_app)
}

fn companion_is_running(marker: &[u16], sid: &str) -> io::Result<bool> {
    // SAFETY: marker is NUL-terminated. The open does not acquire the mutex.
    match unsafe { owned(OpenMutexW(READ_CONTROL, 0, marker.as_ptr())) } {
        Ok(handle) => verify_private_mutex(&handle, sid).map(|()| true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn start_companion(
    marker: &[u16],
    sid: &str,
    command: &mut Command,
    log: &Path,
) -> io::Result<Child> {
    let acl = PrivateAcl::new(sid)?;
    // SAFETY: marker is NUL-terminated and the attributes live through creation.
    let marker = unsafe { owned(CreateMutexW(&acl.attributes(), 0, marker.as_ptr()))? };
    verify_private_mutex(&marker, sid)?;
    let mut child = detached(command, log)?;
    let mut remote = null_mut();
    // SAFETY: the handles are live and remote receives a handle in the child's handle table.
    // The child holds the non-inheritable marker until exit, including after the launcher exits.
    if unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            marker.as_raw_handle(),
            child.as_raw_handle(),
            &mut remote,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    } == 0
    {
        let error = io::Error::last_os_error();
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::other(format!(
            "Could not track {}: {error}",
            command.get_program().to_string_lossy()
        )));
    }
    Ok(child)
}

fn wait_for_core(control: &[u16], sid: &str, core: &mut Child) -> io::Result<()> {
    let deadline = Instant::now() + START_TIMEOUT;
    while Instant::now() < deadline {
        if let Some(status) = core.try_wait()? {
            return Err(io::Error::other(format!(
                "Core exited during startup ({status})"
            )));
        }
        match alive(control, sid, deadline.min(Instant::now() + PROBE_TIMEOUT)) {
            Ok(Some(pid)) if pid == core.id() => return Ok(()),
            Ok(Some(_)) => return Err(io::Error::other("Another Core instance started first")),
            Ok(None) => {}
            // Core accepted the connection but is busy (replay on launch): it is up; never kill it for that.
            Err(error) if error.kind() == ErrorKind::TimedOut => return Ok(()),
            Err(error) if pipe_busy(&error) || error.kind() == ErrorKind::UnexpectedEof => {}
            Err(error) => return Err(error),
        }
        pause(deadline);
    }
    Err(io::Error::new(
        ErrorKind::TimedOut,
        "Core did not answer during startup",
    ))
}

fn detached(command: &mut Command, log: &Path) -> io::Result<Child> {
    let log = log_file(log)?;
    command
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    command.spawn().map_err(|error| {
        io::Error::other(format!(
            "Could not start {}: {error}",
            command.get_program().to_string_lossy()
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_windows_core_restarts_only_the_missing_companion() {
        assert_eq!(missing_companions(false, true), (true, false));
        assert_eq!(missing_companions(true, false), (false, true));
        assert_eq!(missing_companions(false, false), (true, true));
        assert_eq!(missing_companions(true, true), (false, false));
    }

    #[test]
    fn a_refused_command_is_explained_in_words() {
        assert_eq!(failure_reason("err NotRunning\n"), "capture is not running");
        assert_eq!(failure_reason("err Recording paused"), "Recording paused");
    }

    #[test]
    fn windows_toggle_opens_a_restarted_app() {
        let toggle = core_request(Verb::Toggle);
        assert_eq!(
            command_after_repair(Verb::Toggle, toggle, true),
            "interactive on"
        );
        assert_eq!(command_after_repair(Verb::Toggle, toggle, false), toggle);
        let save = core_request(Verb::Save);
        assert_eq!(command_after_repair(Verb::Save, save, true), save);
    }
}
