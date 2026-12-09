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
    let signals = ShutdownSignals::install()?;
    let _directory = socket::lock_directory(socket)?;
    let control = socket::Socket::bind(socket)?;
    let overlay = socket::Socket::bind(&overlay_socket_path(socket))?;
    let (core, inbox) = Core::new(backend, audio)?;
    let core = match clips {
        Some(dir) => core.with_clips_dir(dir),
        None => core,
    };
    let core = match settings {
        Some(path) => core.with_settings_path(path),
        None => core,
    };
    #[cfg(target_os = "linux")]
    let core = match shortcut_app {
        Some(app) => core.with_shortcuts(app),
        None => core,
    };
    let core = match game_catalog {
        Some(path) => {
            let catalog = crate::presence::Catalog::load(&path);
            let folders = crate::presence::Catalog::load(&path);
            core.with_game_detector(move || crate::presence::hyprland_game(&folders)).with_presence(crate::presence::Presence::start(
                move || crate::presence::hyprland_game(&catalog),
                std::time::Duration::from_secs(5),
            ))
        }
        None => core,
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
