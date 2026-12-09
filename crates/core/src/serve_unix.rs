use contracts::{AppIdentity, AudioPlan, AudioTrack, Capabilities, CaptureBackend, CaptureConfig, CaptureMode, TrackRole};
use gsr_adapter::GsrBackend;
use shadowless_core_proto::{
    open_existing_private_directory, serve_full, MockBackend, PortalBackend,
    RestoreTokenStore,
};
use std::collections::HashSet;
use std::ffi::{CString, OsStr, OsString};
use std::fs;
use std::io::{self, ErrorKind};
use std::num::NonZeroU8;
use std::os::raw::{c_char, c_int};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const DEFAULT_REPLAY_SECONDS: u32 = 10;
const GSR_TRACK_LIMIT: u8 = 6;

#[derive(Debug)]
struct Options {
    backend: Backend,
    audio: AudioPlan,
    settings: Option<PathBuf>,
    replay_explicit: bool,
    /// App id for global shortcuts (opt-in: tests and headless runs never touch the desktop).
    shortcuts_app: Option<String>,
}

#[derive(Debug)]
enum Backend {
    Mock {
        clips: PathBuf,
    },
    Gsr {
        binary: PathBuf,
        clips: PathBuf,
        tokens: PathBuf,
        replay_seconds: u32,
    },
}

pub(super) fn run(socket: &Path, args: impl Iterator<Item = OsString>) -> io::Result<u64> {
    let Options { backend, audio, settings, replay_explicit, shortcuts_app } = Options::parse(args)?;
    let settings = settings.or_else(default_settings_path);
    if let Backend::Gsr { binary, .. } = &backend {
        shadowless_core_proto::set_recorder(binary);
    }
    let library = match &backend {
        Backend::Mock { clips } | Backend::Gsr { clips, .. } => clips.clone(),
    };
    let backend: Box<dyn CaptureBackend> = match backend {
        Backend::Mock { clips } => Box::new(MockBackend::new(clips)),
        Backend::Gsr {
            binary,
            clips,
            tokens,
            replay_seconds,
        } => {
            let store = RestoreTokenStore::open(&tokens)
                .map_err(|error| option_error("--token-dir", &tokens, error))?;
            let socket_parent = socket
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            if fs::canonicalize(socket_parent).is_ok_and(|parent| {
                fs::canonicalize(&tokens).is_ok_and(|directory| directory == parent)
            }) {
                return Err(invalid(
                    "--token-dir must be separate from the socket directory",
                ));
            }

            let output = clips.clone();
            let probe_binary = binary.clone();
            let audio_binary = binary.clone();
            let app_support_binary = binary.clone();
            let backend = GsrBackend::configured(
                move |mode, audio, config| {
                    let output = config.output_root.as_deref().unwrap_or(&output);
                    validate_clips(output).map_err(|error| contracts::BackendError::Transient(error.to_string()))?;
                    let devices = config.audio.as_ref().map_or_else(AudioDevices::default, |audio| AudioDevices {
                        output: audio.output_device.clone().filter(|id| !id.is_empty()),
                        input: audio.input_device.clone().filter(|id| !id.is_empty()),
                        isolate: audio.isolate_apps,
                    });
                    Ok(gsr_command(&binary, output, config, &devices, mode, audio))
                },
                Capabilities {
                    separate_mic: true,
                    dynamic_audio_tracks: Some(GSR_TRACK_LIMIT),
                    replay_in_ram: true,
                    simultaneous_record_and_replay: true,
                    // GSR resolves `app:<name>` sources itself.
                    per_app_audio: true,
                    ..Capabilities::default()
                },
                clips,
                Duration::from_secs(60),
                Duration::from_secs(15),
                move || shadowless_core_proto::recorder_capture_capabilities(&probe_binary),
                replay_explicit.then_some(replay_seconds),
            ).with_audio_discovery(
                move |apps| shadowless_core_proto::recorder_audio_catalog(&audio_binary, apps),
                move || shadowless_core_proto::recorder_supports_app_audio(&app_support_binary),
            );
            Box::new(PortalBackend::gsr(backend, store, Duration::from_secs(2)))
        }
    };
    // Shared catalog shipped next to the binary (the bundle copies GameCatalog.json).
    let catalog = std::env::var_os("SHADOWLESS_GAME_CATALOG")
        .map(PathBuf::from)
        .or_else(|| std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("game-catalog.json"))))
        .filter(|p| p.is_file());
    serve_full(socket, backend, audio, Some(library), settings, catalog, shortcuts_app.as_deref())
}

impl Options {
    fn parse(mut args: impl Iterator<Item = OsString>) -> io::Result<Self> {
        let mut gsr = false;
        let mut binary = None;
        let mut clips = None;
        let mut tokens = None;
        let mut audio = AudioPlan::Mixed;
        let mut replay_seconds = None;
        let mut settings = None;
        let mut shortcuts_app = None;
        let mut seen = HashSet::new();

        while let Some(option) = args.next() {
            let flag = match option.to_str() {
                Some(
                    flag @ ("--backend" | "--gsr-bin" | "--clips-dir" | "--token-dir" | "--audio"
                    | "--replay-seconds" | "--settings-file" | "--shortcuts-app"),
                ) => flag,
                _ => return Err(invalid(format!("Unknown serve option {option:?}"))),
            };
            if !seen.insert(option.clone()) {
                return Err(invalid(format!("Duplicate option {flag}")));
            }
            let value = args
                .next()
                .filter(|value| !value.is_empty() && !value.as_encoded_bytes().starts_with(b"--"))
                .ok_or_else(|| invalid(format!("{flag} requires a value")))?;
            match flag {
                "--backend" => match value.to_str() {
                    Some("mock") => gsr = false,
                    Some("gsr") => gsr = true,
                    _ => return Err(invalid("--backend must be mock or gsr")),
                },
                "--gsr-bin" => binary = Some(PathBuf::from(value)),
                "--clips-dir" => clips = Some(Path::new(&value).components().collect()),
                "--token-dir" => tokens = Some(PathBuf::from(value)),
                "--audio" => audio = parse_audio(&value)?,
                "--settings-file" => settings = Some(PathBuf::from(value)),
                "--shortcuts-app" => shortcuts_app = value.to_str().map(str::to_owned),
                "--replay-seconds" => {
                    // Match the recorder's accepted replay duration range.
                    replay_seconds = Some(
                        value
                            .to_str()
                            .and_then(|seconds| seconds.parse().ok())
                            .filter(|seconds| (2..=86400).contains(seconds))
                            .ok_or_else(|| {
                                invalid("--replay-seconds must be an integer from 2 to 86400")
                            })?,
                    );
                }
                _ => unreachable!(),
            }
        }

        let replay_explicit = replay_seconds.is_some();
        let backend = if gsr {
            let binary = required(binary, "--gsr-bin")?;
            let clips = required(clips, "--clips-dir")?;
            let tokens = required(tokens, "--token-dir")?;
            validate_binary(&binary)?;
            validate_clips(&clips)?;
            Backend::Gsr {
                binary,
                clips,
                tokens,
                replay_seconds: replay_seconds.unwrap_or(DEFAULT_REPLAY_SECONDS),
            }
        } else {
            for (present, flag) in [
                (binary.is_some(), "--gsr-bin"),
                (tokens.is_some(), "--token-dir"),
                (replay_seconds.is_some(), "--replay-seconds"),
            ] {
                if present {
                    return Err(invalid(format!("{flag} requires --backend gsr")));
                }
            }
            if let Some(clips) = &clips {
                validate_clips(clips)?;
            }
            Backend::Mock {
                clips: clips.unwrap_or_else(std::env::temp_dir),
            }
        };
        Ok(Self { backend, audio, settings, replay_explicit, shortcuts_app })
    }
}

fn required(value: Option<PathBuf>, flag: &str) -> io::Result<PathBuf> {
    value.ok_or_else(|| invalid(format!("--backend gsr requires {flag}")))
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, message.into())
}

fn option_error(flag: &str, path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{flag} {}: {error}", path.display()))
}

fn validate_binary(path: &Path) -> io::Result<()> {
    if !path.is_absolute() {
        return Err(invalid("--gsr-bin must be an absolute executable path"));
    }
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| invalid("--gsr-bin must not contain a NUL byte"))?;
    let metadata = fs::metadata(path).map_err(|error| option_error("--gsr-bin", path, error))?;
    unsafe extern "C" {
        fn access(path: *const c_char, mode: c_int) -> c_int;
    }
    const X_OK: c_int = 1;
    // SAFETY: c_path is a live, NUL-terminated C string and X_OK is POSIX execute access.
    if !metadata.is_file() || unsafe { access(c_path.as_ptr(), X_OK) } != 0 {
        return Err(invalid(format!(
            "--gsr-bin {} must be an executable file",
            path.display()
        )));
    }
    Ok(())
}

fn validate_clips(path: &Path) -> io::Result<()> {
    if !path.is_absolute() {
        return Err(invalid("--clips-dir must be an absolute directory path"));
    }
    open_existing_private_directory(path)
        .map(drop)
        .map_err(|error| option_error("--clips-dir", path, error))
}

fn parse_audio(value: &OsStr) -> io::Result<AudioPlan> {
    let bad_plan =
        || invalid("--audio must be mixed, none or tracks:<number>=system|mic|app:<identity>,...");
    if value == "mixed" {
        return Ok(AudioPlan::Mixed);
    }
    if value == "none" {
        // Video only: no audio source is requested from the recorder.
        return Ok(AudioPlan::Tracks(Vec::new()));
    }
    let spec = value
        .to_str()
        .and_then(|value| value.strip_prefix("tracks:"))
        .ok_or_else(bad_plan)?;
    let tracks = spec
        .split(',')
        .map(|entry| {
            let (number, role) = entry.split_once('=').ok_or_else(bad_plan)?;
            let number = number.parse::<NonZeroU8>().map_err(|_| bad_plan())?;
            let role = match role {
                "system" => TrackRole::System,
                "mic" => TrackRole::Microphone,
                role => {
                    let identity = role
                        .strip_prefix("app:")
                        .filter(|identity| {
                            !identity.trim().is_empty() && !identity.chars().any(char::is_control)
                        })
                        .ok_or_else(bad_plan)?;
                    TrackRole::Application(AppIdentity(identity.into()))
                }
            };
            Ok(AudioTrack { number, role })
        })
        .collect::<io::Result<Vec<_>>>()?;
    Ok(AudioPlan::Tracks(tracks))
}

/// Local-time `YYYY-MM-DD_HH-MM-SS` for recording file names.
fn recording_stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as libc::time_t);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&secs, &mut tm) };
    format!(
        "{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// Device choices from the stored settings (`None` = system default); applied at launch.
#[derive(Debug, Clone, Default)]
struct AudioDevices {
    output: Option<String>,
    input: Option<String>,
    /// One app track: the system track excludes that app so its audio is not on two tracks.
    isolate: bool,
}

/// `device:<id>` for a chosen device, the recorder's keyword for the default.
fn device_source(choice: &Option<String>, default: &str) -> String {
    choice.as_ref().map_or_else(|| default.to_owned(), |id| format!("device:{id}"))
}

fn gsr_command(
    binary: &Path,
    clips: &Path,
    config: &CaptureConfig,
    devices: &AudioDevices,
    mode: CaptureMode,
    audio: &AudioPlan,
) -> Command {
    let mut command = Command::new(binary);
    let container = config.container.as_deref().unwrap_or("mp4");
    command.args([
        "-f", &config.fps.unwrap_or(30).to_string(),
        "-k", config.codec.as_deref().unwrap_or("h264"),
        "-c", container,
    ]);
    if let Some(source) = config.source.as_deref() {
        match source.split_once(':') {
            Some(("monitor" | "window", id)) => { command.args(["-w", id]); }
            _ if source == "focused" => { command.args(["-w", source]); }
            _ => {} // PortalBackend supplies the portal source and restore flags.
        }
    }
    if let Some(size) = config.resolution {
        command.args(["-s", &size.to_string()]);
    }
    if let Some(kbps) = config.video_bitrate_kbps.filter(|&kbps| kbps > 0) {
        command.args(["-bm", "cbr", "-q", &kbps.to_string()]);
    }
    match mode {
        CaptureMode::Replay | CaptureMode::RecordingWithReplay => {
            command
                .arg("-r")
                .arg(config.replay_secs.unwrap_or(DEFAULT_REPLAY_SECONDS).to_string())
                .args(["-restart-replay-on-save", "no", "-fallback-cpu-encoding", "no", "-o"])
                .arg(clips);
            if mode == CaptureMode::RecordingWithReplay {
                // Regular recordings go to the same library folder as replay clips.
                command.arg("-ro").arg(clips);
            }
        }
        CaptureMode::Recording => {
            let stamp = recording_stamp();
            let mut path = clips.join(format!("Recording_{stamp}.{container}"));
            for index in 1.. {
                if path.symlink_metadata().is_err()
                    && shadowless_media::marker_sidecar_path(&path).symlink_metadata().is_err()
                {
                    break;
                }
                path = clips.join(format!("Recording_{stamp}-{index}.{container}"));
            }
            command.args(["-fallback-cpu-encoding", "no", "-o"]).arg(path);
        }
    }

    if let Some(audio) = &config.audio {
        if let Some(codec) = &audio.codec {
            command.args(["-ac", codec]);
        }
        if let Some(bitrate) = audio.bitrate_kbps {
            command.args(["-ab", &bitrate.to_string()]);
        }
        command.env("SHADOWLESS_MICROPHONE_SOURCE", devices.input.as_deref().unwrap_or("default_input"));
    }

    match audio {
        AudioPlan::Mixed => {
            let mut sources = Vec::new();
            if config.audio.as_ref().and_then(|audio| audio.system_enabled) != Some(false) {
                sources.push(device_source(&devices.output, "default_output"));
            }
            if config.audio.as_ref().and_then(|audio| audio.mic_enabled) == Some(true) {
                sources.push(device_source(&devices.input, "default_input"));
            }
            if !sources.is_empty() {
                command.args(["-a", &sources.join("|")]);
            }
        }
        AudioPlan::Tracks(tracks) => {
            let last = tracks
                .iter()
                .map(|track| track.number.get())
                .max()
                .unwrap_or(0);
            let apps: Vec<_> = tracks.iter().filter_map(|t| match &t.role {
                TrackRole::Application(app) => Some(&app.0),
                _ => None,
            }).collect();
            let app_count = apps.len();
            let isolate = devices.isolate && app_count > 0 && devices.output.is_none()
                && (app_count == 1 || config.audio.as_ref().is_some_and(|audio| audio.explicit_routes));
            for number in 1..=last {
                let sources: Vec<_> = tracks
                    .iter()
                    .filter(|track| track.number.get() == number)
                    .map(|track| match &track.role {
                        TrackRole::System if isolate => apps.iter().map(|app| format!("app-inverse:{app}"))
                            .collect::<Vec<_>>().join("|"),
                        TrackRole::System => device_source(&devices.output, "default_output"),
                        TrackRole::Microphone => device_source(&devices.input, "default_input"),
                        TrackRole::Application(app) => format!("app:{}", app.0),
                    })
                    .collect();
                // A named track with no sources preserves an otherwise empty slot.
                // A system track that still contains the application audio is flagged in its name so
                // players can avoid playing it together with the application tracks (doubled audio).
                let here = |role: fn(&TrackRole) -> bool| tracks.iter().any(|t| t.number.get() == number && role(&t.role));
                let system_all = app_count > 0 && sources.iter().any(|s| s == "default_output" || s.starts_with("device:")) && here(|r| matches!(r, TrackRole::System));
                let system_all_exists = app_count > 0 && tracks.iter().any(|t| matches!(t.role, TrackRole::System))
                    && !isolate;
                let suffix = if system_all { " (all audio)" } else if system_all_exists && here(|r| matches!(r, TrackRole::Application(_))) { " (app)" } else { "" };
                // Group/source titles chosen by the user win over the generated "Track N" ones.
                let title = config.audio.as_ref().and_then(|audio| audio.track_names.iter()
                    .find(|(n, _)| n.get() == number).map(|(_, name)| name.clone()));
                let mut track_arg = format!("name:{}", title.unwrap_or_else(|| format!("Track {number}{suffix}")));
                for source in sources {
                    track_arg.push('|');
                    track_arg.push_str(&source);
                }
                command.args(["-a", &track_arg]);
            }
        }
    }
    command
}

#[cfg(test)]
#[path = "serve_unix_tests.rs"]
mod tests;

/// Durable per-user location: `$XDG_CONFIG_HOME/shadowless-dev/settings` or `~/.config/shadowless-dev/settings` (never the stable app's `Shadowless` directory).
fn default_settings_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".config")))?;
    let dir = base.join("shadowless-dev");
    // Core's other private state uses 0700 directories; do the same here.
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).ok()?;
    Some(dir.join("settings"))
}
