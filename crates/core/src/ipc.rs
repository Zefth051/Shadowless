#[cfg(any(unix, test))]
mod overlay;
#[cfg(unix)]
mod socket;
#[cfg(unix)]
mod unix;

use contracts::{AudioPlan, CaptureBackend};
use std::io;
use std::path::{Path, PathBuf};

#[cfg(unix)]
pub use unix::{request, serve_with_audio};

/// The overlay reads immediately on connect, while control clients send a command first.
pub fn overlay_socket_path(control_socket: &Path) -> PathBuf {
    let mut path = control_socket.as_os_str().to_owned();
    path.push(".overlay");
    path.into()
}

/// Serve control and overlay clients using the default audio plan.
pub fn serve(socket: &Path, backend: Box<dyn CaptureBackend>) -> io::Result<u64> {
    serve_with_audio(socket, backend, AudioPlan::Mixed)
}

#[cfg(not(unix))]
pub fn serve_with_audio(
    _socket: &Path,
    _backend: Box<dyn CaptureBackend>,
    _audio: AudioPlan,
) -> io::Result<u64> {
    Err(unsupported())
}

#[cfg(not(unix))]
pub fn request(_socket: &Path, _line: &str) -> io::Result<String> {
    Err(unsupported())
}

#[cfg(not(unix))]
fn unsupported() -> io::Error {
    // TODO: Implement a same-user named-pipe transport on Windows.
    io::Error::new(
        io::ErrorKind::Unsupported,
        "Core IPC transport is unavailable on this platform",
    )
}

#[cfg(all(windows, test))]
mod tests {
    use super::{request, serve};
    use crate::MockBackend;
    use std::{io::ErrorKind, path::Path};

    #[test]
    fn transport_is_unsupported() {
        let endpoint = Path::new("core.sock");
        let backend = Box::new(MockBackend::new(std::env::temp_dir()));
        assert_eq!(
            serve(endpoint, backend).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
        assert_eq!(
            request(endpoint, "caps").unwrap_err().kind(),
            ErrorKind::Unsupported
        );
    }
}
