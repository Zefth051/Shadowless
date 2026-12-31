use super::core::{attach_io, request_io, Core, Feed, Inbox, Message};
use super::{overlay_socket_path, socket};
use contracts::{AudioPlan, CaptureBackend};
use std::io::{self, ErrorKind};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

/// Serve control commands at `socket` and overlay JSON lines at `overlay_socket_path(socket)`.
/// Both sockets require a private parent directory, created if absent. An explicit control
/// `quit` ends the server and returns its count of published backend events.
pub fn serve_with_audio(
    socket: &Path,
    backend: Box<dyn CaptureBackend>,
    audio: AudioPlan,
) -> io::Result<u64> {
    serve_with_library(socket, backend, audio, None, None)
}

/// As `serve_with_audio`, also serving the clip library at `clips` and persisting settings
/// at `settings` (a durable per-user file; never the runtime socket directory).
pub fn serve_with_library(
    socket: &Path,
    backend: Box<dyn CaptureBackend>,
    audio: AudioPlan,
    clips: Option<std::path::PathBuf>,
    settings: Option<std::path::PathBuf>,
) -> io::Result<u64> {
    serve_full(socket, backend, audio, clips, settings, None, None)
}

/// As `serve_with_library`, plus Discord presence with the game catalog at `game_catalog`
/// (presence is only active when the `presence` setting is on).
pub fn serve_full(
    socket: &Path,
    backend: Box<dyn CaptureBackend>,
    audio: AudioPlan,
    clips: Option<std::path::PathBuf>,
    settings: Option<std::path::PathBuf>,
    game_catalog: Option<std::path::PathBuf>,
    shortcut_app: Option<&str>,
) -> io::Result<u64> {
    let profile = settings.as_deref().map(crate::Settings::lock_profile).transpose()?;
    serve_locked(socket, backend, audio, clips, profile, game_catalog, shortcut_app)
}

impl crate::settings::SettingsProfile {
    pub fn serve(
        self,
        socket: &Path,
        backend: Box<dyn CaptureBackend>,
        audio: AudioPlan,
        clips: Option<std::path::PathBuf>,
        game_catalog: Option<std::path::PathBuf>,
        shortcut_app: Option<&str>,
    ) -> io::Result<u64> {
        serve_locked(socket, backend, audio, clips, Some(self), game_catalog, shortcut_app)
    }
}

fn serve_locked(
    socket: &Path,
    backend: Box<dyn CaptureBackend>,
    audio: AudioPlan,
    clips: Option<std::path::PathBuf>,
    profile: Option<crate::settings::SettingsProfile>,
    game_catalog: Option<std::path::PathBuf>,
    shortcut_app: Option<&str>,
) -> io::Result<u64> {
    let signals = ShutdownSignals::install()?;
    let _directory = socket::lock_directory(socket)?;
    let control = socket::Socket::bind(socket)?;
    let overlay = socket::Socket::bind(&overlay_socket_path(socket))?;
    let (core, inbox) = Core::new(backend, audio)?;
    let core = match clips {
        Some(dir) => core.with_clips_dir(dir),
        None => core,
    };
    let core = match profile.as_ref() {
        Some(profile) => core.with_settings_path(profile.path.clone()),
        None => core,
    };
    #[cfg(target_os = "linux")]
    let core = core.with_control_socket(socket.to_path_buf());
    #[cfg(target_os = "linux")]
    let core = match shortcut_app {
        Some(app) => core.with_shortcuts(app),
        None => core,
    };
    let core = {
        let candidates = crate::game_detection::default_catalog_candidates(game_catalog.as_deref());
        let refs: Vec<&std::path::Path> = candidates.iter().map(std::path::PathBuf::as_path).collect();
        let detector = crate::game_detection::SharedGameDetector::new(&refs, None);
        let for_presence = detector.clone();
        core.with_shared_game_detector(detector).with_presence(crate::presence::Presence::start(
            move || for_presence.detect_display_name(),
            std::time::Duration::from_secs(5),
        ))
    };

    for (socket, feed) in [(&control, Feed::Control), (&overlay, Feed::Overlay)] {
        let listener = socket.listener.try_clone()?;
        let inbox = inbox.clone();
        thread::Builder::new().spawn(move || {
            for stream in listener.incoming() {
                match stream {
                    Ok(stream) => {
                        let _ = attach(stream, feed, inbox.clone());
                    }
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(err) => {
                        let _ = inbox.send(Message::ListenerFailed(err));
                        break;
                    }
                }
            }
        })?;
    }
    signals.run(core)
}

/// Send a single control command.
pub fn request(socket: &Path, line: &str) -> io::Result<String> {
    request_io(UnixStream::connect(socket)?, line)
}

fn attach(stream: UnixStream, feed: Feed, inbox: Inbox) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    return attach_checked(peer_uid(&stream), || attach_stream(stream, feed, inbox));
    #[cfg(not(target_os = "linux"))]
    attach_stream(stream, feed, inbox)
}

#[cfg(target_os = "linux")]
fn attach_checked(
    peer_uid: io::Result<u32>,
    attach: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    if peer_uid? != crate::private_fs::effective_uid() {
        return Err(io::Error::new(ErrorKind::PermissionDenied, "Core IPC requires a same-user peer"));
    }
    attach()
}

#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    use std::os::fd::AsRawFd;
    let mut credentials = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the stream is live and the output storage matches the advertised size.
    let result = unsafe {
        libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED,
            std::ptr::from_mut(&mut credentials).cast(), &mut size)
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    if size as usize != std::mem::size_of::<libc::ucred>() {
        return Err(io::Error::new(ErrorKind::InvalidData, "Incomplete Core IPC peer credentials"));
    }
    Ok(credentials.uid)
}

fn attach_stream(stream: UnixStream, feed: Feed, inbox: Inbox) -> io::Result<()> {
    let writer = stream.try_clone()?;
    writer.set_write_timeout(Some(Duration::from_secs(1)))?;
    attach_io(stream, writer, feed, inbox, |writer| {
        // Wake the reader after a write error, slow client eviction, or server shutdown.
        let _ = writer.shutdown(Shutdown::Both);
    })
    .map(drop)
}

static SHUTDOWN: AtomicBool = AtomicBool::new(false);
static SIGNALS: Mutex<Option<SignalRegistration>> = Mutex::new(None);

struct SignalRegistration {
    servers: usize,
    previous: [libc::sigaction; 2],
}

pub(super) struct ShutdownSignals;

impl ShutdownSignals {
    const SIGNALS: [libc::c_int; 2] = [libc::SIGINT, libc::SIGTERM];

    pub(super) fn install() -> io::Result<Self> {
        let mut state = SIGNALS.lock().unwrap();
        if let Some(state) = state.as_mut() {
            state.servers += 1;
            return Ok(Self);
        }
        SHUTDOWN.store(false, Ordering::Relaxed);
        // SAFETY: sigaction is a C struct initialized before it is passed to libc.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = on_shutdown as *const () as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        // SAFETY: action.sa_mask points to valid storage.
        unsafe { libc::sigemptyset(&mut action.sa_mask) };
        let mut previous: [libc::sigaction; 2] = unsafe { std::mem::zeroed() };
        for (index, signal) in Self::SIGNALS.into_iter().enumerate() {
            // SAFETY: action and the slot for the previous handler are valid.
            if unsafe { libc::sigaction(signal, &action, &mut previous[index]) } == -1 {
                let error = io::Error::last_os_error();
                Self::restore(&previous[..index]);
                return Err(error);
            }
        }
        *state = Some(SignalRegistration { servers: 1, previous });
        Ok(Self)
    }

    pub(super) fn run(&self, core: Core) -> io::Result<u64> {
        core.run_until_shutdown(Some(&SHUTDOWN))
    }

    fn restore(previous: &[libc::sigaction]) {
        for (signal, action) in Self::SIGNALS.into_iter().zip(previous) {
            // SAFETY: action was initialized by sigaction for this signal.
            unsafe { libc::sigaction(signal, action, std::ptr::null_mut()) };
        }
    }
}

impl Drop for ShutdownSignals {
    fn drop(&mut self) {
        let mut state = SIGNALS.lock().unwrap();
        let registration = state.as_mut().expect("shutdown signals installed");
        registration.servers -= 1;
        if registration.servers == 0 {
            Self::restore(&registration.previous);
            *state = None;
        }
    }
}

extern "C" fn on_shutdown(_: libc::c_int) {
    SHUTDOWN.store(true, Ordering::Relaxed);
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    #[test]
    fn foreign_uid_and_missing_credentials_are_rejected_before_attach() {
        let uid = crate::private_fs::effective_uid();
        for (check, expected) in [
            (Ok(uid.wrapping_add(1)), ErrorKind::PermissionDenied),
            (Err(io::Error::other("credentials unavailable")), ErrorKind::Other),
        ] {
            let mut attached = false;
            let result = attach_checked(check, || { attached = true; Ok(()) });
            assert!(!attached);
            assert_eq!(result.unwrap_err().kind(), expected);
        }
        let mut attached = false;
        attach_checked(Ok(uid), || { attached = true; Ok(()) }).unwrap();
        assert!(attached);
    }

    #[test]
    fn single_instance_socket_locks_precede_global_shortcuts_registration() {
        let src = include_str!("unix.rs");
        let body = src.split("#[cfg(all(test, target_os = \"linux\"))]").next().unwrap();
        let lock_pos = body.find("socket::lock_directory(socket)?").expect("lock_directory call");
        let bind_pos = body.find("socket::Socket::bind(socket)?").expect("Socket::bind call");
        let shortcuts_pos = body.find("core.with_shortcuts(app)").expect("with_shortcuts call");
        assert!(lock_pos < bind_pos && bind_pos < shortcuts_pos, "single-instance locks must run before GlobalShortcuts");
    }
}
