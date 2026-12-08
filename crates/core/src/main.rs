#[cfg(unix)]
mod serve_unix;

use shadowless_core_proto::request;
#[cfg(not(unix))]
use shadowless_core_proto::{serve, MockBackend};
#[cfg(windows)]
use shadowless_core_proto::{serve_with_engine_host, EngineHostConfig};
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
    core serve <pipe> --engine-host <exe> [--pipe <engine pipe name>]
    Use a local endpoint such as \\.\pipe\shadowless-<user SID>. The overlay uses the -overlay suffix.";

fn main() -> ExitCode {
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
    let args: Vec<_> = args.collect();
    if args.iter().any(|arg| arg == "--backend") {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "--backend is unsupported on Windows",
        ));
    }
    let mut args = args.into_iter();
    let Some(flag) = args.next() else {
        return serve(socket, backend);
    };
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, USAGE);
    if flag != "--engine-host" {
        return Err(invalid());
    }
    let mut config = EngineHostConfig::new(args.next().ok_or_else(invalid)?);
    if let Some(flag) = args.next() {
        if flag != "--pipe" {
            return Err(invalid());
        }
        config.pipe_name = Some(
            args.next()
                .and_then(|value| value.into_string().ok())
                .ok_or_else(invalid)?,
        );
    }
    if args.next().is_some() {
        return Err(invalid());
    }
    serve_with_engine_host(socket, backend, config)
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
