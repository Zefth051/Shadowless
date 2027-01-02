//! Passive Shadowless overlay for Windows.

#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
#[path = "../../overlay-common/state.rs"]
mod state;

#[cfg(windows)]
slint::include_modules!();
#[cfg(windows)]
mod composition;
#[cfg(windows)]
mod order;
#[cfg(windows)]
mod pipe;
// The tray icon of the app, shown from here while the app is closed.
#[cfg(windows)]
#[allow(unused_imports)]
#[path = "../../shadowless-app/src/tray.rs"]
mod tray;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "../../shadowless-app/src/tray_icons.rs"]
mod tray_icons;
#[cfg(windows)]
#[path = "../../overlay-common/view.rs"]
mod view;
#[cfg(windows)]
mod win;
#[cfg(windows)]
mod window;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    match win::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("overlay-win: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("overlay-win runs on Windows. On Linux, use overlay-layer.");
}
