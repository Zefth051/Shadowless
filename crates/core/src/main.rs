use shadowless_core_proto::{request, serve, MockBackend};
use std::env;
use std::io;
use std::path::Path;
use std::process::ExitCode;

#[cfg(not(windows))]
const USAGE: &str = "usage: core <serve|req> <socket> [cmd]\n\
    The socket must be in a private (0700) directory. The overlay connects to <socket>.overlay.";
#[cfg(windows)]
const USAGE: &str = r"usage: core <serve|req> <pipe> [cmd]
    Use a local endpoint such as \\.\pipe\shadowless-<user SID>. The overlay uses the -overlay suffix.";

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let (Some(mode), Some(socket)) = (args.next(), args.next()) else {
        eprintln!("{USAGE}");
        return ExitCode::FAILURE;
    };
    let socket = Path::new(&socket);
    let result = match mode.to_str() {
        Some("serve") => serve(socket, Box::new(MockBackend::new(env::temp_dir())))
            .map(|events| eprintln!("events broadcast: {events}")),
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
