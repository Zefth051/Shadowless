//! The release launcher behind Linux `AppRun` and Windows `Shadowless.exe`.
//! See `docs/migration/PRODUCTION_PATHS.md`.
//!
//! - The 0.3 controls keep working: `--toggle` (default), `--show`, `--hide`, `--save`, `--capture`, `--quit`, and
//!   `--background` (start without showing; nothing to do when already running).
//! - A running 0.4 Core receives the command over its private socket; a second process never starts a second recorder.
//! - A running 0.3 instance is never taken over: `--quit` is forwarded to it, everything else is refused with a clear
//!   message, so an active 0.3 recording is never interrupted by an upgrade.
//! - Otherwise Core and the resident app start detached, under a launch lock, with logs in the state directory.
//! - The 0.3 desktop identity (portal app id) and launch-at-login entry are kept, never duplicated.
#[cfg(unix)]
use crate::paths::{self, Layout, Profile};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb {
    Toggle,
    Show,
    Hide,
    Save,
    Capture,
    Quit,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Invocation {
    pub verb: Verb,
    pub background: bool,
}

pub const USAGE: &str = "Usage: Shadowless [--background] [--toggle | --show | --hide | --save | --capture | --quit]\n\
    Without an option the dashboard is toggled. --background starts Shadowless without showing it.";

/// Parses the 0.3 options (highest priority wins, from toggle through quit).
pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Invocation, String> {
    let mut set = Vec::new();
    let mut background = false;
    for arg in args {
        match arg.as_str() {
            "--background" => background = true,
            "--toggle" => set.push(Verb::Toggle),
            "--show" => set.push(Verb::Show),
            "--hide" => set.push(Verb::Hide),
            "--save" => set.push(Verb::Save),
            "--capture" => set.push(Verb::Capture),
            "--quit" => set.push(Verb::Quit),
            other => return Err(format!("Unknown option {other}\n{USAGE}")),
        }
    }
    let order = [Verb::Toggle, Verb::Show, Verb::Hide, Verb::Save, Verb::Capture, Verb::Quit];
    let verb = order.into_iter().rev().find(|verb| set.contains(verb)).unwrap_or(Verb::Toggle);
    Ok(Invocation { verb, background })
}

/// The Core control request for a 0.3 command.
pub fn core_request(verb: Verb) -> &'static str {
    match verb {
        Verb::Toggle => "shortcut toggle-overlay",
        Verb::Show => "interactive on",
        Verb::Hide => "interactive off",
        Verb::Save => "save",
        Verb::Capture => "shortcut toggle-capture",
        Verb::Quit => "quit",
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Action {
    AlreadyRunning,
    Forward(&'static str),
    QuitLegacy,
    RefuseLegacy,
    NotRunning,
    Start(Option<&'static str>),
}

pub(crate) fn decide(invocation: &Invocation, core_ready: bool, legacy_running: bool) -> Action {
    use Action::*;
    match (core_ready, legacy_running, invocation.background, invocation.verb) {
        (true, _, true, _) => AlreadyRunning,
        (true, _, false, verb) => Forward(core_request(verb)),
        (false, true, _, Verb::Quit) => QuitLegacy,
        (false, true, _, _) => RefuseLegacy,
        (false, false, _, Verb::Quit | Verb::Save | Verb::Hide) => NotRunning,
        (false, false, true, _) => Start(None),
        // Core may already be starting replay on launch. An explicit start cannot toggle it off.
        (false, false, false, Verb::Capture) => Start(Some("start")),
        (false, false, false, _) => Start(Some("interactive on")),
    }
}

pub(crate) const LEGACY_RUNNING: &str =
    "The previous Shadowless version is still running. Quit it from its tray menu (or run Shadowless --quit), \
     then start Shadowless again.";

#[cfg(any(windows, test))]
#[derive(Debug)]
pub(crate) struct WindowsBundle {
    pub core: PathBuf,
    pub app: PathBuf,
    pub overlay: PathBuf,
}

#[cfg(any(windows, test))]
impl WindowsBundle {
    pub(crate) fn beside(launcher: &Path) -> io::Result<Self> {
        let root = launcher.parent().filter(|path| path.is_absolute())
            .ok_or_else(|| io::Error::other("Shadowless cannot find its bundle folder"))?;
        let runtime = root.join("runtime");
        let resolve = |name: &str| {
            let in_runtime = runtime.join(name);
            if in_runtime.is_file() { in_runtime } else { root.join(name) }
        };
        let bundle = Self {
            core: resolve("shadowless-core.exe"),
            app: resolve("shadowless-app.exe"),
            overlay: resolve("shadowless-overlay.exe"),
        };
        for (name, path) in [
            ("Core", &bundle.core),
            ("app", &bundle.app),
            ("overlay", &bundle.overlay),
        ] {
            if !path.is_file() {
                return Err(io::Error::new(ErrorKind::NotFound, format!(
                    "{name} executable is missing at {}. Extract or reinstall the full Shadowless package.",
                    path.display(),
                )));
            }
        }
        Ok(bundle)
    }
}

#[cfg(any(windows, test))]
pub(crate) fn windows_core_args(socket: &Path) -> [std::ffi::OsString; 2] {
    ["serve".into(), socket.into()]
}

#[cfg(any(windows, test))]
pub(crate) fn windows_app_args(socket: &Path) -> [std::ffi::OsString; 3] {
    ["--resident".into(), "--core".into(), socket.into()]
}

pub(crate) fn overlay_command_args(endpoint: PathBuf) -> [std::ffi::OsString; 3] {
    [endpoint.into(), "--no-menu".into(), "--exit-with-core".into()]
}

/// Executables of the Linux release bundle.
#[cfg(unix)]
#[derive(Clone, Debug)]
pub struct Bundle {
    pub core: PathBuf,
    pub app: PathBuf,
    /// Indicator, toasts and saved sound (`apps/overlay-layer`).
    pub overlay: PathBuf,
    pub engine: PathBuf,
    /// The bundled application icon, installed for the desktop identity when present.
    pub icon: Option<PathBuf>,
}

#[cfg(unix)]
impl Bundle {
    /// `usr/bin/shadowless-core` → `usr/bin/shadowless-app`, `usr/engine/gpu-screen-recorder`, `usr/share/icons/...`.
    pub fn beside(core: &Path) -> Option<Self> {
        let bin = core.parent()?;
        let usr = bin.parent()?;
        let icon = usr.join("share/icons/hicolor/256x256/apps").join(format!("{}.png", paths::app_id(Profile::Production)));
        Some(Self {
            core: core.to_path_buf(),
            app: bin.join("shadowless-app"),
            overlay: bin.join("shadowless-overlay"),
            engine: usr.join("engine/gpu-screen-recorder"),
            icon: icon.is_file().then_some(icon),
        })
    }
}

/// Where this launch finds and starts Shadowless.
#[cfg(unix)]
#[derive(Clone, Debug)]
pub struct Places {
    pub layout: Layout,
    pub runtime: PathBuf,
    /// `$XDG_RUNTIME_DIR` itself: where 0.3 kept its control sockets.
    pub legacy_runtime: PathBuf,
    /// `$XDG_DATA_HOME` (desktop identity) and `$XDG_CONFIG_HOME` (launch at login).
    pub data_home: PathBuf,
    pub config_home: PathBuf,
    /// The AppImage being run (`$APPIMAGE`), used for the desktop identity and launch at login.
    pub appimage: Option<PathBuf>,
}

#[cfg(unix)]
impl Places {
    pub fn socket(&self) -> PathBuf {
        self.runtime.join("core.sock")
    }

    pub fn resolve(profile: Profile, env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> Option<Self> {
        let abs = |name: &str| paths::var(env, name);
        Some(Self {
            layout: paths::resolve(profile, env)?,
            runtime: paths::runtime_dir(profile, env)?,
            legacy_runtime: abs("XDG_RUNTIME_DIR")?,
            data_home: paths::xdg(env, "XDG_DATA_HOME", ".local/share")?,
            config_home: paths::xdg(env, "XDG_CONFIG_HOME", ".config")?,
            appimage: abs("APPIMAGE").filter(|p| p.is_file()),
        })
    }
}

/// Starts processes; replaced in tests.
#[cfg(unix)]
pub trait Spawn {
    fn core(&self, bundle: &Bundle, places: &Places, log: File) -> io::Result<()>;
    fn app(&self, bundle: &Bundle, places: &Places, log: File) -> io::Result<()>;
    fn overlay(&self, bundle: &Bundle, places: &Places, log: File) -> io::Result<()>;
}

/// The Core command line of a release launch. Every location comes from the production layout inside Core.
#[cfg(unix)]
pub fn core_args(bundle: &Bundle, places: &Places) -> Vec<std::ffi::OsString> {
    let mut args = vec![
        "serve".into(),
        places.socket().into(),
        "--backend".into(),
        "gsr".into(),
        "--gsr-bin".into(),
        bundle.engine.clone().into(),
    ];
    if places.layout.profile == Profile::Production {
        args.push("--production-launch".into());
    }
    args
}

#[cfg(unix)]
pub fn app_args(places: &Places) -> Vec<std::ffi::OsString> {
    vec!["--layer".into(), "--resident".into(), "--core".into(), places.socket().into()]
}

/// The overlay reads Core's overlay feed; `--no-menu` because the resident app hosts the dashboard, and it exits once
/// Core is gone so a later launch never finds a stale overlay beside a new one.
#[cfg(unix)]
pub fn overlay_args(places: &Places) -> Vec<std::ffi::OsString> {
    overlay_command_args(crate::ipc::overlay_socket_path(&places.socket())).into()
}

#[cfg(unix)]
pub struct Detached;

#[cfg(unix)]
impl Detached {
    fn start(program: &Path, args: Vec<std::ffi::OsString>, log: File) -> io::Result<()> {
        use std::os::unix::process::CommandExt;
        let mut command = std::process::Command::new(program);
        command.args(args).stdin(std::process::Stdio::null()).stdout(log.try_clone()?).stderr(log);
        // Own session: the launcher (or the terminal that ran it) may exit at once.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command.spawn().map(drop)
    }
}

#[cfg(unix)]
impl Spawn for Detached {
    fn core(&self, bundle: &Bundle, places: &Places, log: File) -> io::Result<()> {
        Self::start(&bundle.core, core_args(bundle, places), log)
    }
    fn app(&self, bundle: &Bundle, places: &Places, log: File) -> io::Result<()> {
        Self::start(&bundle.app, app_args(places), log)
    }
    fn overlay(&self, bundle: &Bundle, places: &Places, log: File) -> io::Result<()> {
        Self::start(&bundle.overlay, overlay_args(places), log)
    }
}

/// Outcome of one launcher run (the process exit code and what to print).
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Forwarded to the running 0.4 instance.
    Forwarded,
    /// `--background` while already running: nothing to do.
    AlreadyRunning,
    /// Started Core and the app.
    Started,
    /// `--quit` was handed to a running 0.3 instance.
    LegacyQuit,
    Refused(String),
}

const LOG_LIMIT: u64 = 4 << 20;
pub(crate) const START_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg(unix)]
pub fn run(invocation: &Invocation, places: &Places, bundle: &Bundle, spawn: &dyn Spawn) -> Outcome {
    let socket = places.socket();
    let ready = (|| {
        validate_runtime(places)?;
        alive(places, Instant::now() + PROBE_TIMEOUT)
    })();
    let ready = match ready {
        Ok(ready) => ready,
        Err(error) => return Outcome::Refused(format!("Shadowless could not check its runtime: {error}")),
    };
    let legacy = if ready { None } else { running_legacy(&places.legacy_runtime) };
    let command = match decide(invocation, ready, legacy.is_some()) {
        Action::AlreadyRunning => return Outcome::AlreadyRunning,
        Action::Forward(command) => return match request(&socket, command, Instant::now() + PROBE_TIMEOUT) {
            Ok(reply) if !reply.starts_with("err") => Outcome::Forwarded,
            Ok(reply) => Outcome::Refused(format!("Shadowless could not {}: {reply}", describe(invocation.verb))),
            Err(error) => Outcome::Refused(format!("Shadowless did not answer: {error}")),
        },
        Action::QuitLegacy => return match legacy_quit(legacy.as_deref().expect("legacy instance")) {
            Ok(()) => Outcome::LegacyQuit,
            Err(error) => Outcome::Refused(format!("The previous Shadowless version did not accept quit: {error}")),
        },
        Action::RefuseLegacy => return Outcome::Refused(LEGACY_RUNNING.into()),
        Action::NotRunning => return Outcome::Refused("Shadowless is not running.".into()),
        Action::Start(command) => command,
    };
    // A cold --capture sends its own explicit start: releasing the launch replay first would prompt twice.
    match start(places, bundle, spawn, invocation.background || invocation.verb != Verb::Capture) {
        Ok(true) => {}
        Ok(false) => return Outcome::Refused("Another Shadowless instance is starting.".into()),
        Err(error) => return Outcome::Refused(format!("Shadowless could not start: {error}")),
    }
    if let Some(command) = command {
        let _ = request(&socket, command, Instant::now() + PROBE_TIMEOUT);
    }
    Outcome::Started
}

pub(crate) fn describe(verb: Verb) -> &'static str {
    match verb {
        Verb::Toggle => "toggle the dashboard",
        Verb::Show => "show the dashboard",
        Verb::Hide => "hide the dashboard",
        Verb::Save => "save the clip",
        Verb::Capture => "start or stop capture",
        Verb::Quit => "quit",
    }
}

pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

#[cfg(windows)]
pub use crate::launcher_windows::main;

#[cfg(unix)]
fn validate_runtime(places: &Places) -> io::Result<()> {
    let base = &places.legacy_runtime;
    if !base.is_absolute()
        || places.runtime.parent() != Some(base)
        || base.components().any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err(io::Error::new(ErrorKind::InvalidInput, "invalid runtime path"));
    }
    crate::private_fs::open_existing_private_directory(base)?;
    let uid = crate::private_fs::effective_uid();
    for path in base.ancestors().skip(1) {
        let entry = fs::symlink_metadata(path)?;
        if !entry.is_dir() || (entry.uid() != 0 && entry.uid() != uid)
            || (entry.mode() & 0o022 != 0 && entry.mode() & 0o1000 == 0)
        {
            return Err(io::Error::new(ErrorKind::PermissionDenied, format!("unsafe runtime ancestor {}", path.display())));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn connect(socket: &Path, private: bool) -> io::Result<UnixStream> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;

    let entry = fs::symlink_metadata(socket)?;
    if !entry.file_type().is_socket() || entry.uid() != crate::private_fs::effective_uid()
        || (private && entry.mode() & 0o7777 != 0o600)
    {
        return Err(io::Error::new(ErrorKind::PermissionDenied, "unsafe control socket entry"));
    }

    // Nonblocking connect also bounds probes when the server's accept queue is full.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let path = socket.as_os_str().as_bytes();
    if path.len() >= address.sun_path.len() || path.contains(&0) {
        return Err(io::Error::new(ErrorKind::InvalidInput, "invalid control socket path"));
    }
    address.sun_family = libc::AF_UNIX as _;
    for (slot, &byte) in address.sun_path.iter_mut().zip(path) {
        *slot = byte as _;
    }
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    let len = std::mem::offset_of!(libc::sockaddr_un, sun_path) + path.len() + 1;
    if unsafe { libc::connect(stream.as_raw_fd(), (&address as *const libc::sockaddr_un).cast(), len as _) } != 0 {
        return Err(io::Error::last_os_error());
    }
    stream.set_nonblocking(false)?;
    Ok(stream)
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline.checked_duration_since(Instant::now()).filter(|time| !time.is_zero())
        .ok_or_else(|| io::Error::new(ErrorKind::TimedOut, "Core did not answer before the deadline"))
}

#[cfg(unix)]
fn exchange(mut stream: UnixStream, command: &str, deadline: Instant) -> io::Result<String> {
    stream.set_write_timeout(Some(remaining(deadline)?))?;
    writeln!(stream, "{command}")?;
    read_reply(deadline, |chunk, timeout| {
        stream.set_read_timeout(Some(timeout))?;
        stream.read(chunk)
    })
}

pub(crate) fn read_reply(deadline: Instant, mut read: impl FnMut(&mut [u8], Duration) -> io::Result<usize>) -> io::Result<String> {
    let mut reply = Vec::new();
    let mut chunk = [0; 1024];
    while reply.len() < 64 * 1024 {
        let count = read(&mut chunk, remaining(deadline)?)?;
        if count == 0 {
            return Err(io::Error::new(ErrorKind::UnexpectedEof, "Core closed the connection"));
        }
        if let Some(end) = chunk[..count].iter().position(|&byte| byte == b'\n') {
            reply.extend_from_slice(&chunk[..end]);
            return String::from_utf8(reply).map(|reply| reply.trim().to_owned())
                .map_err(|error| io::Error::new(ErrorKind::InvalidData, error));
        }
        reply.extend_from_slice(&chunk[..count]);
    }
    Err(io::Error::new(ErrorKind::InvalidData, "Core reply is too large"))
}

#[cfg(unix)]
fn request(socket: &Path, command: &str, deadline: Instant) -> io::Result<String> {
    crate::private_fs::open_existing_private_directory(socket.parent().expect("runtime parent"))?;
    exchange(connect(socket, true)?, command, deadline)
}

#[cfg(unix)]
fn alive(places: &Places, deadline: Instant) -> io::Result<bool> {
    match crate::private_fs::open_existing_private_directory(&places.runtime) {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    match connect(&places.socket(), true) {
        Ok(stream) => {
            let reply = exchange(stream, "caps", deadline)?;
            if !reply.starts_with("caps ") {
                return Err(io::Error::other(reply));
            }
            Ok(true)
        }
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => Ok(false),
        Err(error) => Err(error),
    }
}

/// The control socket of a running 0.3 (or its pre-rename Captail build), if one answers.
#[cfg(unix)]
fn running_legacy(runtime: &Path) -> Option<PathBuf> {
    ["shadowless-linux.sock", "captail-linux.sock"]
        .into_iter()
        .map(|name| runtime.join(name))
        // A full accept queue (EAGAIN) is a busy 0.3, not an absent one.
        .find(|socket| connect(socket, false).map_or_else(|error| error.kind() == ErrorKind::WouldBlock, |_| true))
}

#[cfg(unix)]
fn legacy_quit(socket: &Path) -> io::Result<()> {
    let mut stream = connect(socket, false)?;
    stream.set_write_timeout(Some(PROBE_TIMEOUT))?;
    stream.write_all(b"quit\n")
}

/// Starts Core then the app under an exclusive launch lock. `Ok(false)` when another launcher holds the lock.
#[cfg(unix)]
fn start(places: &Places, bundle: &Bundle, spawn: &dyn Spawn, release_launch_replay: bool) -> io::Result<bool> {
    validate_runtime(places)?;
    crate::private_fs::open_private_directory(&places.runtime, false)?;
    let lock = OpenOptions::new().create(true).truncate(false).write(true).mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(places.runtime.join("launch.lock"))?;
    let entry = lock.metadata()?;
    if !entry.is_file() || entry.uid() != crate::private_fs::effective_uid() || entry.nlink() != 1 {
        return Err(io::Error::new(ErrorKind::PermissionDenied, "unsafe launch lock entry"));
    }
    if unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Ok(false);
    }
    if !alive(places, Instant::now() + PROBE_TIMEOUT)? {
        let logs = places.layout.logs();
        private_dir(&logs)?;
        spawn.core(bundle, places, log_file(&logs.join("core.log"))?)?;
        let deadline = Instant::now() + START_TIMEOUT;
        let mut last = None;
        loop {
            if Instant::now() >= deadline {
                let detail = last.map(|error: io::Error| format!(" ({error})")).unwrap_or_default();
                return Err(io::Error::new(io::ErrorKind::TimedOut, format!(
                    "Core did not start{detail}; see {}", logs.join("core.log").display()
                )));
            }
            // The Core just spawned binds, tightens the socket mode, then finishes startup before it
            // answers: those states mean "not ready yet" until the deadline, never "give up".
            match alive(places, deadline.min(Instant::now() + PROBE_TIMEOUT)) {
                Ok(true) => break,
                Ok(false) => {}
                Err(error) if matches!(error.kind(), ErrorKind::PermissionDenied | ErrorKind::TimedOut
                    | ErrorKind::WouldBlock | ErrorKind::UnexpectedEof) => last = Some(error),
                Err(error) => return Err(error),
            }
            std::thread::sleep(Duration::from_millis(50).min(deadline.saturating_duration_since(Instant::now())));
        }
        // Core holds a replay-on-launch start (it can wait on the portal picker) until this launcher is done probing.
        if release_launch_replay {
            if let Ok(stream) = connect(&places.socket(), true) {
                let _ = exchange(stream, "launch-ready", Instant::now() + PROBE_TIMEOUT);
            }
        }
        spawn.app(bundle, places, log_file(&logs.join("app.log"))?)?;
        spawn.overlay(bundle, places, log_file(&logs.join("overlay.log"))?)?;
    }
    if places.layout.profile == Profile::Production {
        // Best effort, like 0.3: identity problems never block capture.
        if let Err(error) = ensure_desktop_identity(places, bundle) {
            eprintln!("Shadowless: {error}");
        }
        if let Err(error) = refresh_autostart(places) {
            eprintln!("Shadowless: {error}");
        }
    }
    Ok(true)
}

#[cfg(unix)]
fn private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("{} is not a private folder", path.display())));
    }
    Ok(())
}

/// Appends to a capped log: a log over the limit moves to `<name>.1` (one generation kept).
pub(crate) fn log_file(path: &Path) -> io::Result<File> {
    if fs::metadata(path).is_ok_and(|meta| meta.len() > LOG_LIMIT) {
        fs::rename(path, path.with_extension("log.1"))?;
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path)
}

/// 0.3 escaping for an `Exec=` path inside double quotes.
#[cfg(unix)]
fn desktop_quote(path: &Path) -> String {
    let text = path.to_string_lossy();
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '`' => out.push_str("\\`"),
            '$' => out.push_str("\\$"),
            '%' => out.push_str("%%"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(unix)]
pub(crate) fn desktop_target(text: &str, args: &str) -> Option<String> {
    let command = text.lines().find_map(|line| line.strip_prefix("Exec=\""))?;
    let escaped = command.strip_suffix(args)?.strip_suffix("\" ")?;
    let mut target = String::new();
    let mut chars = escaped.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => target.push(chars.next().filter(|c| matches!(c, '\\' | '\"' | '`' | '$'))?),
            '%' => {
                if chars.next() != Some('%') {
                    return None;
                }
                target.push('%');
            }
            '\"' => return None,
            _ => target.push(c),
        }
    }
    (Path::new(&target).is_absolute() && !target.contains(['\n', '\r', '\0'])).then_some(target)
}

#[cfg(unix)]
fn valid_launcher_path(path: &Path) -> io::Result<&str> {
    path.to_str().filter(|p| !p.contains(['\n', '\r', '\0']))
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "unsupported AppImage path"))
}

#[cfg(unix)]
fn identity_body(appimage: &Path, icon: &str) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=Shadowless\nComment=Native capture and replay overlay\nExec=\"{}\" --toggle\nIcon={}\nTerminal=false\nCategories=AudioVideo;Recorder;\nNoDisplay=true\n",
        desktop_quote(appimage), icon
    )
}

/// Keep the portal app identity and preserve desktop entries with user changes.
#[cfg(unix)]
pub fn ensure_desktop_identity(places: &Places, bundle: &Bundle) -> io::Result<()> {
    let Some(appimage) = &places.appimage else { return Ok(()) };
    valid_launcher_path(appimage)?;
    let id = paths::app_id(Profile::Production);
    let entry = places.data_home.join("applications").join(format!("{id}.desktop"));
    let icon = places.data_home.join("icons").join(format!("{id}.png"));
    let icon_path = icon.to_string_lossy().replace('\\', "\\\\").replace('\n', "\\n").replace('\r', "\\r");
    let previous = read_desktop_text(&entry)?;
    if let Some(previous) = &previous {
        let generated = desktop_target(&previous.text, "--toggle").is_some_and(|target| {
            let target = Path::new(&target);
            previous.text == identity_body(target, id) || previous.text == identity_body(target, &icon_path)
        });
        if !generated {
            return Ok(());
        }
    }
    if let Some(source) = bundle.icon.as_ref().filter(|_| fs::symlink_metadata(&icon).is_err_and(|e| e.kind() == ErrorKind::NotFound)) {
        fs::create_dir_all(icon.parent().expect("icon has a parent"))?;
        write_desktop_entry(&icon, None, Some(&fs::read(source)?))?;
    }
    let body = identity_body(appimage, if icon.is_file() { &icon_path } else { id });
    if previous.as_ref().is_some_and(|old| old.text == body) {
        return Ok(());
    }
    fs::create_dir_all(entry.parent().expect("entry has a parent"))?;
    write_desktop_entry(&entry, previous.as_ref(), Some(body.as_bytes()))
}

/// The release login entry: byte-for-byte the 0.3 one, the only login mechanism (no compositor config edits).
#[cfg(unix)]
pub(crate) fn production_login_body(target: &str) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=Shadowless\nExec=\"{}\" --background\nIcon={}\nTerminal=false\n",
        desktop_quote(Path::new(target)), paths::app_id(Profile::Production)
    )
}

/// Whether `text` is a release login entry Shadowless wrote for `target`. RC9 candidates also wrote it with
/// `NotShowIn=Hyprland;` (paired with a hyprland.lua block): recognised, and replaced by the current form.
#[cfg(unix)]
pub(crate) fn generated_login(text: &str, target: &str) -> bool {
    let body = production_login_body(target);
    text == body || text.strip_prefix(body.as_str()) == Some("NotShowIn=Hyprland;\n")
}

/// Repair an existing generated entry after its AppImage is moved.
#[cfg(unix)]
pub fn refresh_autostart(places: &Places) -> io::Result<()> {
    let Some(appimage) = &places.appimage else { return Ok(()) };
    let appimage = valid_launcher_path(appimage)?;
    let entry = places.config_home.join("autostart").join(format!("{}.desktop", paths::app_id(Profile::Production)));
    let Some(previous) = read_desktop_text(&entry)? else { return Ok(()) };
    let Some(target) = desktop_target(&previous.text, "--background") else { return Ok(()) };
    if !generated_login(&previous.text, &target) {
        return Ok(());
    }
    // A moved AppImage is followed; an existing target is kept, only an RC9 `NotShowIn=Hyprland` form is normalised
    // (it would skip the only login mechanism once the old hyprland.lua block is gone).
    let body = production_login_body(if Path::new(&target).exists() { &target } else { appimage });
    if body == previous.text {
        return Ok(());
    }
    write_desktop_entry(&entry, Some(&previous), Some(body.as_bytes()))
}

#[cfg(unix)]
pub(crate) struct DesktopText {
    snapshot: crate::settings::Snapshot,
    pub(crate) text: String,
}

#[cfg(unix)]
pub(crate) fn read_desktop_text(path: &Path) -> io::Result<Option<DesktopText>> {
    const LIMIT: u64 = 1 << 20;
    let Some(snapshot) = crate::settings::Snapshot::read(path)? else { return Ok(None) };
    snapshot.require_single_link()?;
    let mut text = String::new();
    (&snapshot.file).take(LIMIT + 1).read_to_string(&mut text)?;
    if text.len() as u64 > LIMIT {
        return Err(io::Error::new(ErrorKind::InvalidData, "desktop file exceeds the read limit"));
    }
    Ok(Some(DesktopText { snapshot, text }))
}

#[cfg(unix)]
pub(crate) fn write_desktop_entry(path: &Path, previous: Option<&DesktopText>, bytes: Option<&[u8]>) -> io::Result<()> {
    use crate::settings::Snapshot;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let verify = || Snapshot::verify(previous.map(|old| &old.snapshot), path);
    let Some(bytes) = bytes else {
        verify()?;
        return if previous.is_some() { fs::remove_file(path) } else { Ok(()) };
    };
    let tmp = path.with_file_name(format!(".shadowless-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o644).open(&tmp)?;
    let result = (|| {
        file.write_all(bytes)?;
        if let Some(previous) = previous {
            file.set_permissions(previous.snapshot.file.metadata()?.permissions())?;
        }
        file.sync_all()?;
        verify()?;
        if previous.is_none() {
            fs::hard_link(&tmp, path)
        } else {
            fs::rename(&tmp, path)
        }
    })();
    let _ = fs::remove_file(tmp);
    result
}

/// `shadowless-core launch ...`: resolves everything from this build's profile and the real environment.
#[cfg(unix)]
pub fn main(args: impl IntoIterator<Item = String>) -> i32 {
    let args: Vec<String> = args.into_iter().collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("{USAGE}");
        return 0;
    }
    let invocation = match parse(args) {
        Ok(invocation) => invocation,
        Err(error) => {
            eprintln!("{error}");
            return 2;
        }
    };
    let Some(places) = Places::resolve(Profile::current(), &|name| std::env::var_os(name)) else {
        eprintln!("Shadowless requires a private XDG runtime directory and a home folder.");
        return 1;
    };
    let Some(bundle) = std::env::current_exe().ok().as_deref().and_then(Bundle::beside) else {
        eprintln!("Shadowless cannot find its bundle.");
        return 1;
    };
    match run(&invocation, &places, &bundle, &Detached) {
        Outcome::Forwarded | Outcome::AlreadyRunning | Outcome::Started | Outcome::LegacyQuit => 0,
        Outcome::Refused(message) => {
            eprintln!("{message}");
            1
        }
    }
}

#[cfg(all(unix, test))]
#[path = "launcher_tests.rs"]
mod tests;
