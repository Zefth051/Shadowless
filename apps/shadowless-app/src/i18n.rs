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
        "Clip saved",
        "Waiting for Core events",
        "No clips found",
        "Core capabilities unavailable",
        "Available",
        "Unavailable",
        "Merging…",
        "Select 2 to 16 clips to merge",
        "Cancelling…",
        "System default",
        "None",
        "No clips folder configured. Launch with --clips-dir to choose a folder.",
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
    None
}

/// Lines of the capabilities summary: `label · value`.
pub fn caps_line(line: &str) -> Option<(&'static str, String)> {
    const LABELS: &[&str] = &["Per-app audio", "Dynamic audio tracks", "Game capture"];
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
        assert!(classify("whatever the engine said").is_none());
        assert_eq!(caps_line("Per-app audio · Available").unwrap().1, "Available");
    }
}
