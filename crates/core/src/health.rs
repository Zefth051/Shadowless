//! Capture health: classify a backend failure into a stable kind with an actionable sentence and a redacted detail.
//!
//! This is event-driven and costs nothing while recording: it only looks at errors the backends already report
//! (start failures, `Event::Failed`, host fault codes). It never inspects frames, never reads back the GPU and never
//! decides anything from what a recording looks like, so a legitimately black game frame can not be mistaken for a
//! failure, and no recording is ever deleted because of it.
use contracts::BackendError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    CaptureInit,
    EncoderInit,
    GpuSelection,
    CaptureMethod,
    DisplayUnavailable,
    PermissionDenied,
    DeviceLost,
    RecorderExited,
    FramesStalled,
    Unknown,
}

impl Kind {
    pub fn id(self) -> &'static str {
        match self {
            Self::CaptureInit => "capture-init",
            Self::EncoderInit => "encoder-init",
            Self::GpuSelection => "gpu-selection",
            Self::CaptureMethod => "capture-method",
            Self::DisplayUnavailable => "display-unavailable",
            Self::PermissionDenied => "permission-denied",
            Self::DeviceLost => "device-lost",
            Self::RecorderExited => "recorder-exited",
            Self::FramesStalled => "frames-stalled",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Health {
    pub kind: Kind,
    /// Short title for a notification.
    pub title: &'static str,
    /// What the user can do about it.
    pub action: &'static str,
    /// The backend's own wording with paths, user names and long tails removed.
    pub detail: String,
}

/// Keep diagnostics free of private data: file-system paths (Unix, Windows, UNC) become `<path>`, whitespace is
/// collapsed and the text is capped. The result is safe to show in a toast, a log line or a bug report.
pub fn redact(text: &str) -> String {
    let mut out = Vec::new();
    for word in text.split_whitespace() {
        let core = word.trim_matches(|c: char| matches!(c, '"' | '\'' | '(' | ')' | '[' | ']' | ',' | ';'));
        let bytes = core.as_bytes();
        let drive = bytes.len() > 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/');
        let path = core.starts_with('/') && core.len() > 1 || core.starts_with("\\\\") || drive || core.starts_with("~/");
        out.push(if path { "<path>".to_owned() } else { word.to_owned() });
    }
    let mut joined = out.join(" ");
    if joined.chars().count() > 160 {
        joined = joined.chars().take(157).collect::<String>() + "...";
    }
    joined
}

pub fn classify(error: &BackendError) -> Health {
    let (kind, message) = match error {
        BackendError::PermissionRequired(_) => (Kind::PermissionDenied, String::new()),
        BackendError::EngineCrashed { code } => (Kind::RecorderExited, format!("exit code {code}")),
        BackendError::Transient(text) | BackendError::UnknownResult { reason: text, .. } => (from_text(text), redact(text)),
        BackendError::Unsupported | BackendError::NotRunning | BackendError::NotRecording | BackendError::RecordingPaused => {
            (Kind::Unknown, error.to_string())
        }
    };
    let (title, action) = describe(kind);
    Health { kind, title, action, detail: message }
}

fn from_text(text: &str) -> Kind {
    let t = text.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| t.contains(n));
    if has(&["gpu-unavailable", "gpu-ambiguous", "gpu-changed", "gpu-video-init-failed"]) {
        Kind::GpuSelection
    } else if has(&["capture-method-unavailable", "capture-method-init-failed"]) {
        Kind::CaptureMethod
    } else if has(&["capture-display-unavailable", "monitor disconnected", "output removed", "display removed"]) {
        Kind::DisplayUnavailable
    } else if has(&["device lost", "device-lost", "device_removed", "device removed", "device_hung", "device_reset"]) {
        Kind::DeviceLost
    } else if has(&["permission", "access denied", "not permitted", "portal denied", "cancelled by the user"]) {
        Kind::PermissionDenied
    } else if has(&["encoder-unavailable", "encoder", "nvenc", "vaapi", "qsv", "amf"]) {
        Kind::EncoderInit
    } else if has(&["replay-faulted", "unhealthy", "no frames", "stalled", "timestamps"]) {
        Kind::FramesStalled
    } else if has(&["exited unexpectedly", "crashed", "replay-stopped"]) {
        Kind::RecorderExited
    } else if has(&["replay-start-failed", "capture", "could not start"]) {
        Kind::CaptureInit
    } else {
        Kind::Unknown
    }
}

fn describe(kind: Kind) -> (&'static str, &'static str) {
    match kind {
        Kind::CaptureInit => ("Capture could not start", "Check that the selected display still exists, then start Instant Clip again."),
        Kind::EncoderInit => ("Video encoder could not start", "Try another codec in Settings, or update the graphics driver."),
        Kind::GpuSelection => ("Capture GPU problem", "Open Settings > Video and choose Automatic, or reconnect the selected GPU."),
        Kind::CaptureMethod => ("Capture method problem", "Open Settings > Video and choose Automatic or another capture method."),
        Kind::DisplayUnavailable => ("Display unavailable", "Choose Automatic or another display in Settings > Video."),
        Kind::PermissionDenied => ("Capture permission needed", "Allow screen capture when asked, then start again."),
        Kind::DeviceLost => ("Graphics device was lost", "A driver reset or GPU removal stopped capture. Start Instant Clip again."),
        Kind::RecorderExited => ("Recorder stopped unexpectedly", "Start Instant Clip again. Your saved clips are not affected."),
        Kind::FramesStalled => ("Capture is not producing frames", "Restart Instant Clip. If it repeats, try another capture method or GPU."),
        Kind::Unknown => ("Capture error", "Start Instant Clip again. If it repeats, see the Shadowless log."),
    }
}

/// One control-feed line: `capture-health {json}`. Fields are fixed and already redacted.
pub fn event_json(health: &Health) -> String {
    serde_json::json!({
        "kind": health.kind.id(), "title": health.title, "action": health.action, "detail": health.detail,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use contracts::PermissionKind;

    fn kind(text: &str) -> Kind { classify(&BackendError::Transient(text.into())).kind }

    #[test]
    fn host_codes_and_backend_wording_map_to_stable_kinds() {
        assert_eq!(kind("gpu-unavailable: The selected capture GPU is unavailable."), Kind::GpuSelection);
        assert_eq!(kind("gpu-changed"), Kind::GpuSelection);
        assert_eq!(kind("capture-method-unavailable: Desktop Duplication"), Kind::CaptureMethod);
        assert_eq!(kind("capture-display-unavailable"), Kind::DisplayUnavailable);
        assert_eq!(kind("encoder-unavailable: obs_nvenc"), Kind::EncoderInit);
        assert_eq!(kind("replay-faulted: OBS capture is unhealthy."), Kind::FramesStalled);
        assert_eq!(kind("DXGI_ERROR_DEVICE_REMOVED"), Kind::DeviceLost);
        assert_eq!(kind("replay-start-failed: could not start"), Kind::CaptureInit);
        assert_eq!(kind("something nobody anticipated"), Kind::Unknown);
        assert_eq!(classify(&BackendError::EngineCrashed { code: -1 }).kind, Kind::RecorderExited);
        assert_eq!(classify(&BackendError::PermissionRequired(PermissionKind::ScreenCastPortal)).kind, Kind::PermissionDenied);
    }

    #[test]
    fn every_kind_has_text_and_details_never_carry_paths() {
        for k in [Kind::CaptureInit, Kind::EncoderInit, Kind::GpuSelection, Kind::CaptureMethod, Kind::DisplayUnavailable,
                  Kind::PermissionDenied, Kind::DeviceLost, Kind::RecorderExited, Kind::FramesStalled, Kind::Unknown] {
            let (title, action) = describe(k);
            assert!(!title.is_empty() && action.ends_with('.'), "{k:?}");
        }
        let health = classify(&BackendError::Transient(
            "replay-start-failed: cannot open /opt/zeta/Videos/clip.mp4 and C:\\Data\\Omega\\x.mp4 via \\\\server\\share and ~/secret".into()));
        assert!(!health.detail.contains("zeta") && !health.detail.contains("Omega") && !health.detail.contains("server") && !health.detail.contains("secret"));
        assert!(health.detail.contains("<path>"));
        let long = redact(&"word ".repeat(100));
        assert!(long.chars().count() <= 160 && long.ends_with("..."));
    }

    #[test]
    fn the_event_line_is_valid_json_with_fixed_fields() {
        let line = event_json(&classify(&BackendError::Transient("gpu-ambiguous".into())));
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["kind"], "gpu-selection");
        assert!(value["title"].is_string() && value["action"].is_string() && value["detail"].is_string());
        assert!(!line.contains('\n'));
    }
}
