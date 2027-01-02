//! Opens the user's file manager on a clip: Explorer, or the one registered for folders instead.

use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::{null, null_mut};
use windows_sys::core::w;
use windows_sys::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE};
use windows_sys::Win32::UI::Shell::{
    AssocQueryStringW, ILFree, SHOpenFolderAndSelectItems, SHParseDisplayName, ShellExecuteW, ASSOCF_NONE,
    ASSOCSTR_COMMAND,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

/// `path` as shell functions and other programs take it: no `\\?\` prefix, and only backslashes.
pub(crate) fn shell_path(path: &Path) -> String {
    let raw = path.as_os_str().to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_owned()
    }
    .replace('/', "\\")
}

fn wide(text: &str) -> Vec<u16> {
    OsStr::new(text).encode_wide().chain([0]).collect()
}

/// The program in a registered command, in lower case and without its folder: `"C:\x\files.exe" "%1"` is `files.exe`.
fn program(command: &str) -> String {
    let command = command.trim();
    let path = match command.strip_prefix('"') {
        Some(rest) => rest.split('"').next().unwrap_or_default(),
        // Unquoted, the folder itself can have spaces.
        None => command.to_ascii_lowercase().find(".exe").map_or(command, |end| &command[..end + 4]),
    };
    path.rsplit(['\\', '/']).next().unwrap_or_default().to_ascii_lowercase()
}

/// What opens folders instead of Explorer, if anything does. Windows 11's own entry has no command, only a COM class.
fn other_file_manager() -> Option<String> {
    [w!("Directory"), w!("Folder")].into_iter().find_map(|class| {
        let mut command = [0u16; 1024];
        let mut len = command.len() as u32;
        // SAFETY: the names are terminated and the buffer holds len UTF-16 units.
        let result = unsafe { AssocQueryStringW(ASSOCF_NONE, ASSOCSTR_COMMAND, class, w!("open"), command.as_mut_ptr(), &mut len) };
        if result != 0 {
            return None;
        }
        let end = command.iter().position(|&c| c == 0).unwrap_or(command.len());
        let program = program(&String::from_utf16_lossy(&command[..end]));
        (!program.is_empty() && program != "explorer.exe").then_some(program)
    })
}

/// Explorer, with the file selected.
fn select_in_explorer(file: &str) -> io::Result<()> {
    let name = wide(file);
    let mut item = null_mut();
    // SAFETY: name is terminated; item receives an ID list that is freed below. Zero child items select `item` itself.
    let result = unsafe {
        let parsed = SHParseDisplayName(name.as_ptr(), null_mut(), &mut item, 0, null_mut());
        if parsed < 0 {
            parsed
        } else {
            let opened = SHOpenFolderAndSelectItems(item, 0, null(), 0);
            ILFree(item);
            opened
        }
    };
    if result < 0 { Err(io::Error::from_raw_os_error(result)) } else { Ok(()) }
}

fn open_folder(folder: &str) -> io::Result<()> {
    let folder = wide(folder);
    // SAFETY: every string is terminated and lives through the call.
    let result = unsafe { ShellExecuteW(null_mut(), w!("open"), folder.as_ptr(), null(), null(), SW_SHOWNORMAL) } as isize;
    // Up to 32 is an error code.
    if result > 32 { Ok(()) } else { Err(io::Error::from_raw_os_error(result as i32)) }
}

/// Opens the folder of a file, with the file selected where the file manager can, or the folder itself.
/// It can wait for the file manager: do not call it from a UI thread.
pub fn show_in_folder(path: &Path) -> io::Result<()> {
    let shown = shell_path(path);
    let folder = if path.is_dir() { shown.clone() } else { path.parent().map(shell_path).unwrap_or_else(|| shown.clone()) };
    // SAFETY: balanced below when it succeeded.
    let com = unsafe { CoInitializeEx(null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32) } >= 0;
    let result = show(path.is_file(), &shown, &folder, other_file_manager(), select_in_explorer, open_folder);
    if com {
        // SAFETY: this thread initialized COM above.
        unsafe { CoUninitialize() };
    }
    result
}

fn show(
    is_file: bool,
    path: &str,
    folder: &str,
    other: Option<String>,
    select: impl Fn(&str) -> io::Result<()>,
    open: impl Fn(&str) -> io::Result<()>,
) -> io::Result<()> {
    shadowless_diagnostics::notice!("show in folder: path={:?} file={} manager={:?}", path, is_file, other.as_deref().unwrap_or("explorer.exe"));
    // Other file managers do not implement selection, and asking for it opens nothing.
    if is_file && other.is_none() {
        match select(path) {
            Ok(()) => return Ok(()),
            Err(error) => shadowless_diagnostics::notice!("show in folder: selecting the file failed, opening its folder: {:?}", error.to_string()),
        }
    }
    let result = open(folder);
    if let Err(error) = &result {
        shadowless_diagnostics::notice!("show in folder: opening {:?} failed: {:?}", folder, error.to_string());
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn paths_lose_the_verbatim_prefix_and_forward_slashes() {
        assert_eq!(shell_path(Path::new(r"\\?\C:\Clips/Game\a b.mp4")), r"C:\Clips\Game\a b.mp4");
        assert_eq!(shell_path(Path::new(r"\\?\UNC\nas\clips\a.mp4")), r"\\nas\clips\a.mp4");
        assert_eq!(shell_path(Path::new("D:/Clips")), r"D:\Clips");
    }

    #[test]
    fn the_registered_program_is_read_from_its_command() {
        assert_eq!(program(r#""C:\Users\me\rustyfiles\RustyFiles.exe" "%1""#), "rustyfiles.exe");
        assert_eq!(program(r"C:\WINDOWS\Explorer.exe"), "explorer.exe");
        assert_eq!(program(r"C:\Program Files\Other Files\of.exe /open %1"), "of.exe");
        assert_eq!(program(""), "");
    }

    /// What was called, with the select call failing or not.
    fn calls(is_file: bool, other: Option<&str>, select_works: bool) -> Vec<String> {
        let calls = RefCell::new(Vec::new());
        let note = |what: &str, path: &str| calls.borrow_mut().push(format!("{what} {path}"));
        show(
            is_file,
            r"C:\c\a.mp4",
            r"C:\c",
            other.map(Into::into),
            |path| { note("select", path); if select_works { Ok(()) } else { Err(io::Error::other("no")) } },
            |path| { note("open", path); Ok(()) },
        )
        .unwrap();
        calls.into_inner()
    }

    #[test]
    fn only_explorer_is_asked_to_select_and_the_folder_always_opens() {
        assert_eq!(calls(true, None, true), [r"select C:\c\a.mp4"]);
        assert_eq!(calls(true, None, false), [r"select C:\c\a.mp4", r"open C:\c"]);
        assert_eq!(calls(true, Some("rustyfiles.exe"), true), [r"open C:\c"]);
        assert_eq!(calls(false, None, true), [r"open C:\c"]);
    }

    /// Prints what this PC has registered. Opens nothing.
    #[test]
    fn the_registration_of_this_pc_can_be_read() {
        println!("folders open with {:?}", other_file_manager());
    }
}
