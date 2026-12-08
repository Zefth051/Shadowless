use shadowless_core_proto::{request, serve, MockBackend};
#[cfg(windows)]
use shadowless_core_proto::{serve_with_engine_host, EngineHostConfig};
use std::env;
#[cfg(windows)]
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::process::ExitCode;

#[cfg(not(windows))]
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
            let backend = Box::new(MockBackend::new(env::temp_dir()));
            #[cfg(windows)]
            let result = serve_windows(socket, backend, args);
            #[cfg(not(windows))]
            let result = serve(socket, backend);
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
    mut args: impl Iterator<Item = OsString>,
) -> io::Result<u64> {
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
