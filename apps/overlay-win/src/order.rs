//! Keeps the overlay above games without fighting other windows for the top. Each `SetWindowPos` makes the desktop
//! compositor assign the hardware planes again, and that blinks over a game: a call that cannot win must not repeat.

use std::collections::HashMap;
use std::mem::{size_of, zeroed};
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{CloseHandle, HWND, RECT, SYSTEMTIME};
use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows_sys::Win32::Graphics::Gdi::IntersectRect;
use windows_sys::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::System::Threading::{OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// How many times the overlay goes back above the same window while the same program is in front.
const TRIES: u32 = 3;
const GIVEN_UP: u32 = u32::MAX;

/// What was already tried, for each pair of overlay window and window above it.
#[derive(Default)]
pub(super) struct Order {
    foreground: isize,
    tries: HashMap<(isize, isize), u32>,
}

impl Order {
    /// Another program in front is a new chance: a game the user comes back to must not hide the overlay for good.
    pub fn start_check(&mut self) {
        let foreground = unsafe { GetForegroundWindow() } as isize;
        if foreground != 0 && foreground != self.foreground {
            self.foreground = foreground;
            self.tries.clear();
        }
    }

    /// Puts `hwnd` above the windows that cover it, up to the first one it must stay below. `event` is what started the
    /// check.
    pub fn raise(&mut self, hwnd: HWND, monitor: &RECT, event: &str) {
        // The nearest one first.
        let mut covers = covering(hwnd);
        let mut limit = None;
        for (i, &cover) in covers.iter().enumerate() {
            let tries = self.tries.entry((hwnd as isize, cover as isize)).or_default();
            if let Some(reason) = refusal(*tries, || !fills(cover, monitor) && elevated(cover)) {
                if *tries != GIVEN_UP {
                    log(&format!("staying below {}: {reason}, after {event}", describe(cover)));
                }
                *tries = GIVEN_UP;
                limit = Some((i, cover));
                break;
            }
        }
        // Just below that window, the overlay can still be above the game.
        let after = limit.map_or(HWND_TOPMOST, |(i, cover)| {
            covers.truncate(i);
            cover
        });
        if covers.is_empty() {
            return;
        }
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOREDRAW;
        unsafe { SetWindowPos(hwnd, after, 0, 0, 0, 0, flags) };
        let still = covering(hwnd);
        for &cover in &covers {
            let failed = still.contains(&cover);
            let tries = self.tries.entry((hwnd as isize, cover as isize)).or_default();
            *tries = if failed { GIVEN_UP } else { *tries + 1 };
            let result = if failed { "could not go above it, not trying again" } else { "above it again" };
            log(&format!("covered by {}, {result}, after {event}", describe(cover)));
        }
    }
}

/// Why the overlay must stay below a window it was raised above `tries` times.
fn refusal(tries: u32, protected: impl FnOnce() -> bool) -> Option<&'static str> {
    match tries {
        // Anti-cheat and administrator windows. A game run as administrator fills the monitor, and gets its tries.
        0 if protected() => Some("it is elevated"),
        0..TRIES => None,
        GIVEN_UP => Some("already given up"),
        _ => Some("it keeps going back on top"),
    }
}

/// The windows above `hwnd` that hide part of it, from the nearest to the top one. Passive overlays like ours do not count.
fn covering(hwnd: HWND) -> Vec<HWND> {
    const PASSIVE: u32 = WS_EX_LAYERED | WS_EX_TRANSPARENT;
    let mut own: RECT = unsafe { zeroed() };
    if unsafe { GetWindowRect(hwnd, &mut own) } == 0 {
        return Vec::new();
    }
    // The order can change during the walk, so it has a limit.
    let above = std::iter::successors(Some(hwnd), |&window| Some(unsafe { GetWindow(window, GW_HWNDPREV) }));
    let above = above.skip(1).take_while(|window| !window.is_null()).take(1000);
    above
        .filter(|&window| unsafe {
            let (mut rect, mut shared, mut cloaked): (RECT, RECT, u32) = (zeroed(), zeroed(), 0);
            IsWindowVisible(window) != 0
                && GetWindowLongW(window, GWL_EXSTYLE) as u32 & PASSIVE != PASSIVE
                && GetWindowRect(window, &mut rect) != 0
                && IntersectRect(&mut shared, &rect, &own) != 0
                && (DwmGetWindowAttribute(window, DWMWA_CLOAKED as u32, (&mut cloaked as *mut u32).cast(), 4) != 0 || cloaked == 0)
        })
        .collect()
}

fn fills(window: HWND, monitor: &RECT) -> bool {
    let mut rect: RECT = unsafe { zeroed() };
    (unsafe { GetWindowRect(window, &mut rect) }) != 0
        && rect.left <= monitor.left
        && rect.top <= monitor.top
        && rect.right >= monitor.right
        && rect.bottom >= monitor.bottom
}

fn elevated(window: HWND) -> bool {
    let mut process = 0;
    unsafe { GetWindowThreadProcessId(window, &mut process) };
    elevated_process(process)
}

/// Whether a process runs as administrator. One that does not let itself be asked counts as elevated.
fn elevated_process(process: u32) -> bool {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process);
        if process.is_null() {
            return true;
        }
        let mut token = null_mut();
        let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token) != 0;
        CloseHandle(process);
        if !opened {
            return true;
        }
        let mut elevation: TOKEN_ELEVATION = zeroed();
        let mut size = size_of::<TOKEN_ELEVATION>() as u32;
        let known = GetTokenInformation(token, TokenElevation, (&mut elevation as *mut TOKEN_ELEVATION).cast(), size, &mut size) != 0;
        CloseHandle(token);
        !known || elevation.TokenIsElevated != 0
    }
}

/// The class and the process, never the title: it can hold private text.
fn describe(window: HWND) -> String {
    let (mut class, mut process) = ([0u16; 64], 0);
    let length = unsafe { GetClassNameW(window, class.as_mut_ptr(), class.len() as i32) }.max(0) as usize;
    unsafe { GetWindowThreadProcessId(window, &mut process) };
    format!("window class={:?} pid={process}", String::from_utf16_lossy(&class[..length]))
}

/// A line of `overlay.log`, with the local time to match it with what was seen on screen.
pub(super) fn log(text: &str) {
    let mut now: SYSTEMTIME = unsafe { zeroed() };
    unsafe { GetLocalTime(&mut now) };
    eprintln!("overlay-win: {:02}:{:02}:{:02}.{:03} {text}", now.wHour, now.wMinute, now.wSecond, now.wMilliseconds);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_that_wins_or_is_elevated_is_left_alone() {
        assert!(refusal(0, || true).is_some(), "elevated: not even once");
        assert!((0..TRIES).all(|tries| refusal(tries, || false).is_none()));
        assert!(refusal(TRIES, || false).is_some(), "it came back too many times");
        assert!(refusal(GIVEN_UP, || false).is_some(), "it could not be beaten");
    }

    #[test]
    fn the_system_process_counts_as_elevated() {
        assert!(elevated_process(4));
    }
}
