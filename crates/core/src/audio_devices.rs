//! Audio device and application discovery through the recorder itself (`gpu-screen-recorder
//! --list-audio-devices` / `--list-application-audio`), so the ids offered to the user are
//! exactly the ones the recorder accepts for `-a`.
use crate::settings::escape;
use contracts::{AppAudioSupport, AudioEntry, AudioEntryKind, BackendError};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

static RECORDER: OnceLock<PathBuf> = OnceLock::new();

/// Remembers the recorder binary used for discovery (first caller wins).
pub fn set_recorder(binary: &Path) {
    let _ = RECORDER.set(binary.to_path_buf());
}

#[cfg(target_os = "linux")]
pub(crate) fn recorder() -> Option<&'static Path> {
    RECORDER.get().map(PathBuf::as_path)
}

pub(crate) fn probe(binary: &Path, flag: &str) -> Option<String> {
    const MAX_PROBE_BYTES: u64 = 128 * 1024;
    let mut child = Command::new(binary).arg(flag).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let out = child.stdout.take()?;
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut text = String::new();
        let result = out.take(MAX_PROBE_BYTES + 1).read_to_string(&mut text)
            .ok().filter(|&len| len as u64 <= MAX_PROBE_BYTES).map(|_| text);
        let _ = send.send(result);
    });
    // Bound both process exit and EOF (a descendant can inherit the pipe).
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                return receive.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())).ok().flatten()
            }
            Ok(Some(_)) => return None,
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

pub fn catalog(binary: &Path, applications: bool) -> Result<Vec<AudioEntry>, BackendError> {
    discover_catalog(binary, applications).map(|snapshot| snapshot.entries)
}

pub(crate) struct CatalogSnapshot {
    pub(crate) entries: Vec<AudioEntry>,
    #[cfg(target_os = "linux")]
    pub(crate) applications_known: bool,
}

pub(crate) fn discover_catalog(
    binary: &Path,
    applications: bool,
) -> Result<CatalogSnapshot, BackendError> {
    let devices = probe(binary, "--list-audio-devices")
        .ok_or_else(|| BackendError::Transient("the recorder could not list audio devices".into()))?;
    let mut entries = Vec::new();
    for (id, label) in devices.lines().filter_map(|line| line.split_once('|')) {
        if id.is_empty() {
            continue;
        }
        let kind = if id == "default_output" || id.ends_with(".monitor") {
            AudioEntryKind::Output
        } else {
            AudioEntryKind::Input
        };
        entries.push(AudioEntry {
            kind, id: id.into(), label: label.into(),
            is_default: matches!(id, "default_input" | "default_output"),
        });
    }
    let apps = applications.then(|| probe(binary, "--list-application-audio")).flatten();
    #[cfg(target_os = "linux")]
    let applications_known = !applications || apps.is_some();
    if let Some(apps) = apps {
        let mut seen = std::collections::BTreeSet::new();
        for name in apps.lines().map(str::trim).filter(|name| !name.is_empty()) {
            if seen.insert(name.to_ascii_lowercase()) {
                entries.push(AudioEntry {
                    kind: AudioEntryKind::Application, id: name.into(), label: name.into(),
                    is_default: false,
                });
            }
        }
    }
    Ok(CatalogSnapshot {
        entries,
        #[cfg(target_os = "linux")]
        applications_known,
    })
}

/// `--info` -> what the recorder says about application capture. Only an explicit answer decides: a recorder that
/// predates the line, or a probe that failed, is `Unconfirmed` (not "no").
pub fn supports_app_audio(binary: &Path) -> AppAudioSupport {
    parse_app_audio_support(probe(binary, "--info").as_deref())
}

pub(crate) fn parse_app_audio_support(info: Option<&str>) -> AppAudioSupport {
    let Some(info) = info else { return AppAudioSupport::Unconfirmed };
    match info.lines().find_map(|line| line.trim().strip_prefix("supports_app_audio|")) {
        Some("yes") => AppAudioSupport::Supported,
        Some("no") => AppAudioSupport::Unsupported,
        _ => AppAudioSupport::Unconfirmed,
    }
}

/// `devices` + `applications` reply tokens: `dev=<id>|<label>` and `app=<name>`, escaped.
pub fn reply() -> Result<String, String> {
    let binary = RECORDER.get().ok_or("no recorder available for device discovery")?;
    let devices = probe(binary, "--list-audio-devices").ok_or("the recorder could not list audio devices")?;
    // Application discovery is optional: older recorders do not have it.
    let apps = probe(binary, "--list-application-audio").unwrap_or_default();
    let mut reply = format_reply(&devices, &apps);
    let fallback = FALLBACK.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if !fallback.is_empty() {
        reply.push_str(&format!(" fallback={}", escape(&fallback)));
    }
    Ok(reply)
}

/// Ids the recorder currently accepts (`None` when discovery is unavailable).
pub fn available_ids() -> Option<Vec<String>> {
    let binary = RECORDER.get()?;
    let text = probe(binary, "--list-audio-devices")?;
    Some(text.lines().filter_map(|l| l.split_once('|').map(|(id, _)| id.to_owned())).collect())
}

/// Last time a stored device was replaced by the default because it was gone (shown by `audio-devices`).
static FALLBACK: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

pub fn note_fallback(message: &str) {
    eprintln!("Shadowless: {message}");
    *FALLBACK.lock().unwrap_or_else(|e| e.into_inner()) = message.to_owned();
}

pub(crate) fn format_reply(devices: &str, apps: &str) -> String {
    let mut out = String::from("audio-devices");
    for line in devices.lines() {
        if let Some((id, label)) = line.split_once('|') {
            if !id.is_empty() {
                out.push_str(&format!(" dev={}|{}", escape(id), escape(label)));
            }
        }
    }
    let mut seen: Vec<&str> = Vec::new();
    for name in apps.lines().map(str::trim).filter(|n| !n.is_empty()) {
        if !seen.contains(&name) {
            seen.push(name);
            out.push_str(&format!(" app={}", escape(name)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_audio_support_distinguishes_explicit_answers_from_missing_ones() {
        let parse = parse_app_audio_support;
        assert_eq!(parse(Some("section=system_info\nsupports_app_audio|yes\n")), AppAudioSupport::Supported);
        assert_eq!(parse(Some("section=system_info\nsupports_app_audio|no\n")), AppAudioSupport::Unsupported);
        // Recorder older than the line: `--info` works but says nothing about applications.
        assert_eq!(parse(Some("section=system_info\ndisplay_server|wayland\n")), AppAudioSupport::Unconfirmed);
        // Unknown value, empty output, failed probe: never read as "no".
        assert_eq!(parse(Some("supports_app_audio|maybe\n")), AppAudioSupport::Unconfirmed);
        assert_eq!(parse(Some("")), AppAudioSupport::Unconfirmed);
        assert_eq!(parse(None), AppAudioSupport::Unconfirmed);
        // Recorder without `--info` at all.
        assert_eq!(supports_app_audio(Path::new("/nonexistent/gsr")), AppAudioSupport::Unconfirmed);
    }

    #[test]
    fn formats_devices_and_deduplicated_apps() {
        let reply = format_reply(
            "default_output|Default output\nalsa_input.usb-X|My Mic [USB]\nbad line\n",
            "Zen\nDiscord\nZen\n\n",
        );
        assert_eq!(
            reply,
            "audio-devices dev=default_output|Default%20output dev=alsa_input.usb-X|My%20Mic%20%5BUSB%5D app=Zen app=Discord"
        );
    }

    #[test]
    fn missing_recorder_binary_is_an_error_not_a_hang() {
        assert!(probe(Path::new("/nonexistent/gsr"), "--list-audio-devices").is_none());
    }
}
