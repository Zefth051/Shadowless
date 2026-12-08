//! Audio device and application discovery through the recorder itself (`gpu-screen-recorder
//! --list-audio-devices` / `--list-application-audio`), so the ids offered to the user are
//! exactly the ones the recorder accepts for `-a`.
use crate::settings::escape;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

static RECORDER: OnceLock<PathBuf> = OnceLock::new();

/// Remembers the recorder binary used for discovery (first caller wins).
pub fn set_recorder(binary: &Path) {
    let _ = RECORDER.set(binary.to_path_buf());
}

fn run(binary: &Path, flag: &str) -> Option<String> {
    let mut child = Command::new(binary).arg(flag).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut out = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = std::io::Read::read_to_string(&mut out, &mut text);
        text
    });
    // A hung recorder must never stall Core's command loop.
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return reader.join().ok(),
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// `devices` + `applications` reply tokens: `dev=<id>|<label>` and `app=<name>`, escaped.
pub fn reply() -> Result<String, String> {
    let binary = RECORDER.get().ok_or("no recorder available for device discovery")?;
    let devices = run(binary, "--list-audio-devices").ok_or("the recorder could not list audio devices")?;
    // Application discovery is optional: older recorders do not have it.
    let apps = run(binary, "--list-application-audio").unwrap_or_default();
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
    let text = run(binary, "--list-audio-devices")?;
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
        assert!(run(Path::new("/nonexistent/gsr"), "--list-audio-devices").is_none());
    }
}
