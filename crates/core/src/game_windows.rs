use crate::presence::Catalog;
use crate::win_security::owned;
use std::os::windows::io::AsRawHandle;
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

/// Match the foreground window's executable against the shared game catalog.
pub fn foreground_game(catalog: &Catalog) -> Option<String> {
    // SAFETY: GetForegroundWindow takes no arguments and returns a borrowed HWND.
    let window = unsafe { GetForegroundWindow() };
    if window.is_null() {
        return None;
    }

    let mut pid = 0;
    // SAFETY: pid is writable and Win32 reports an invalid window as failure.
    if unsafe { GetWindowThreadProcessId(window, &mut pid) } == 0 || pid == 0 {
        return None;
    }

    // SAFETY: OpenProcess returns an owned handle or a failure sentinel checked by owned.
    let process = unsafe { owned(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid)) }.ok()?;
    // A process can have an extended-length path, up to 32,767 UTF-16 code units.
    let mut image = vec![0u16; 32_768];
    let mut len = image.len() as u32;
    // SAFETY: process stays open and image has room for len UTF-16 code units.
    if unsafe {
        QueryFullProcessImageNameW(
            process.as_raw_handle(),
            PROCESS_NAME_WIN32,
            image.as_mut_ptr(),
            &mut len,
        )
    } == 0
    {
        return None;
    }

    let path = String::from_utf16_lossy(&image[..len as usize]);
    catalog.identify([path.as_str()]).map(str::to_owned)
}
