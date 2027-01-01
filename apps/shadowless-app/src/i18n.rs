//! Maps the English messages composed in Rust to translation keys. The text itself is the
//! key (Slint's `Tr.message` holds the `@tr` strings), so untranslated or unknown text is
//! shown as is. Logic never compares translated text.

/// `(key, args)` for a known message; `None` if it must be shown verbatim.
pub fn classify(text: &str) -> Option<(&'static str, Vec<String>)> {
    const EXACT: &[&str] = &[
        "Replay started",
        "Recording paused",
        "Recording resumed",
        "Replay stopped",
        "Recording started",
        "Recording stopped",
        "Replay buffer stopped unexpectedly.",
        "Recording stopped unexpectedly.",
        "Clip saved",
        "Clip saved in main folder",
        "Waiting for Core events",
        "No clips found",
        "Core capabilities unavailable",
        "Available",
        "Unavailable",
        "Merging…",
        "Select 2 to 16 clips to merge",
        "This clip's file was not found in the library folder. It may have been moved or deleted, or the library folder changed.",
        "Cancelling…",
        "System default",
        "Not connected",
        "That audio device is no longer connected.",
        "None",
        "No clips folder configured. Launch with --clips-dir to choose a folder.",
        "Update status is unavailable while Core is not connected.",
        "In-app updates are off in this build. New versions are published on GitHub Releases.",
        "Updates need the system curl program, which was not found. Install curl and reopen Settings.",
        "Checking for updates…",
        "Verifying the download (SHA-256)…",
        "Installing…",
        "Update installed. Restart Shadowless to use it.",
        "The update failed.",
        "Check again",
        "Install update…",
        "Try again",
        "Check for updates",
        "Input overlay is only available on Linux with Core connected.",
        "Input overlay is off. Shadowless does not open any input device.",
        "Reading the selected input devices for the overlay.",
        "No supported keyboard, mouse or controller is connected.",
        "Shadowless cannot read your input devices yet.",
        "The input source is not running.",
        "The input access helper is not installed with this build, so access cannot be granted from here.",
        "Access setup is unavailable: pkexec (polkit) was not found.",
        "Grant access to the devices below. Your system asks for your password once; the permission stays after a restart.",
        "Grant access",
        "Input access removed.",
        "Input access removal is incomplete. Select Revoke access to try again.",
        "Input access removal is incomplete. Automatic cleanup is unavailable.",
        "The request was cancelled.",
        "Exporting diagnostics…",
        "Select at least one device first.",
        "Waiting for the system authorization dialog…",
    ];
    if let Some(known) = EXACT.iter().find(|k| **k == text) {
        return Some((known, vec![]));
    }
    let after = |prefix: &str| text.strip_prefix(prefix).map(str::to_owned);
    if let Some(rest) = after("Clip saved · ") {
        return Some(("Clip saved · {}", vec![rest]));
    }
    if let Some(rest) = after("Core reported an error: ") {
        return Some(("Core reported an error: {}", vec![rest]));
    }
    if let Some(rest) = after("Saved as ") {
        return Some(("Saved as {}", vec![rest]));
    }
    if let Some(rest) = after("Trim failed: ") {
        return Some(("Trim failed: {}", vec![rest]));
    }
    if let Some(rest) = after("Could not send command to Core: ") {
        return Some(("Could not send command to Core: {}", vec![rest]));
    }
    if let Some(rest) = after("Core is unavailable. Retrying. (") {
        return Some(("Core is unavailable. Retrying. ({})", vec![rest.trim_end_matches(')').into()]));
    }
    if let Some(rest) = after("Connection to Core lost. Retrying. (") {
        return Some(("Connection to Core lost. Retrying. ({})", vec![rest.trim_end_matches(')').into()]));
    }
    if let Some(rest) = after("Could not ") {
        if let Some((label, err)) = rest.split_once(": ") {
            const LABELS: &[&str] = &[
                "start replay",
                "start recording",
                "pause the recording",
                "resume the recording",
                "stop capture",
                "save clip",
                "move the clip to the Trash",
                "change setting",
                "read the clip",
                "trim the clip",
                "merge the clips",
                "cancel the trim",
            ];
            if LABELS.contains(&label) {
                return Some(("Could not {}: {}", vec![label.into(), err.into()]));
            }
        }
    }
    // Settings → Input / About: one variable part (version, path, reason) between fixed text.
    const AROUND: &[(&str, &str, &str)] = &[
        ("Shadowless {} is up to date.", "Shadowless ", " is up to date."),
        ("Downloading Shadowless {}…", "Downloading Shadowless ", "…"),
        ("Shadowless {} is available. Download it from GitHub Releases: in-app install works only when Shadowless runs from its AppImage.", "Shadowless ", " is available. Download it from GitHub Releases: in-app install works only when Shadowless runs from its AppImage."),
        ("The input source stopped: {}", "The input source stopped: ", ""),
        ("Diagnostics were not exported: {}", "Diagnostics were not exported: ", ""),
        ("Saved {}", "Saved ", ""),
        ("Not a folder: {}", "Not a folder: ", ""),
        ("Your previous Shadowless settings were not carried over: {}", "Your previous Shadowless settings were not carried over: ", ""),
    ];
    for (key, prefix, suffix) in AROUND {
        if let Some(mid) = text.strip_prefix(prefix).and_then(|t| t.strip_suffix(suffix)).filter(|m| !m.is_empty()) {
            return Some((key, vec![mid.to_owned()]));
        }
    }
    // "Shadowless 0.4.1 is available (123.0 MB)."
    if let Some((version, size)) = text.strip_prefix("Shadowless ").and_then(|t| t.strip_suffix(").")).and_then(|t| t.split_once(" is available (")) {
        return Some(("Shadowless {} is available ({}).", vec![version.to_owned(), size.to_owned()]));
    }
    None
}

/// Lines of the capabilities summary: `label · value`.
pub fn caps_line(line: &str) -> Option<(&'static str, String)> {
    const LABELS: &[&str] = &["Per-app audio", "Audio tracks", "Game capture"];
    let (label, value) = line.split_once(" · ")?;
    let label = LABELS.iter().find(|l| **l == label)?;
    Some((label, value.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_known_messages_only() {
        assert_eq!(classify("Replay started").unwrap().0, "Replay started");
        let (key, args) = classify("Clip saved · a.mp4").unwrap();
        assert_eq!((key, args), ("Clip saved · {}", vec!["a.mp4".to_string()]));
        let (key, args) = classify("Could not save clip: boom").unwrap();
        assert_eq!((key, args.len()), ("Could not {}: {}", 2));
        assert!(classify("Could not frobnicate: x").is_none());
        assert_eq!(classify("Your previous Shadowless settings were not carried over: denied").unwrap(),
            ("Your previous Shadowless settings were not carried over: {}", vec!["denied".to_string()]));
        assert!(classify("whatever the engine said").is_none());
        assert_eq!(caps_line("Per-app audio · Available").unwrap().1, "Available");
        assert_eq!(classify("Shadowless 0.4.1 is up to date.").unwrap(), ("Shadowless {} is up to date.", vec!["0.4.1".to_string()]));
        assert_eq!(classify("Shadowless 0.4.1 is available (12.0 MB).").unwrap().1, vec!["0.4.1".to_string(), "12.0 MB".to_string()]);
        assert_eq!(classify("Saved /x/d.zip").unwrap(), ("Saved {}", vec!["/x/d.zip".to_string()]));
        assert_eq!(classify("Installing…").unwrap().0, "Installing…");
        assert!(classify("Saved ").is_none());
        assert_eq!(classify("Saved as a.mp4").unwrap().0, "Saved as {}", "older prefixes win");
    }
}
