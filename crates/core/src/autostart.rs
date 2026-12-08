//! Start-at-login for the dev build (Linux XDG autostart). The entry runs the bundle's
//! launcher (`shadowless-dev.sh up --gsr`), which starts Core + overlay without a window,
//! so capture control survives with the UI closed. It never touches the stable app's entry.

use std::io;
use std::path::PathBuf;

const ENTRY: &str = "shadowless-dev.desktop";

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_escapes_exec_specials() {
        assert_eq!(quote("/a b/$x\"y%"), "\"/a b/\\$x\\\"y%%\"");
    }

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
