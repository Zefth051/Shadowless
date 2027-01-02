//! User-visible settings owned by Core. UI clients read and change them over IPC.
use contracts::{AppIdentity, AudioPlan, AudioTrack, CaptureConfig, Resolution, TrackRole};
use std::io;
use std::path::{Path, PathBuf};

mod audio;
mod profile;
pub use profile::SettingsProfile;
pub(crate) use profile::Snapshot;
pub(crate) use audio::AUDIO_KEYS;

/// Only values the user (or a stored file) set explicitly are `Some`: an unset value never
/// overrides what Core was launched with.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Settings {
    /// Record the microphone on its own track (track 2) next to system audio (track 1).
    pub mic: Option<bool>,
    pub replay_secs: Option<u32>,
    /// Replay buffer storage backend: `disk` or `ram` (`None` = default `disk` on Linux).
    pub replay_storage: Option<String>,
    /// Video codec: `h264`, `hevc` or `av1` (applies when the recorder is launched).
    pub codec: Option<String>,
    /// Frames per second, 24..=240.
    pub fps: Option<u32>,
    pub capture_source: Option<String>,
    /// Windows render GPU identity (`pci:vvvv:dddd:ssssssss:<sha256>`); absent = Automatic.
    pub capture_gpu: Option<String>,
    /// Windows display capture method `dxgi` | `wgc`; absent = Automatic.
    pub capture_method: Option<String>,
    pub capture_overlays: Option<contracts::OverlayScene>,
    pub container: Option<String>,
    pub video_bitrate_kbps: Option<u32>,
    pub resolution: Option<Resolution>,
    pub native_resolution: bool,
    pub output_root: Option<PathBuf>,
    pub recovery_retention: Option<shadowless_media::recovery::Retention>,
    pub replay_on_launch: Option<bool>,
    /// Start Core in the background at login (Linux XDG autostart entry).
    pub autostart: Option<bool>,
    /// Discord Rich Presence while a known game is focused (off by default in the dev build).
    pub presence: Option<bool>,
    /// Recorder id of the output (system audio) device; `None` = system default (applies at launch).
    pub output_device: Option<String>,
    /// Recorder id of the microphone device; `None` = system default (applies at launch).
    pub input_device: Option<String>,
    /// Applications that each get their own audio track (after system and microphone).
    /// Each group is one output track; several apps in a group share it (`Game+Chat`).
    pub apps: Vec<Vec<String>>,
    /// With exactly one app track, the system track excludes that app (no duplicated audio). Applies at launch.
    pub isolate_apps: Option<bool>,
    pub audio: audio::AudioPreferences,
    /// File each saved clip into a subfolder named after the focused known game, or `Desktop` when none is focused (on by default).
    pub game_folders: Option<bool>,
    pub(crate) clip_while_recording: ClipWhileRecording,
    /// Stored triggers in `shortcuts::IDS` order; `None` = default.
    pub shortcuts: [Option<String>; crate::shortcuts::COUNT],
    /// Look and feel of indicator, notifications and the overlay (see [`LOOK_KEYS`]); only explicit choices.
    pub look: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ClipWhileRecording {
    #[default]
    Clip,
    Marker,
    ClipAndMarker,
}

impl ClipWhileRecording {
    fn wire(self) -> &'static str {
        match self {
            Self::Clip => "clip",
            Self::Marker => "marker",
            Self::ClipAndMarker => "clip+marker",
        }
    }
}

/// Appearance settings with their accepted values (`None` = free numeric range checked in `look_value`).
pub const LOOK_KEYS: [&str; 14] = [
    "indicator", "indicator_pos", "notify_style", "notify_size", "notify_pos", "notify_ms", "sound", "icon", "size_limit_mb",
    // Peripheral input overlay (all off by default: layout "none" means no input is read at all).
    "input_layout", "input_sidecar", "input_corner", "input_scale", "input_opacity",
];

fn look_value(key: &str, value: &str) -> Result<String, String> {
    let pick = |allowed: &[&str]| allowed.contains(&value).then(|| value.to_owned()).ok_or_else(|| format!("{key} must be one of {}", allowed.join(", ")));
    let corners = ["top-left", "top-right", "bottom-left", "bottom-right"];
    match key {
        "indicator" | "sound" => parse_flag(value).map(|on| if on { "on" } else { "off" }.to_owned()),
        "indicator_pos" | "notify_pos" => pick(&corners),
        "notify_style" => pick(&["tile", "ring", "rail", "glass"]),
        "notify_size" => pick(&["compact", "large"]),
        "icon" => pick(&["mint", "violet", "blue", "amber", "rose"]),
        "input_layout" => (value == "none" || shadowless_input::BUILTIN_LAYOUT_IDS.contains(&value)).then(|| value.to_owned())
            .ok_or_else(|| format!("input_layout must be none or one of {}", shadowless_input::BUILTIN_LAYOUT_IDS.join(", "))),
        "input_sidecar" => parse_flag(value).map(|on| if on { "on" } else { "off" }.to_owned()),
        "input_corner" => pick(&corners),
        "input_scale" => value.parse::<u32>().ok().filter(|v| (50..=200).contains(v)).map(|v| v.to_string()).ok_or_else(|| "input_scale must be 50..=200".into()),
        "input_opacity" => value.parse::<u32>().ok().filter(|v| (20..=100).contains(v)).map(|v| v.to_string()).ok_or_else(|| "input_opacity must be 20..=100".into()),
        "notify_ms" => value.parse::<u32>().ok().filter(|v| (1000..=15000).contains(v)).map(|v| v.to_string()).ok_or_else(|| "notify_ms must be 1000..=15000".into()),
        // Stored for the original option; the GSR replay buffer is time-based and cannot enforce it.
        "size_limit_mb" => value.parse::<u32>().ok().filter(|v| *v <= 100_000).map(|v| v.to_string()).ok_or_else(|| "size_limit_mb must be 0..=100000".into()),
        _ => Err(format!("unknown setting {key}")),
    }
}

/// `auto` or a stable adapter identity as built by the Windows engine host. Strict shape: a stored value that does not
/// match can never select a device by accident.
pub(crate) fn parse_gpu(value: &str) -> Result<Option<String>, String> {
    if value == "auto" { return Ok(None); }
    let ok = value.strip_prefix("pci:").is_some_and(|rest| {
        let parts: Vec<&str> = rest.split(':').collect();
        let hex = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        parts.len() == 4 && hex(parts[0], 4) && hex(parts[1], 4) && hex(parts[2], 8) && hex(parts[3], 64)
    });
    if ok { Ok(Some(value.to_owned())) } else { Err("capture_gpu must be auto or an advertised adapter identity".into()) }
}

pub(crate) const CAPTURE_KEYS: [&str; 13] = [
    "capture_gpu", "capture_method", "capture_source", "codec", "container", "fps", "video_bitrate_kbps", "resolution",
    "replay_secs", "replay_storage", "replay_on_launch", "output_root", "size_limit_mb",
];

pub(crate) const MAX_ROOT_BYTES: usize = 1024;

fn parse_source(value: &str) -> Result<Option<String>, String> {
    let source = crate::library::decode_token(value).ok_or("invalid capture source encoding")?;
    let valid = match source.split_once(':') {
        Some(("monitor", id)) => !id.is_empty() && id.len() <= 128
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')),
        Some(("window", id)) => id.strip_prefix("0x")
            .is_some_and(|hex| !hex.is_empty() && hex.len() <= 8 && u32::from_str_radix(hex, 16).is_ok_and(|id| id > 0)),
        _ => matches!(source.as_str(), "auto" | "portal" | "focused" | "desktop" | "game"),
    };
    if !valid {
        return Err("invalid capture source".into());
    }
    Ok((source != "auto").then_some(source))
}

fn parse_root(value: &str) -> Result<Option<PathBuf>, String> {
    if value == "default" {
        return Ok(None);
    }
    let value = crate::library::decode_token(value).ok_or("invalid output root encoding")?;
    if value.chars().any(char::is_control) || escape(&value).len() > MAX_ROOT_BYTES {
        return Err("invalid or too long output root".into());
    }
    let path: PathBuf = Path::new(&value).components().collect();
    if !path.is_absolute() {
        return Err("output_root must be an absolute path".into());
    }
    Ok(Some(path))
}

/// What the capture uses while nothing is stored (Windows: `native_win`).
pub const DEFAULT_REPLAY_SECS: u32 = if cfg!(windows) { 120 } else { 30 };
pub const DEFAULT_FPS: u32 = if cfg!(windows) { 60 } else { 30 };

impl Settings {
    pub fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
        match key {
            "capture_overlays" => {
                let json = crate::library::decode_token(value).ok_or("Invalid overlay encoding.")?;
                self.capture_overlays = Some(parse_overlays(&json)?);
            }
            "mic" => self.mic = Some(parse_flag(value)?),
            "replay_secs" => {
                self.replay_secs = Some(
                    value
                        .parse::<u32>()
                        .ok()
                        .filter(|v| (5..=900).contains(v))
                        .ok_or("replay_secs must be 5..=900")?,
                );
            }
            "replay_storage" => {
                if !matches!(value, "disk" | "ram") {
                    return Err("replay_storage must be disk or ram".into());
                }
                self.replay_storage = Some(value.to_owned());
            }
            k if crate::shortcuts::KEYS.contains(&k) => {
                let slot = crate::shortcuts::KEYS.iter().position(|n| *n == k).unwrap();
                let value = crate::library::unescape(value).ok_or("bad shortcut")?;
                let trigger = crate::shortcuts::validate(&value)?;
                let candidate = trigger.as_deref().or_else(|| {
                    (slot != crate::shortcuts::MARKER_SLOT).then_some(crate::shortcuts::DEFAULTS[slot])
                });
                if let Some(t) = candidate {
                    if let Some(other) = crate::shortcuts::conflict(&self.shortcuts, slot, t) {
                        return Err(format!("{t} is already used by {}", crate::shortcuts::IDS[other]));
                    }
                }
                self.shortcuts[slot] = trigger;
            }
            "output_device" => {
                self.output_device = device(value)?;
                self.audio.output_default = self.output_device.is_none();
            }
            "input_device" => {
                self.input_device = device(value)?;
                self.audio.input_default = self.input_device.is_none();
            }
            "app_audio" => self.apps = apps(value)?,
            "isolate_apps" => self.isolate_apps = Some(parse_flag(value)?),
            "clip_while_recording" => self.clip_while_recording = match value {
                "clip" => ClipWhileRecording::Clip,
                "marker" => ClipWhileRecording::Marker,
                "clip+marker" => ClipWhileRecording::ClipAndMarker,
                _ => return Err("clip_while_recording must be clip, marker or clip+marker".into()),
            },
            "game_folders" => self.game_folders = Some(parse_flag(value)?),
            "presence" => self.presence = Some(parse_flag(value)?),
            "autostart" => self.autostart = Some(parse_flag(value)?),
            k if LOOK_KEYS.contains(&k) => {
                let v = look_value(k, value)?;
                self.look.insert(k.to_owned(), v);
            }
            "codec" => {
                if !["h264", "hevc", "av1"].contains(&value) {
                    return Err("codec must be h264, hevc or av1".into());
                }
                self.codec = Some(value.into());
            }
            "capture_source" => self.capture_source = parse_source(value)?,
            "capture_gpu" => self.capture_gpu = parse_gpu(&crate::library::decode_token(value).ok_or("bad capture_gpu")?)?,
            "capture_method" => {
                self.capture_method = match value {
                    "auto" => None,
                    "dxgi" | "wgc" => Some(value.to_owned()),
                    _ => return Err("capture_method must be auto, dxgi or wgc".into()),
                };
            }
            "container" if matches!(value, "mp4" | "mkv") => self.container = Some(value.into()),
            "container" => return Err("container must be mp4 or mkv".into()),
            "video_bitrate_kbps" => {
                self.video_bitrate_kbps = Some(value.parse::<u32>().ok()
                    .filter(|v| *v <= 100_000).ok_or("video_bitrate_kbps must be 0..=100000")?);
            }
            "resolution" => {
                let resolution = if value == "source" {
                    None
                } else {
                    Some(Resolution::parse(value).filter(|size| {
                        [size.width, size.height].iter().all(|v| (2..=8192).contains(v) && v % 2 == 0)
                    }).ok_or("resolution must be source or even WIDTHxHEIGHT (2..=8192)")?)
                };
                self.resolution = resolution;
                self.native_resolution = resolution.is_none();
            }
            "replay_on_launch" => self.replay_on_launch = Some(parse_flag(value)?),
            "output_root" => self.output_root = parse_root(value)?,
            "recovery_retention" => self.recovery_retention = Some(value.parse()?),
            "fps" => {
                self.fps = Some(
                    value.parse::<u32>().ok().filter(|v| (24..=240).contains(v)).ok_or("fps must be 24..=240")?,
                );
            }
            _ => {
                if !self.audio.set(key, value)? {
                    return Err(format!("unknown setting {key}"));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn requested_capture(&self) -> CaptureConfig {
        CaptureConfig {
            audio: None,
            overlays: self.capture_overlays.clone(),
            codec: self.codec.clone(),
            fps: self.fps,
            replay_secs: self.replay_secs,
            replay_storage: self.replay_storage.clone(),
            size_limit_mb: self.look.get("size_limit_mb").and_then(|v| v.parse().ok()),
            source: self.capture_source.clone(),
            gpu: self.capture_gpu.clone(),
            capture_method: self.capture_method.clone(),
            container: self.container.clone(),
            video_bitrate_kbps: self.video_bitrate_kbps,
            resolution: self.resolution,
            native_resolution: self.native_resolution,
            output_root: self.output_root.clone(),
        }
    }

    pub(crate) fn capture_line(&self) -> String {
        self.fields()
            .split_ascii_whitespace()
            .filter(|field| field.split_once('=').is_some_and(|(key, _)| CAPTURE_KEYS.contains(&key)))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn capture_fields(&self) -> Vec<String> {
        let mut fields = Vec::new();
        if let Some(source) = &self.capture_source {
            fields.push(format!("capture_source={}", escape(source)));
        }
        if let Some(gpu) = &self.capture_gpu {
            fields.push(format!("capture_gpu={}", escape(gpu)));
        }
        if let Some(method) = &self.capture_method {
            fields.push(format!("capture_method={method}"));
        }
        if let Some(container) = &self.container {
            fields.push(format!("container={container}"));
        }
        if let Some(bitrate) = self.video_bitrate_kbps {
            fields.push(format!("video_bitrate_kbps={bitrate}"));
        }
        if let Some(size) = self.resolution {
            fields.push(format!("resolution={size}"));
        } else if self.native_resolution {
            fields.push("resolution=source".into());
        }
        if let Some(storage) = &self.replay_storage {
            fields.push(format!("replay_storage={storage}"));
        }
        if let Some(on) = self.replay_on_launch {
            fields.push(format!("replay_on_launch={}", if on { "on" } else { "off" }));
        }
        if let Some(root) = &self.output_root {
            fields.push(format!("output_root={}", escape(&root.to_string_lossy())));
        }
        fields
    }

    /// The plan the user asked for, or `None` when the microphone choice was never made.
    pub fn audio_plan(&self) -> Option<AudioPlan> {
        if self.mic.is_none() && self.apps.is_empty() {
            return None;
        }
        if self.mic != Some(true) && self.apps.is_empty() {
            return Some(AudioPlan::Mixed);
        }
        let track = |n: usize, role| AudioTrack { number: u8::try_from(n).unwrap().try_into().unwrap(), role };
        let mut tracks = vec![track(1, TrackRole::System)];
        if self.mic == Some(true) {
            tracks.push(track(2, TrackRole::Microphone));
        }
        for group in &self.apps {
            let number = tracks.iter().map(|t| usize::from(t.number.get())).max().unwrap_or(0) + 1;
            for app in group {
                tracks.push(track(number, TrackRole::Application(AppIdentity(app.clone()))));
            }
        }
        Some(AudioPlan::Tracks(tracks))
    }

    pub fn replay_secs_or_default(&self) -> u32 {
        self.replay_secs.unwrap_or(DEFAULT_REPLAY_SECS)
    }

    fn fields(&self) -> String {
        let mut out = Vec::new();
        if let Some(scene) = &self.capture_overlays {
            out.push(format!("capture_overlays={}", escape(&serde_json::to_string(scene).unwrap())));
        }
        if let Some(mic) = self.mic {
            out.push(format!("mic={}", if mic { "on" } else { "off" }));
        }
        if let Some(secs) = self.replay_secs {
            out.push(format!("replay_secs={secs}"));
        }
        if let Some(codec) = &self.codec {
            out.push(format!("codec={codec}"));
        }
        if let Some(fps) = self.fps {
            out.push(format!("fps={fps}"));
        }
        for (key, value) in crate::shortcuts::KEYS.iter().zip(&self.shortcuts) {
            if let Some(v) = value {
                out.push(format!("{key}={}", escape(v)));
            }
        }
        if let Some(d) = &self.output_device {
            out.push(format!("output_device={}", escape(d)));
        }
        if let Some(d) = &self.input_device {
            out.push(format!("input_device={}", escape(d)));
        }
        if let Some(i) = self.isolate_apps {
            out.push(format!("isolate_apps={}", if i { "on" } else { "off" }));
        }
        if !self.apps.is_empty() {
            out.push(format!("app_audio={}", format_groups(&self.apps)));
        }
        if self.clip_while_recording != ClipWhileRecording::Clip {
            out.push(format!("clip_while_recording={}", self.clip_while_recording.wire()));
        }
        if let Some(g) = self.game_folders {
            out.push(format!("game_folders={}", if g { "on" } else { "off" }));
        }
        if let Some(p) = self.presence {
            out.push(format!("presence={}", if p { "on" } else { "off" }));
        }
        if let Some(a) = self.autostart {
            out.push(format!("autostart={}", if a { "on" } else { "off" }));
        }
        for (k, v) in &self.look {
            out.push(format!("{k}={v}"));
        }
        if let Some(retention) = self.recovery_retention {
            out.push(format!("recovery_retention={}", retention.as_str()));
        }
        out.extend(self.capture_fields());
        out.extend(self.audio.fields());
        out.join(" ")
    }

    /// Effective values as one whitespace-delimited `key=value` line (IPC reply).
    pub fn line(&self) -> String {
        let mut line = format!(
            "mic={} replay_secs={} codec={} fps={} autostart={} presence={}",
            if self.mic.unwrap_or(!contracts::ADVANCED_APP_AUDIO) { "on" } else { "off" },
            self.replay_secs_or_default(),
            self.codec.as_deref().unwrap_or("h264"),
            self.fps.unwrap_or(DEFAULT_FPS),
            if self.autostart.unwrap_or(false) { "on" } else { "off" },
            if self.presence.unwrap_or(false) { "on" } else { "off" }
        );
        line.push_str(&format!(" clip_while_recording={}", self.clip_while_recording.wire()));
        line.push_str(&format!(" recovery_retention={}", self.recovery_retention.unwrap_or_default().as_str()));
        // Audio choices appear only when stored: absent means "system default" / "none".
        for (key, value) in crate::shortcuts::KEYS.iter().zip(&self.shortcuts) {
            if let Some(v) = value {
                line.push_str(&format!(" {key}={}", escape(v)));
            }
        }
        if let Some(d) = &self.output_device {
            line.push_str(&format!(" output_device={}", escape(d)));
        }
        if let Some(d) = &self.input_device {
            line.push_str(&format!(" input_device={}", escape(d)));
        }
        if let Some(i) = self.isolate_apps {
            line.push_str(&format!(" isolate_apps={}", if i { "on" } else { "off" }));
        }
        if !self.apps.is_empty() {
            line.push_str(&format!(" app_audio={}", format_groups(&self.apps)));
        }
        if let Some(g) = self.game_folders {
            line.push_str(&format!(" game_folders={}", if g { "on" } else { "off" }));
        }
        for (k, v) in &self.look {
            line.push_str(&format!(" {k}={v}"));
        }
        for field in self.capture_fields().into_iter().chain(self.audio.fields()) {
            line.push(' ');
            line.push_str(&field);
        }
        line
    }

    fn parse(text: &str) -> Self {
        let mut settings = Self::default();
        let mut shortcuts = Vec::new();
        for field in text.split_ascii_whitespace() {
            if let Some((k, v)) = field.split_once('=') {
                if let Some(slot) = crate::shortcuts::KEYS.iter().position(|n| *n == k) {
                    shortcuts.push((slot, v));
                } else {
                    let _ = settings.set(k, v); // invalid or unknown stored values are ignored
                }
            }
        }
        // Validate shortcut conflicts against the final set of stored shortcuts so swapped or
        // shifted custom bindings (e.g. shortcut_save=Alt+F10, shortcut_capture=F8) do not
        // falsely conflict with another slot's unloaded default.
        let mut candidate = settings.shortcuts.clone();
        let mut staged = Vec::new();
        for (slot, value) in shortcuts {
            if let Some(unescaped) = crate::library::unescape(value) {
                if let Ok(trigger) = crate::shortcuts::validate(&unescaped) {
                    candidate[slot] = trigger.clone();
                    staged.push((slot, trigger));
                }
            }
        }
        for (slot, trigger) in staged {
            let effective = trigger.as_deref().or_else(|| {
                (slot != crate::shortcuts::MARKER_SLOT).then_some(crate::shortcuts::DEFAULTS[slot])
            });
            if effective.is_some_and(|t| crate::shortcuts::conflict(&candidate, slot, t).is_some()) {
                candidate[slot] = None;
            }
        }
        settings.shortcuts = candidate;
        settings
    }

    #[cfg(any(target_os = "linux", windows))]
    pub(crate) fn apply_migration_fields(&mut self, fields: &[(String, String)]) -> Result<(), (String, String)> {
        let mut candidate = self.shortcuts.clone();
        let mut staged = Vec::new();
        for (key, value) in fields {
            if let Some(slot) = crate::shortcuts::KEYS.iter().position(|n| *n == key.as_str()) {
                let unescaped = crate::library::unescape(value).ok_or_else(|| (key.clone(), "bad shortcut".into()))?;
                let trigger = crate::shortcuts::validate(&unescaped).map_err(|e| (key.clone(), e))?;
                candidate[slot] = trigger.clone();
                staged.push((slot, key.clone(), trigger));
            } else {
                self.set(key, value).map_err(|e| (key.clone(), e))?;
            }
        }
        for (slot, key, trigger) in staged {
            let effective = trigger.as_deref().or_else(|| {
                (slot != crate::shortcuts::MARKER_SLOT).then_some(crate::shortcuts::DEFAULTS[slot])
            });
            if let Some(t) = effective {
                if let Some(other) = crate::shortcuts::conflict(&candidate, slot, t) {
                    return Err((key, format!("{t} is already used by {}", crate::shortcuts::IDS[other])));
                }
            }
        }
        self.shortcuts = candidate;
        Ok(())
    }

    #[cfg(any(target_os = "linux", windows))]
    pub(crate) fn parse_migration_input(text: &str) -> io::Result<Self> {
        if !text.trim().is_empty() && !text.ends_with('\n') {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "incomplete Core settings file"));
        }
        let mut settings = Self::default();
        let mut seen = std::collections::HashSet::new();
        let mut fields = Vec::new();
        for field in text.split_ascii_whitespace() {
            let (key, value) = field.split_once('=').ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "incomplete Core settings field")
            })?;
            if !seen.insert(key) {
                return Err(io::Error::new(io::ErrorKind::InvalidData, format!("duplicate Core setting {key}")));
            }
            fields.push((key.to_owned(), value.to_owned()));
        }
        settings.apply_migration_fields(&fields).map_err(|(key, error)| {
            io::Error::new(io::ErrorKind::InvalidData, format!("invalid Core setting {key}: {error}"))
        })?;
        Ok(settings)
    }

    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path).map(|t| Self::parse(&t)).unwrap_or_default()
    }

    pub fn lock_profile(path: &Path) -> io::Result<SettingsProfile> {
        SettingsProfile::lock(path)
    }

    /// Prepare an atomic replace without touching the current preferences.
    pub(crate) fn stage(&self, path: &Path) -> io::Result<StagedSettings> {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let previous = Snapshot::read(path)?;
        if let Some(file) = &previous {
            file.require_single_link()?;
        }
        let tmp = path.with_extension(format!("tmp{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&tmp)?;
        // Size + mtime cannot tell a same-length rewrite inside one timestamp tick (Windows: ~15 ms) from no
        // change, so commit also compares the bytes. Settings files are small.
        let previous_bytes = match &previous {
            Some(snapshot) => {
                use std::io::{Read, Seek, SeekFrom};
                let mut handle = &snapshot.file;
                let mut bytes = Vec::new();
                handle.seek(SeekFrom::Start(0))?;
                handle.read_to_end(&mut bytes)?;
                handle.seek(SeekFrom::Start(0))?;
                Some(bytes)
            }
            None => None,
        };
        let staged = StagedSettings { tmp, path: path.to_owned(), previous, previous_bytes };
        let result = writeln!(file, "{}", self.fields()).and_then(|()| file.sync_all());
        drop(file);
        result?;
        Ok(staged)
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        self.stage(path)?.commit()
    }

    /// Core loads tolerantly and its next save rewrites only the fields it understood. Before that can
    /// happen, keep a private, never-overwritten copy of a file that does not parse strictly.
    #[cfg(any(target_os = "linux", windows))]
    pub(crate) fn preserve_if_damaged(path: &Path) -> io::Result<Option<PathBuf>> {
        let text = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let valid = std::str::from_utf8(&text).is_ok_and(|text| Self::parse_migration_input(text).is_ok());
        if valid {
            return Ok(None);
        }
        for n in 0..100 {
            let copy = path.with_extension(if n == 0 { "damaged".to_owned() } else { format!("damaged{n}") });
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            match options.open(&copy) {
                Ok(mut file) => {
                    use std::io::Write;
                    file.write_all(&text)?;
                    file.sync_all()?;
                    return Ok(Some(copy));
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    if std::fs::read(&copy).is_ok_and(|kept| kept == text) {
                        return Ok(Some(copy)); // already preserved by an earlier start
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::other("too many preserved copies of damaged settings"))
    }
}

pub(crate) fn parse_overlays(json: &str) -> Result<contracts::OverlayScene, String> {
    const OVERHEAD: usize = "capture-overlays set \n".len();
    if json.len() >= contracts::OVERLAY_FRAME_LIMIT - OVERHEAD {
        return Err("Capture overlay scene is too large.".into());
    }
    let mut scene: contracts::OverlayScene = serde_json::from_str(json)
        .map_err(|_| "Invalid capture overlay scene.")?;
    scene.normalize()?;
    if serde_json::to_string(&scene).unwrap().len() >= contracts::OVERLAY_FRAME_LIMIT - OVERHEAD {
        return Err("Capture overlay scene is too large.".into());
    }
    Ok(scene)
}

pub(crate) struct StagedSettings {
    tmp: PathBuf,
    path: PathBuf,
    previous: Option<Snapshot>,
    previous_bytes: Option<Vec<u8>>,
}

impl StagedSettings {
    pub(crate) fn commit(self) -> io::Result<()> {
        Snapshot::verify(self.previous.as_ref(), &self.path)?;
        if let Some(bytes) = &self.previous_bytes {
            if std::fs::read(&self.path)? != *bytes {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "file changed while preparing a settings update"));
            }
        }
        std::fs::rename(&self.tmp, &self.path)
    }
}

impl Drop for StagedSettings {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.tmp);
    }
}

/// Settings travel as whitespace-delimited tokens: everything outside a safe set is `%XX`.
pub fn escape(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"._-:@".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// An escaped device id; empty or `default` selects the system default.
fn device(value: &str) -> Result<Option<String>, String> {
    let id = crate::library::decode_token(value).ok_or("bad device id")?;
    if id.is_empty() || id == "default" || id == "default_output" || id == "default_input" {
        return Ok(None);
    }
    if id.chars().any(|c| c.is_control() || c == '|') || id.len() > 256 {
        return Err("invalid device id".into());
    }
    Ok(Some(id))
}

fn format_groups(groups: &[Vec<String>]) -> String {
    groups.iter().map(|g| g.iter().map(|a| escape(a)).collect::<Vec<_>>().join("+")).collect::<Vec<_>>().join(",")
}

/// Track groups: `,` separates tracks, `+` joins apps on one track, names are `%XX` escaped;
/// `-` clears. An app appears once overall (the same audio never lands on two tracks).
fn apps(value: &str) -> Result<Vec<Vec<String>>, String> {
    let mut out: Vec<Vec<String>> = Vec::new();
    if value == "-" {
        return Ok(out); // explicit clear (an empty value cannot travel through `set`)
    }
    for part in value.split(',').filter(|p| !p.is_empty()) {
        let mut group: Vec<String> = Vec::new();
        for name in part.split('+').filter(|n| !n.is_empty()) {
            let name = crate::library::unescape(name).ok_or("bad application name")?;
            if name.is_empty() || name.chars().any(|c| c.is_control() || c == '|') || name.len() > 128 {
                return Err("invalid application name".into());
            }
            if out.iter().flatten().chain(group.iter()).any(|n| n.eq_ignore_ascii_case(&name)) {
                continue;
            }
            group.push(name);
        }
        if !group.is_empty() {
            out.push(group);
        }
    }
    if out.len() > 4 || out.iter().map(Vec::len).sum::<usize>() > 12 {
        return Err("at most 4 application tracks and 12 applications".into());
    }
    Ok(out)
}

fn parse_flag(value: &str) -> Result<bool, String> {
    match value {
        "on" | "true" => Ok(true),
        "off" | "false" => Ok(false),
        _ => Err("expected on or off".into()),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn capture_overlay_settings_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("core-settings");
        let media = dir.path().join("A & B.gif");
        let scene = serde_json::json!({
            "version": 1, "enabled": true, "layers": [{
                "id": "animation", "path": media, "enabled": false,
                "x": 0.125, "y": 0.5, "width": 0.25, "height": 0.3, "opacity": 80
            }]
        });
        let mut settings = super::Settings::default();
        settings.set("capture_overlays", &super::escape(&scene.to_string())).unwrap();
        settings.save(&path).unwrap();
        let loaded = super::Settings::load(&path);
        assert_eq!(loaded, settings);
        assert_eq!(serde_json::to_value(loaded.requested_capture().overlays).unwrap(), scene);
        assert!(!loaded.line().contains("capture_overlays"));
    }
    #[test]
    fn windows_gpu_and_method_validate_strictly_persist_and_reset_to_auto() {
        let id = format!("pci:8086:1234:abcd8086:{}", "0123456789abcdef".repeat(4));
        let mut s = super::Settings::default();
        s.set("capture_gpu", &super::escape(&id)).unwrap();
        s.set("capture_method", "wgc").unwrap();
        // A saved file restores both exactly (identity text survives the escaping), and the capture line carries them.
        let again = super::Settings::parse(&s.fields());
        assert_eq!((again.capture_gpu.as_deref(), again.capture_method.as_deref()), (Some(id.as_str()), Some("wgc")));
        let requested = again.requested_capture();
        assert_eq!((requested.gpu.as_deref(), requested.capture_method.as_deref()), (Some(id.as_str()), Some("wgc")));
        assert!(again.capture_line().contains("capture_gpu=") && again.capture_line().contains("capture_method=wgc"));
        // Anything that is not a full identity is rejected, never matched loosely: indexes, vendor ids, truncated or upper-case hashes.
        for bad in ["0", "1", "nvidia", "pci:8086:1234", &id[..id.len() - 1], &id.to_uppercase(), &format!("{id}0"), "pci:8086:1234:abcd8086:xyz"] {
            assert!(s.clone().set("capture_gpu", &super::escape(bad)).is_err(), "{bad}");
        }
        assert!(s.clone().set("capture_method", "gdi").is_err());
        s.set("capture_gpu", "auto").unwrap();
        s.set("capture_method", "auto").unwrap();
        assert!(s.capture_gpu.is_none() && s.capture_method.is_none() && !s.fields().contains("capture_gpu"));
    }

    #[test]
    fn input_overlay_settings_default_off_validate_and_round_trip() {
        let mut s = super::Settings::default();
        assert!(!s.fields().contains("input_"));
        for (k, v) in [("input_layout", "qwerty"), ("input_sidecar", "on"), ("input_corner", "top-right"), ("input_scale", "150"), ("input_opacity", "40")] {
            s.set(k, v).unwrap();
        }
        for (k, v) in [("input_layout", "../x"), ("input_layout", "dvorak"), ("input_scale", "49"), ("input_scale", "201"), ("input_opacity", "19"), ("input_corner", "middle"), ("input_sidecar", "maybe")] {
            assert!(s.set(k, v).is_err(), "{k}={v}");
        }
        assert_eq!(super::Settings::parse(&s.fields()), s);
        assert!(s.line().contains("input_layout=qwerty"));
    }

    #[test]
    fn look_settings_validate_and_round_trip() {
        let mut s = super::Settings::default();
        for (k, v) in [("notify_style", "tile"), ("notify_ms", "3200"), ("icon", "rose"), ("indicator", "off"), ("replay_secs", "900")] {
            s.set(k, v).unwrap();
        }
        for (k, v) in [("notify_style", "neon"), ("notify_ms", "10"), ("icon", "teal"), ("replay_secs", "901"), ("indicator_pos", "middle")] {
            assert!(s.set(k, v).is_err(), "{k}={v}");
        }
        let again = super::Settings::parse(&s.fields());
        assert_eq!(again, s);
        // Test builds of 0.1.1 stored this removed setting: it is ignored, and the others are kept.
        assert_eq!(super::Settings::parse(&format!("hide_overlay=on {}", s.fields())), s);
        assert!(s.line().contains("notify_style=tile") && s.line().contains("replay_secs=900"));
    }

    use super::*;

    #[test]
    fn validates_and_round_trips() {
        let mut s = Settings::default();
        assert!(s.set("mic", "maybe").is_err());
        assert!(s.set("replay_secs", "4").is_err());
        assert!(s.set("nope", "1").is_err());
        s.set("mic", "on").unwrap();
        s.set("replay_secs", "90").unwrap();
        assert!(s.set("codec", "vp9").is_err() && s.set("fps", "500").is_err());
        s.set("codec", "hevc").unwrap();
        s.set("fps", "60").unwrap();
        let dir = tempfile_dir();
        let file = dir.join("settings");
        s.save(&file).unwrap();
        assert_eq!(Settings::load(&file), s);
        assert!(matches!(s.audio_plan(), Some(AudioPlan::Tracks(t)) if t.len() == 2));
        // A file that only sets the length never decides the audio plan.
        let mut only = Settings::default();
        only.set("replay_secs", "60").unwrap();
        only.save(&file).unwrap();
        assert_eq!(Settings::load(&file).audio_plan(), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn devices_and_apps_validate_round_trip_and_build_tracks() {
        let mut s = Settings::default();
        s.set("output_device", "alsa_output.x%7Cy").unwrap_err();
        s.set("output_device", "sink.hdmi").unwrap();
        s.set("input_device", "default_input").unwrap();
        assert_eq!(s.input_device, None);
        s.set("app_audio", "Zen+Discord,My%20Game,zen").unwrap();
        assert_eq!(s.apps, [vec!["Zen", "Discord"], vec!["My Game"]]);
        assert!(s.set("app_audio", "a,b,c,d,e").is_err());
        let dir = tempfile_dir();
        let file = dir.join("settings2");
        s.save(&file).unwrap();
        assert_eq!(Settings::load(&file), s);
        // Applications alone decide the plan: system, then one track per app.
        let Some(AudioPlan::Tracks(t)) = s.audio_plan() else { panic!("tracks") };
        assert_eq!(t.len(), 4, "system + Zen + Discord (same track) + My Game");
        assert_eq!((t[1].number.get(), t[2].number.get(), t[3].number.get()), (2, 2, 3));
        assert_eq!(t[3].role, TrackRole::Application(AppIdentity("My Game".into())));
        s.set("app_audio", "").unwrap();
        assert_eq!(s.audio_plan(), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn shortcut_settings_validate_conflict_persist_and_reset() {
        let mut s = Settings::default();
        assert!(s.set("shortcut_save", "Ctrl%2BShift%2BF9").is_ok());
        // Alt+X is the overlay default: a second action may not take it.
        assert!(s.set("shortcut_pause", "alt%2Bx").unwrap_err().contains("already used"));
        assert!(s.set("shortcut_pause", "X").is_err());
        assert!(s.set("shortcut_pause", "Alt%2BF8").is_ok());
        let dir = tempfile_dir();
        let file = dir.join("settings3");
        s.save(&file).unwrap();
        let loaded = Settings::load(&file);
        assert_eq!(loaded.shortcuts, s.shortcuts);
        assert!(loaded.line().contains("shortcut_save=Ctrl%2BShift%2BF9"));
        s.set("shortcut_save", "default").unwrap();
        assert_eq!(s.shortcuts[1], None);
        s.set("shortcut_overlay", "F8").unwrap();
        s.set("shortcut_save", "Alt%2BX").unwrap();
        assert!(s.set("shortcut_overlay", "default").unwrap_err().contains("already used"));
        assert_eq!(s.shortcuts[0].as_deref(), Some("F8"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn tempfile_dir() -> std::path::PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("sl-settings-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }
}

#[cfg(test)]
mod profile_regression_tests {
    use super::*;

    #[test]
    fn settings_profile_rejects_a_second_writer_until_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("core-settings");
        let first = Settings::lock_profile(&path).unwrap();
        assert!(matches!(Settings::lock_profile(&path), Err(error) if error.kind() == io::ErrorKind::AddrInUse));
        drop(first);
        assert!(Settings::lock_profile(&path).is_ok());
    }

    #[test]
    fn settings_stage_preserves_an_intervening_edit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("core-settings");
        std::fs::write(&path, b"before").unwrap();
        let staged = Settings::default().stage(&path).unwrap();
        std::fs::write(&path, b"edited").unwrap();
        assert!(staged.commit().is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"edited");
    }

    #[test]
    fn settings_writer_rejects_hard_linked_destination() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("original");
        let settings = dir.path().join("core-settings");
        std::fs::write(&source, b"original data").unwrap();
        std::fs::hard_link(&source, &settings).unwrap();
        assert!(Settings::default().save(&settings).is_err());
        assert_eq!(std::fs::read(&settings).unwrap(), b"original data");
    }
}

#[cfg(all(test, any(target_os = "linux", windows)))]
mod damaged_settings_tests {
    use super::*;

    #[test]
    fn a_damaged_settings_file_is_copied_aside_before_core_can_rewrite_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("core-settings");
        std::fs::write(&path, b"capture.fps=60 garbage").unwrap();
        let kept = Settings::preserve_if_damaged(&path).unwrap().expect("damaged file preserved");
        assert_eq!(std::fs::read(&kept).unwrap(), b"capture.fps=60 garbage");
        // A second damaged load never overwrites the first copy.
        std::fs::write(&path, b"other garbage").unwrap();
        let second = Settings::preserve_if_damaged(&path).unwrap().unwrap();
        assert_ne!(second, kept);
        assert_eq!(std::fs::read(&kept).unwrap(), b"capture.fps=60 garbage");
        // A restart with the same damaged bytes reuses the existing copy instead of adding one.
        assert_eq!(Settings::preserve_if_damaged(&path).unwrap(), Some(second.clone()));
        // Valid, empty and missing files are left alone.
        Settings::default().save(&path).unwrap();
        assert!(Settings::preserve_if_damaged(&path).unwrap().is_none());
        std::fs::write(&path, b"").unwrap();
        assert!(Settings::preserve_if_damaged(&path).unwrap().is_none());
        assert!(Settings::preserve_if_damaged(&dir.path().join("missing")).unwrap().is_none());
    }
}
