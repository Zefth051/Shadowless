use std::env;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use tempfile::TempDir;

pub const USAGE: &str =
    "Usage: shadowless-app [--core <endpoint>] [--spawn-core <binary>] [--clips-dir <folder>]\n\
    shadowless-app [--open-player <clip> | --open-editor <clip>]\n\
    shadowless-app --layer [--resident]   (Linux build with the `layer` feature: layer-shell overlay)\n\
    shadowless-app --selftest\n\n\
    Core endpoint precedence: --core, SHADOWLESS_CORE, --spawn-core, platform default.\n\
    Default endpoint: $XDG_RUNTIME_DIR/shadowless-dev/core.sock (development; releases use .../Shadowless/core.sock)\n\
    or \\\\.\\pipe\\shadowless-dev (Windows development; releases use shadowless-<user SID>).";

#[derive(Default)]
pub struct Options {
    core: Option<PathBuf>,
    spawn_core: Option<PathBuf>,
    pub clips_dir: Option<PathBuf>,
    /// Open directly on the Main Player for the given clip path (visual-verification / dev hook).
    pub open_player: Option<PathBuf>,
    /// Open directly on the Quick Editor (landscape) for the given clip path (visual-verification / dev hook).
    pub open_editor: Option<PathBuf>,
    pub selftest: bool,
    /// Present as a layer-shell overlay (feature `layer`, Wayland) instead of a desktop window.
    pub layer: bool,
    /// With `--layer` (Linux) or on Windows: stay running hidden and show the dashboard when Core's interactive flag turns
    /// on (hotkey, tray, launcher); exit when Core is gone.
    pub resident: bool,
    /// Internal (Core on Windows): the tray menu item chosen while the UI was closed (`folder`, `settings`, `quit`).
    pub tray_action: Option<PathBuf>,
    pub help: bool,
}

impl Options {
    pub fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Self, String> {
        let mut options = Self::default();
        while let Some(arg) = args.next() {
            let value = |args: &mut dyn Iterator<Item = OsString>| {
                args.next()
                    .filter(|value| !value.is_empty() && !value.to_string_lossy().starts_with("--"))
                    .map(PathBuf::from)
                    .ok_or_else(|| format!("{} requires a value", arg.to_string_lossy()))
            };
            match arg.to_str() {
                Some("--core") => options.core = Some(value(&mut args)?),
                Some("--spawn-core") => options.spawn_core = Some(value(&mut args)?),
                Some("--clips-dir") => options.clips_dir = Some(value(&mut args)?),
                Some("--open-player") => options.open_player = Some(value(&mut args)?),
                Some("--open-editor") => options.open_editor = Some(value(&mut args)?),
                Some("--tray-action") => options.tray_action = Some(value(&mut args)?),
                Some("--selftest") => options.selftest = true,
                Some("--layer") => options.layer = true,
                Some("--resident") => options.resident = true,
                Some("--help" | "-h") => options.help = true,
                _ => return Err(format!("Unknown argument: {}", arg.to_string_lossy())),
            }
        }
        Ok(options)
    }

    pub fn launch(&self) -> io::Result<(PathBuf, Option<SpawnedCore>)> {
        if let Some(endpoint) = self.core.clone().or_else(|| env_path("SHADOWLESS_CORE")) {
            return Ok((endpoint, None));
        }
        if let Some(binary) = &self.spawn_core {
            let core = SpawnedCore::start(binary, self.clips_dir.as_deref())?;
            return Ok((core.runtime.endpoint.clone(), Some(core)));
        }
        Ok((default_endpoint()?, None))
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

/// The private runtime socket of this build's profile (`$XDG_RUNTIME_DIR/Shadowless/core.sock` for a release,
/// `.../shadowless-dev/core.sock` for development); development keeps its temporary-folder fallback.
#[cfg(unix)]
fn default_endpoint() -> io::Result<PathBuf> {
    use shadowless_core_proto::paths::{runtime_dir, Profile};
    let profile = Profile::current();
    Ok(runtime_dir(profile, &|name| env::var_os(name))
        .or_else(|| (profile == Profile::Development).then(|| env::temp_dir().join("shadowless-dev")))
        .unwrap_or_default()
        .join("core.sock"))
}

#[cfg(windows)]
fn default_endpoint() -> io::Result<PathBuf> {
    use shadowless_core_proto::paths::{windows_pipe, Profile};
    windows_pipe(Profile::current())
}

pub struct Runtime {
    pub endpoint: PathBuf,
    directory: TempDir,
}

impl Runtime {
    pub fn new() -> io::Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix("shadowless-");
        #[cfg(unix)]
        let directory = {
            use std::fs::{self, Permissions};
            use std::os::unix::fs::PermissionsExt;
            let permissions = Permissions::from_mode(0o700);
            let directory = builder.permissions(permissions.clone()).tempdir()?;
            fs::set_permissions(directory.path(), permissions)?;
            directory
        };
        #[cfg(windows)]
        let directory = {
            // Use the current user's profile directory so the runtime inherits its DACL.
            let profile = env_path("LOCALAPPDATA").ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "LOCALAPPDATA is unavailable")
            })?;
            builder.tempdir_in(profile)?
        };
        #[cfg(unix)]
        let endpoint = directory.path().join("core.sock");
        #[cfg(windows)]
        let endpoint = {
            let mut pipe = PathBuf::from(r"\\.\pipe\");
            pipe.push(directory.path().file_name().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "Missing Core runtime name")
            })?);
            pipe
        };
        Ok(Self {
            endpoint,
            directory,
        })
    }

    pub fn path(&self) -> &Path {
        self.directory.path()
    }
}

pub struct SpawnedCore {
    child: Child,
    runtime: Runtime,
}

impl SpawnedCore {
    fn start(binary: &Path, clips_dir: Option<&Path>) -> io::Result<Self> {
        let runtime = Runtime::new()?;
        let mut command = Command::new(binary);
        command
            .arg("serve")
            .arg(&runtime.endpoint)
            .env("TMPDIR", runtime.path())
            .stdin(Stdio::null());
        #[cfg(unix)]
        {
            command.env("XDG_RUNTIME_DIR", runtime.path());
            // A spawned (development) Core serves the folder the app was pointed at and keeps
            // its settings in its own throwaway runtime directory, never in the user's config.
            if let Some(dir) = clips_dir.filter(|d| d.is_absolute()) {
                command.arg("--clips-dir").arg(dir);
            }
            command.arg("--settings-file").arg(runtime.path().join("settings"));
        }
        #[cfg(not(unix))]
        let _ = clips_dir;
        #[cfg(windows)]
        command
            .env("TMP", runtime.path())
            .env("TEMP", runtime.path());
        let mut child = command.spawn()?;
        // A Core that rejects its options exits at once; say so instead of showing "unavailable".
        for _ in 0..10 {
            std::thread::sleep(std::time::Duration::from_millis(30));
            if let Some(status) = child.try_wait()? {
                return Err(io::Error::other(format!(
                    "Core exited immediately ({status}); its message is on this program's stderr"
                )));
            }
        }
        Ok(Self { child, runtime })
    }
}

impl Drop for SpawnedCore {
    fn drop(&mut self) {
        // Keep the runtime directory alive until the child has terminated.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_endpoint_takes_precedence_over_spawning() {
        let options = Options::parse(
            [
                "--core",
                "explicit-endpoint",
                "--spawn-core",
                "missing-binary",
                "--clips-dir",
                "clip folder",
            ]
            .into_iter()
            .map(OsString::from),
        )
        .unwrap();
        let (endpoint, child) = options.launch().unwrap();
        assert_eq!(endpoint, Path::new("explicit-endpoint"));
        assert!(child.is_none());
        assert_eq!(options.clips_dir.as_deref(), Some(Path::new("clip folder")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spawned_core_is_reaped_and_its_private_directory_is_removed() {
        use std::fs::{self, Permissions};
        use std::os::unix::fs::PermissionsExt;

        let fixture = tempfile::tempdir().unwrap();
        let binary = fixture.path().join("core-fixture");
        fs::write(&binary, "#!/bin/sh\nexec /bin/sleep 60\n").unwrap();
        fs::set_permissions(&binary, Permissions::from_mode(0o700)).unwrap();
        let core = SpawnedCore::start(&binary, None).unwrap();
        let runtime = core.runtime.path().to_owned();
        let process = PathBuf::from(format!("/proc/{}", core.child.id()));
        assert_eq!(
            runtime.metadata().unwrap().permissions().mode() & 0o7777,
            0o700
        );
        assert!(process.exists());

        drop(core);
        assert!(!process.exists());
        assert!(!runtime.exists());
    }
}
