//! Start at login through the platform's desktop launcher.
//! Linux uses the dev bundle's XDG entry and Windows uses the desktop app's HKCU Run value.

use std::io;
#[cfg(target_os = "linux")]
use std::path::PathBuf;

#[cfg(target_os = "linux")]
const ENTRY: &str = "shadowless-dev.desktop";

#[cfg(target_os = "linux")]
fn entry_path() -> Option<PathBuf> {
    let dir = std::env::var_os("SHADOWLESS_AUTOSTART_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("XDG_CONFIG_HOME")
                .map(|d| PathBuf::from(d).join("autostart"))
                .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config/autostart")))
        })?;
    Some(dir.join(ENTRY))
}

#[cfg(target_os = "linux")]
fn quote(path: &str) -> String {
    // Desktop Entry Exec quoting: wrap in double quotes, escape " ` $ \ (and % as %%).
    let mut out = String::from("\"");
    for c in path.chars() {
        match c {
            '"' | '`' | '$' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '%' => out.push_str("%%"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(target_os = "linux")]
pub fn apply(enabled: bool) -> Result<(), String> {
    let path = entry_path().ok_or("No home directory for autostart")?;
    if !enabled {
        return match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("Could not remove the autostart entry: {e}")),
        };
    }
    let launcher = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|d| d.join("shadowless-dev.sh")))
        .filter(|p| p.is_file())
        .ok_or("Autostart needs the bundle launcher (shadowless-dev.sh) next to Core")?;
    let launcher = launcher.to_str().ok_or("Launcher path is not UTF-8")?;
    if launcher.contains(['\n', '\r']) {
        return Err("Launcher path contains a line break".into());
    }
    let dir = path.parent().expect("entry has a parent");
    std::fs::create_dir_all(dir).map_err(|e| format!("Could not create the autostart folder: {e}"))?;
    let body = format!(
        "[Desktop Entry]\nType=Application\nName=Shadowless (dev)\nComment=Shadowless dev build: background capture control\nExec={} up --gsr\nTerminal=false\nX-GNOME-Autostart-enabled=true\n",
        quote(launcher)
    );
    let tmp = dir.join(format!(".{ENTRY}.{}", std::process::id()));
    std::fs::write(&tmp, body).and_then(|()| std::fs::rename(&tmp, &path)).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("Could not write the autostart entry: {e}")
    })
}

#[cfg(any(windows, test))]
fn windows_run_value(exe: impl IntoIterator<Item = u16>) -> Vec<u16> {
    "\""
        .encode_utf16()
        .chain(exe)
        .chain("\" --background\0".encode_utf16())
        .collect()
}

#[cfg(windows)]
pub fn apply(enabled: bool) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;

    let command = if enabled {
        let exe = std::env::current_exe().map_err(|e| format!("Could not locate Core: {e}"))?;
        let dir = exe.parent().ok_or("Could not locate the desktop launcher folder")?;
        let sibling = dir.join("Shadowless.exe");
        // Portable builds may place Core in runtime next to the desktop app.
        let launcher = dir
            .parent()
            .filter(|_| dir.file_name().is_some_and(|name| name.eq_ignore_ascii_case("runtime")))
            .map(|root| root.join("Shadowless.exe"))
            .filter(|path| path.is_file())
            .unwrap_or(sibling);
        if !launcher.is_file() {
            return Err("Autostart needs the Shadowless.exe desktop launcher".into());
        }
        Some(windows_run_value(launcher.as_os_str().encode_wide()))
    } else {
        None
    };
    update_run_key(command.as_deref()).map_err(|e| format!("Could not update autostart: {e}"))
}

#[cfg(windows)]
fn update_run_key(command: Option<&[u16]>) -> io::Result<()> {
    use crate::win_security::wide;
    use std::ffi::OsStr;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW,
        HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
    };

    let subkey = wide(OsStr::new(r"Software\Microsoft\Windows\CurrentVersion\Run"))?;
    let name = wide(OsStr::new("Shadowless"))?;
    let mut key = null_mut();
    // SAFETY: subkey is NUL-terminated, key is writable, and optional pointers are null.
    let status = unsafe {
        if command.is_some() {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                null(),
                &mut key,
                null_mut(),
            )
        } else {
            RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_SET_VALUE, &mut key)
        }
    };
    match status {
        ERROR_SUCCESS => {}
        ERROR_FILE_NOT_FOUND if command.is_none() => return Ok(()),
        status => return Err(io::Error::from_raw_os_error(status as i32)),
    }

    // SAFETY: key is open, name is NUL-terminated, and data spans the supplied byte count.
    let status = unsafe {
        let status = if let Some(data) = command {
            RegSetValueExW(
                key,
                name.as_ptr(),
                0,
                REG_SZ,
                data.as_ptr().cast(),
                std::mem::size_of_val(data) as u32,
            )
        } else {
            RegDeleteValueW(key, name.as_ptr())
        };
        RegCloseKey(key);
        status
    };
    match status {
        ERROR_SUCCESS => Ok(()),
        ERROR_FILE_NOT_FOUND if command.is_none() => Ok(()),
        status => Err(io::Error::from_raw_os_error(status as i32)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn quoting_escapes_exec_specials() {
        assert_eq!(quote("/a b/$x\"y%"), "\"/a b/\\$x\\\"y%%\"");
    }

    #[test]
    fn windows_run_value_matches_the_desktop_launcher_command() {
        let exe = r"C:\Program Files\Grabación\Shadowless.exe";
        let expected: Vec<_> = format!("\"{exe}\" --background\0").encode_utf16().collect();
        assert_eq!(windows_run_value(exe.encode_utf16()), expected);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn disable_missing_entry_is_ok() {
        let dir = std::env::temp_dir().join(format!("sl-auto-{}", std::process::id()));
        std::env::set_var("SHADOWLESS_AUTOSTART_DIR", &dir);
        assert!(apply(false).is_ok());
        // Enabling needs the bundle launcher next to the test binary: refused with a clear reason.
        assert!(apply(true).unwrap_err().contains("launcher"));
        std::env::remove_var("SHADOWLESS_AUTOSTART_DIR");
    }
}
