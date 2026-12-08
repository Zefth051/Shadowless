use super::core::{attach_io, request_io, Core, Feed, Inbox, Message};
use super::{overlay_socket_path, socket};
use contracts::{AudioPlan, CaptureBackend};
use std::io::{self, ErrorKind};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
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
    core.run()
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
