//! Keeps the overlay above games without fighting other windows for the top. Each `SetWindowPos` makes the desktop
//! compositor assign the hardware planes again, and that blinks over a game: a call that cannot win must not repeat.

use std::mem::{size_of, zeroed};
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{CloseHandle, HWND, RECT, SYSTEMTIME};
use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows_sys::Win32::Graphics::Gdi::IntersectRect;
use windows_sys::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::System::Threading::{
    OpenProcess, OpenProcessToken, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// Programs the overlay never goes above, by the start of their file name in lower case: EA Javelin, Easy Anti-Cheat,
/// BattlEye and Vanguard.
const ANTI_CHEATS: [&str; 7] =
    ["eaanticheat", "easyanticheat", "start_protected_game", "beservice", "vgc.", "vgtray.", "vgm."];

/// The window in front at the last check. The overlay is raised once for each, and a raise that does not last is not
/// repeated: that is a fight, and it blinks.
#[derive(Default)]
pub(super) struct Order {
    foreground: isize,
}

impl Order {
    /// The window in front, if it is another one than in the last check and the overlay can go above it.
    pub fn new_foreground(&mut self) -> Option<HWND> {
        let foreground = unsafe { GetForegroundWindow() };
        if !self.changed(foreground as isize) {
            return None;
        }
        if anti_cheat(process_of(foreground)) {
            log(&format!("not raised, an anti-cheat is in front: {}", describe(foreground)));
            return None;
        }
        Some(foreground)
    }

    fn changed(&mut self, foreground: isize) -> bool {
        foreground != 0 && std::mem::replace(&mut self.foreground, foreground) != foreground
    }
}

/// Puts `hwnd` above the windows that cover it, up to the first one it must stay below. One call, never repeated.
pub(super) fn raise(hwnd: HWND, monitor: &RECT, foreground: HWND) {
    // The nearest one first.
    let covers = covering(hwnd);
    let limit = covers.iter().position(|&cover| {
        let process = process_of(cover);
        // A game can run as administrator: it is in front and fills the monitor.
        anti_cheat(process) || !(cover == foreground && fills(cover, monitor)) && elevated_process(process)
    });
    if let Some(i) = limit {
        log(&format!("staying below {}", describe(covers[i])));
    }
    // Just below that window, the overlay can still be above the game.
    let after = limit.map_or(HWND_TOPMOST, |i| covers[i]);
    let covers = &covers[..limit.unwrap_or(covers.len())];
    if covers.is_empty() {
        return;
    }
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOREDRAW;
    unsafe { SetWindowPos(hwnd, after, 0, 0, 0, 0, flags) };
    for &cover in covers {
        log(&format!("raised above {}", describe(cover)));
    }
}

/// The windows above `hwnd` that hide part of it, from the nearest to the top one. Passive overlays like ours do
/// not count, except the ones of an anti-cheat.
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
                && GetWindowRect(window, &mut rect) != 0
                && IntersectRect(&mut shared, &rect, &own) != 0
                && (DwmGetWindowAttribute(window, DWMWA_CLOAKED as u32, (&mut cloaked as *mut u32).cast(), 4) != 0 || cloaked == 0)
                && (GetWindowLongW(window, GWL_EXSTYLE) as u32 & PASSIVE != PASSIVE || anti_cheat(process_of(window)))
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

fn process_of(window: HWND) -> u32 {
    let mut process = 0;
    unsafe { GetWindowThreadProcessId(window, &mut process) };
    process
}

/// One that does not even tell its name counts as an anti-cheat.
fn anti_cheat(process: u32) -> bool {
    process_name(process).is_none_or(|name| is_anti_cheat(&name))
}

fn is_anti_cheat(name: &str) -> bool {
    let name = name.to_lowercase();
    ANTI_CHEATS.iter().any(|known| name.starts_with(known))
}

/// The file name of a process, without its folder.
fn process_name(process: u32) -> Option<String> {
    let mut path = [0u16; 1024];
    let mut length = path.len() as u32;
    let known = unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process);
        if process.is_null() {
            return None;
        }
        let known = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, path.as_mut_ptr(), &mut length) != 0;
        CloseHandle(process);
        known
    };
    let path = known.then(|| String::from_utf16_lossy(&path[..length as usize]))?;
    path.rsplit('\\').next().map(str::to_owned)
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
    let mut class = [0u16; 64];
    let length = unsafe { GetClassNameW(window, class.as_mut_ptr(), class.len() as i32) }.max(0) as usize;
    let process = process_of(window);
    let name = process_name(process).unwrap_or_else(|| "unknown".into());
    format!("window class={:?} process={name:?} pid={process}", String::from_utf16_lossy(&class[..length]))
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
    fn the_overlay_is_raised_once_for_each_foreground_window() {
        let mut order = Order::default();
        assert!(!order.changed(0), "nothing is in front");
        assert!(order.changed(1));
        assert!(!order.changed(1), "the same window again: no second try");
        assert!(!order.changed(0) && !order.changed(1), "nothing in front for a moment is not a change");
        assert!(order.changed(2) && order.changed(1));
    }

    #[test]
    fn anti_cheats_are_known_by_their_file_name() {
        for name in [
            "EAAntiCheat.GameServiceLauncher.exe", "EAAntiCheat.GameService.exe", "EasyAntiCheat.exe", "EasyAntiCheat_EOS.exe",
            "start_protected_game.exe", "BEService.exe", "BEService_x64.exe", "vgc.exe", "vgtray.exe",
        ] {
            assert!(is_anti_cheat(name), "{name}");
        }
        for name in ["GW2.Main_Win64_Retail.exe", "vgcompanion.exe", "explorer.exe", "EADesktop.exe"] {
            assert!(!is_anti_cheat(name), "{name}");
        }
        assert!(anti_cheat(0), "a process that cannot be asked");
        assert!(!anti_cheat(std::process::id()));
    }

    #[test]
    fn the_system_process_counts_as_elevated() {
        assert!(elevated_process(4));
    }
}
