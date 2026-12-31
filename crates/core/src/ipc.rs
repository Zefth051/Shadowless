#[cfg(any(unix, windows))]
mod core;
#[cfg(all(test, unix))]
pub(crate) use core::tests::assert_recording_capability_replies;
#[cfg(any(unix, windows, test))]
mod overlay;
#[cfg(unix)]
mod socket;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
pub(crate) mod windows;

use contracts::{AudioPlan, CaptureBackend};
use std::io;
use std::path::{Path, PathBuf};

#[cfg(unix)]
pub use unix::{request, serve_full, serve_with_audio, serve_with_library};
#[cfg(windows)]
pub use windows::{request, serve_native, serve_with_audio};

/// The overlay reads immediately on connect, while control clients send a command first.
/// The overlay endpoint appends `.overlay` on Unix and `-overlay` on Windows.
pub fn overlay_socket_path(control_socket: &Path) -> PathBuf {
    let mut path = control_socket.as_os_str().to_owned();
    #[cfg(windows)]
    path.push("-overlay");
    #[cfg(not(windows))]
    path.push(".overlay");
    path.into()
}

/// Serve control and overlay clients using the default audio plan.
pub fn serve(socket: &Path, backend: Box<dyn CaptureBackend>) -> io::Result<u64> {
    serve_with_audio(socket, backend, AudioPlan::Mixed)
}

#[cfg(not(any(unix, windows)))]
pub fn serve_with_audio(
    _socket: &Path,
    _backend: Box<dyn CaptureBackend>,
    _audio: AudioPlan,
) -> io::Result<u64> {
    Err(unsupported())
}

#[cfg(not(any(unix, windows)))]
pub fn request(_socket: &Path, _line: &str) -> io::Result<String> {
    Err(unsupported())
}

#[cfg(not(any(unix, windows)))]
fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "Core IPC transport is unavailable on this platform",
    )
}
