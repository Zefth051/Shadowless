#[cfg(unix)]
mod serve_unix;

use shadowless_core_proto::request;
#[cfg(not(unix))]
use shadowless_core_proto::{serve, MockBackend};
#[cfg(windows)]
use shadowless_core_proto::serve_native;
use std::env;
#[cfg(windows)]
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::process::ExitCode;

#[cfg(unix)]
const USAGE: &str = "usage: core req <socket> [cmd]\n\
    core serve <socket> [--backend mock|gsr] [--gsr-bin <path>] [--clips-dir <dir>]\n\
    [--token-dir <dir>] [--audio mixed|tracks:<spec>] [--replay-seconds N]\n\
    Example audio plan: tracks:1=system,2=mic,3=app:Firefox\n\
    GSR requires an absolute executable path, an existing absolute 0700 clips directory,\n\
    and a dedicated token directory. Replay defaults to 10 seconds.\n\
    The socket must be in a private (0700) directory. The overlay connects to <socket>.overlay.";
#[cfg(not(any(unix, windows)))]
const USAGE: &str = "usage: core <serve|req> <socket> [cmd]\n\
    The socket must be in a private (0700) directory. The overlay connects to <socket>.overlay.";
#[cfg(windows)]
const USAGE: &str = r"usage: core <serve|req> <pipe> [cmd]
    core serve <pipe> [--clips-dir <dir>] [--mock]
    Shadowless.exe selects the production endpoint \\.\pipe\shadowless-<user SID>.
    The overlay uses the -overlay suffix.";

fn main() -> ExitCode {
    #[cfg(windows)]
    shadowless_engine_win::enable_per_monitor_dpi_awareness();
    // `shadowless-core launch [0.3 options]`: the release launcher behind AppRun.
    #[cfg(unix)]
    if env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("launch")) {
        let args = env::args().skip(2);
        return ExitCode::from(shadowless_core_proto::launcher::main(args) as u8);
    }
    let mut args = env::args_os().skip(1);
    let (Some(mode), Some(socket)) = (args.next(), args.next()) else {
        eprintln!("{USAGE}");
        return ExitCode::FAILURE;
    };
    let socket = Path::new(&socket);
    let result = match mode.to_str() {
        Some("serve") => {
            #[cfg(unix)]
            let result = serve_unix::run(socket, args);
            #[cfg(windows)]
            let result = serve_windows(socket, Box::new(MockBackend::new(env::temp_dir())), args);
            #[cfg(not(any(unix, windows)))]
            let result = serve(socket, Box::new(MockBackend::new(env::temp_dir())));
            result.map(|events| eprintln!("events broadcast: {events}"))
        }
        Some("req") => match args.next() {
            Some(cmd) => cmd
                .to_str()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "command must be UTF-8"))
                .and_then(|cmd| request(socket, cmd)),
            None => request(socket, "caps"),
        }
        .map(|reply| println!("{reply}")),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Core IPC at {}: {err}", socket.display());
            ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
fn serve_windows(
    socket: &Path,
    backend: Box<MockBackend>,
    args: impl Iterator<Item = OsString>,
) -> io::Result<u64> {
    let mut args = args.peekable();
    let mut clips_dir = None;
    let mut use_mock = false;
    while let Some(arg) = args.next() {
        if arg == "--clips-dir" {
            clips_dir = Some(std::path::PathBuf::from(
                args.next()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, USAGE))?,
            ));
        } else if arg == "--mock" {
            use_mock = true;
        } else if arg == "--backend" {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "--backend is unsupported on Windows",
            ));
        } else {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE));
        }
    }
    if use_mock {
        return serve(socket, backend);
    }
    serve_native(socket, clips_dir)
}

#[cfg(all(windows, test))]
#[test]
fn windows_rejects_backend_selection() {
    for backend in ["mock", "gsr"] {
        let error = serve_windows(
            Path::new(r"\\.\pipe\unused"),
            Box::new(MockBackend::new(env::temp_dir())),
            ["--backend", backend].into_iter().map(OsString::from),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert_eq!(error.to_string(), "--backend is unsupported on Windows");
    }
}
