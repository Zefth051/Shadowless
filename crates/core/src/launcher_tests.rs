use super::*;
use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixListener;
use std::sync::{Arc, Mutex};

#[test]
fn launch_decisions_prioritize_core_then_legacy_then_cold_start() {
    use Action::*;

    for (verb, request, cold) in [
        (Verb::Toggle, "shortcut toggle-overlay", Start(Some("interactive on"))),
        (Verb::Show, "interactive on", Start(Some("interactive on"))),
        (Verb::Hide, "interactive off", NotRunning),
        (Verb::Save, "save", NotRunning),
        (Verb::Capture, "shortcut toggle-capture", Start(Some("start"))),
        (Verb::Quit, "quit", NotRunning),
    ] {
        let invocation = Invocation { verb, background: false };
        assert_eq!(decide(&invocation, true, true), Forward(request));
        assert_eq!(
            decide(&invocation, false, true),
            if verb == Verb::Quit { QuitLegacy } else { RefuseLegacy },
        );
        assert_eq!(decide(&invocation, false, false), cold);
    }
    let background = Invocation { verb: Verb::Toggle, background: true };
    assert_eq!(decide(&background, true, false), AlreadyRunning);
    assert_eq!(decide(&background, false, true), RefuseLegacy);
    assert_eq!(decide(&background, false, false), Start(None));
}

#[test]
fn windows_bundle_resolves_clean_paths_beside_launcher() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("Shadowless Portable");
    let launcher = root.join("Shadowless.exe");
    let error = WindowsBundle::beside(&launcher).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotFound);
    let runtime = root.join("runtime");
    fs::create_dir_all(&runtime).unwrap();
    for file in ["shadowless-core.exe", "shadowless-app.exe", "shadowless-overlay.exe"] {
        fs::write(runtime.join(file), b"fixture").unwrap();
    }
    let bundle = WindowsBundle::beside(&launcher).unwrap();
    assert_eq!(bundle.core, runtime.join("shadowless-core.exe"));
    assert_eq!(bundle.app, runtime.join("shadowless-app.exe"));
    assert_eq!(bundle.overlay, runtime.join("shadowless-overlay.exe"));
}

#[test]
fn windows_child_arguments_use_the_control_pipe_and_overlay_feed() {
    use std::ffi::OsString;
    let socket = Path::new(r"\\.\pipe\shadowless-S-1-5-21-123-456-789-1001");
    let overlay = Path::new(r"\\.\pipe\shadowless-S-1-5-21-123-456-789-1001-overlay");
    assert_eq!(
        windows_core_args(socket),
        ["serve".into(), socket.as_os_str().to_owned()],
    );
    assert_eq!(
        windows_app_args(socket),
        ["--resident".into(), "--core".into(), socket.as_os_str().to_owned()],
    );
    assert_eq!(
        overlay_command_args(overlay.to_path_buf()),
        [OsString::from(overlay), "--no-menu".into(), "--exit-with-core".into()],
    );
}

/// A synthetic home: XDG directories, runtime directory and (optionally) an AppImage file. Nothing real is read.
struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("run");
        fs::DirBuilder::new().mode(0o700).create(&runtime).unwrap();
        Self { dir }
    }
    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }
    fn places(&self, profile: Profile, appimage: Option<&Path>) -> Places {
        let vars: Vec<(String, std::ffi::OsString)> = vec![
            ("HOME".into(), self.dir.path().into()),
            ("XDG_RUNTIME_DIR".into(), self.path("run").into()),
        ]
        .into_iter()
        .chain(appimage.map(|p| ("APPIMAGE".to_owned(), p.as_os_str().to_owned())))
        .collect();
        Places::resolve(profile, &move |name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())).unwrap()
    }
}

fn bundle(home: &Home) -> Bundle {
    Bundle { core: home.path("b/core"), app: home.path("b/app"), overlay: home.path("b/overlay"), engine: home.path("b/engine"), icon: None }
}

/// A Core stand-in answering control lines on `socket` and recording them.
fn fake_core(socket: &Path) -> Arc<Mutex<Vec<String>>> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(socket.parent().unwrap()).unwrap();
    let listener = UnixListener::bind(socket).unwrap();
    fs::set_permissions(socket, fs::Permissions::from_mode(0o600)).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut line = String::new();
            if BufReader::new(stream.try_clone().unwrap()).read_line(&mut line).is_ok() {
                let line = line.trim_end().to_owned();
                // Record before replying: the launcher returns on the reply, and the test then reads the log.
                log.lock().unwrap().push(line.clone());
                let _ = writeln!(stream, "{}", if line == "caps" { "caps {}" } else { "ok" });
            }
        }
    });
    seen
}

/// A 0.3 stand-in listening on its control socket and recording what it receives.
fn fake_legacy(socket: &Path) -> Arc<Mutex<Vec<String>>> {
    let listener = UnixListener::bind(socket).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let mut line = String::new();
            let _ = BufReader::new(stream).read_line(&mut line);
            if !line.is_empty() {
                log.lock().unwrap().push(line.trim_end().to_owned());
            }
        }
    });
    seen
}

#[derive(Default)]
struct Recorder {
    started: Mutex<Vec<&'static str>>,
    core: Mutex<Option<Arc<Mutex<Vec<String>>>>>,
}

impl Spawn for Recorder {
    fn core(&self, _: &Bundle, places: &Places, _: File) -> io::Result<()> {
        self.started.lock().unwrap().push("core");
        *self.core.lock().unwrap() = Some(fake_core(&places.socket()));
        Ok(())
    }
    fn app(&self, _: &Bundle, _: &Places, _: File) -> io::Result<()> {
        self.started.lock().unwrap().push("app");
        Ok(())
    }
    fn overlay(&self, _: &Bundle, _: &Places, _: File) -> io::Result<()> {
        self.started.lock().unwrap().push("overlay");
        Ok(())
    }
}

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

#[test]
fn the_0_3_options_parse_with_0_3_precedence() {
    assert_eq!(parse(args(&[])).unwrap(), Invocation { verb: Verb::Toggle, background: false });
    assert_eq!(parse(args(&["--background"])).unwrap(), Invocation { verb: Verb::Toggle, background: true });
    assert_eq!(parse(args(&["--save"])).unwrap().verb, Verb::Save);
    assert_eq!(parse(args(&["--quit", "--show"])).unwrap().verb, Verb::Quit, "0.3 lets quit win");
    assert_eq!(parse(args(&["--capture", "--hide"])).unwrap().verb, Verb::Capture);
    assert!(parse(args(&["--frobnicate"])).is_err());
    for (verb, request) in [
        (Verb::Toggle, "shortcut toggle-overlay"),
        (Verb::Show, "interactive on"),
        (Verb::Hide, "interactive off"),
        (Verb::Save, "save"),
        (Verb::Capture, "shortcut toggle-capture"),
        (Verb::Quit, "quit"),
    ] {
        assert_eq!(core_request(verb), request);
    }
}

#[test]
fn production_and_development_use_separate_private_runtime_directories() {
    let home = Home::new();
    let production = home.places(Profile::Production, None);
    let development = home.places(Profile::Development, None);
    assert_eq!(production.socket(), home.path("run/Shadowless/core.sock"));
    assert_eq!(development.socket(), home.path("run/shadowless-dev/core.sock"));
    let vars = |name: &str| (name == "HOME").then(|| home.dir.path().as_os_str().to_owned());
    assert!(Places::resolve(Profile::Production, &vars).is_none(), "no XDG_RUNTIME_DIR: refuse, as 0.3 did");
}

#[test]
fn a_running_core_receives_each_command_and_background_is_a_no_op() {
    let home = Home::new();
    let places = home.places(Profile::Production, None);
    let seen = fake_core(&places.socket());
    let spawn = Recorder::default();
    for verb in [Verb::Toggle, Verb::Show, Verb::Hide, Verb::Save, Verb::Capture, Verb::Quit] {
        assert_eq!(run(&Invocation { verb, background: false }, &places, &bundle(&home), &spawn), Outcome::Forwarded);
    }
    assert_eq!(run(&Invocation { verb: Verb::Toggle, background: true }, &places, &bundle(&home), &spawn), Outcome::AlreadyRunning);
    assert!(spawn.started.lock().unwrap().is_empty(), "no second Core or app");
    let commands: Vec<String> = seen.lock().unwrap().iter().filter(|l| *l != "caps").cloned().collect();
    assert_eq!(commands, ["shortcut toggle-overlay", "interactive on", "interactive off", "save", "shortcut toggle-capture", "quit"]);
}

#[test]
fn a_running_0_3_instance_is_never_taken_over() {
    let home = Home::new();
    let places = home.places(Profile::Production, None);
    let legacy = fake_legacy(&home.path("run/shadowless-linux.sock"));
    let spawn = Recorder::default();
    for verb in [Verb::Toggle, Verb::Show, Verb::Capture] {
        let outcome = run(&Invocation { verb, background: false }, &places, &bundle(&home), &spawn);
        assert!(matches!(&outcome, Outcome::Refused(m) if m.contains("previous Shadowless version is still running")), "{outcome:?}");
    }
    assert!(matches!(run(&Invocation { verb: Verb::Toggle, background: true }, &places, &bundle(&home), &spawn), Outcome::Refused(_)));
    assert_eq!(run(&Invocation { verb: Verb::Quit, background: false }, &places, &bundle(&home), &spawn), Outcome::LegacyQuit);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(*legacy.lock().unwrap(), ["quit"], "only --quit reaches 0.3, in its own protocol");
    assert!(spawn.started.lock().unwrap().is_empty());
    assert!(!places.runtime.exists(), "nothing created while 0.3 runs");
}

#[test]
fn the_pre_rename_build_is_detected_too() {
    let home = Home::new();
    let places = home.places(Profile::Production, None);
    let _legacy = fake_legacy(&home.path("run/captail-linux.sock"));
    let outcome = run(&Invocation { verb: Verb::Show, background: false }, &places, &bundle(&home), &Recorder::default());
    assert!(matches!(outcome, Outcome::Refused(_)));
}

#[test]
fn commands_that_need_a_running_instance_do_not_start_one() {
    let home = Home::new();
    let places = home.places(Profile::Production, None);
    let spawn = Recorder::default();
    for verb in [Verb::Quit, Verb::Save, Verb::Hide] {
        assert_eq!(run(&Invocation { verb, background: false }, &places, &bundle(&home), &spawn), Outcome::Refused("Shadowless is not running.".into()));
    }
    assert!(spawn.started.lock().unwrap().is_empty());
}

#[test]
fn a_start_launches_core_then_the_app_and_shows_the_dashboard() {
    let home = Home::new();
    let places = home.places(Profile::Production, None);
    let spawn = Recorder::default();
    assert_eq!(run(&Invocation { verb: Verb::Toggle, background: false }, &places, &bundle(&home), &spawn), Outcome::Started);
    assert_eq!(*spawn.started.lock().unwrap(), ["core", "app", "overlay"], "indicators and toasts live in the overlay process");
    let core = spawn.core.lock().unwrap().clone().unwrap();
    assert_eq!(core.lock().unwrap().last().map(String::as_str), Some("interactive on"));
    assert_eq!(fs::metadata(&places.runtime).unwrap().permissions().mode() & 0o777, 0o700);
    let logs = places.layout.logs();
    assert_eq!(logs, home.path(".local/state/Shadowless/logs"));
    assert!(logs.join("core.log").is_file() && logs.join("app.log").is_file());

    // --background starts without showing; a cold --capture starts capture: "start", never a toggle that would stop
    // the replay Core has just started for replay-on-launch (L9).
    for (invocation, last) in [
        (Invocation { verb: Verb::Toggle, background: true }, "launch-ready"),
        (Invocation { verb: Verb::Capture, background: false }, "start"),
        (Invocation { verb: Verb::Capture, background: true }, "launch-ready"),
    ] {
        let home = Home::new();
        let places = home.places(Profile::Production, None);
        let spawn = Recorder::default();
        assert_eq!(run(&invocation, &places, &bundle(&home), &spawn), Outcome::Started);
        let core = spawn.core.lock().unwrap().clone().unwrap();
        assert_eq!(core.lock().unwrap().last().map(String::as_str), Some(last));
        // Review: a cold --capture starts explicitly and never releases the launch replay (no second picker).
        assert_eq!(core.lock().unwrap().iter().any(|c| c == "launch-ready"), last != "start");
    }
}

#[test]
fn a_held_launch_lock_refuses_a_second_start() {
    let home = Home::new();
    let places = home.places(Profile::Production, None);
    private_dir(&places.runtime).unwrap();
    let lock = File::create(places.runtime.join("launch.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock), libc::LOCK_EX | libc::LOCK_NB) }, 0);
    let spawn = Recorder::default();
    assert_eq!(
        run(&Invocation { verb: Verb::Show, background: false }, &places, &bundle(&home), &spawn),
        Outcome::Refused("Another Shadowless instance is starting.".into())
    );
    assert!(spawn.started.lock().unwrap().is_empty());
}

#[test]
fn core_and_app_command_lines_use_the_bundle_and_the_private_socket() {
    let home = Home::new();
    let places = home.places(Profile::Production, None);
    let b = bundle(&home);
    let core: Vec<String> = core_args(&b, &places).into_iter().map(|a| a.into_string().unwrap()).collect();
    assert_eq!(core, ["serve", places.socket().to_str().unwrap(), "--backend", "gsr", "--gsr-bin", b.engine.to_str().unwrap(), "--production-launch"]);
    let app: Vec<String> = app_args(&places).into_iter().map(|a| a.into_string().unwrap()).collect();
    assert_eq!(app, ["--layer", "--resident", "--core", places.socket().to_str().unwrap()]);
    let overlay: Vec<String> = overlay_args(&places).into_iter().map(|a| a.into_string().unwrap()).collect();
    let feed = crate::ipc::overlay_socket_path(&places.socket());
    assert_eq!(overlay, [feed.to_str().unwrap(), "--no-menu", "--exit-with-core"]);
    let found = Bundle::beside(Path::new("/opt/x/usr/bin/shadowless-core")).unwrap();
    assert_eq!(found.app, Path::new("/opt/x/usr/bin/shadowless-app"));
    assert_eq!(found.engine, Path::new("/opt/x/usr/engine/gpu-screen-recorder"));
    assert_eq!(found.overlay, Path::new("/opt/x/usr/bin/shadowless-overlay"));
}

#[test]
fn the_desktop_identity_matches_0_3_and_never_replaces_a_users_entry() {
    let home = Home::new();
    let appimage = home.path("Apps/Shadowless \"new\".AppImage");
    fs::create_dir_all(appimage.parent().unwrap()).unwrap();
    fs::write(&appimage, b"appimage").unwrap();
    let places = home.places(Profile::Production, Some(&appimage));
    let entry = home.path(".local/share/applications/io.github.zefth051.Shadowless.desktop");
    ensure_desktop_identity(&places, &bundle(&home)).unwrap();
    let written = fs::read_to_string(&entry).unwrap();
    assert_eq!(written, format!(
        "[Desktop Entry]\nType=Application\nName=Shadowless\nComment=Native capture and replay overlay\nExec=\"{}\" --toggle\nIcon=io.github.zefth051.Shadowless\nTerminal=false\nCategories=AudioVideo;Recorder;\nNoDisplay=true\n",
        appimage.to_str().unwrap().replace('"', "\\\"")
    ));
    // A 0.3-written entry for another path is updated; a user's own entry is left alone.
    let old = written.replace(appimage.to_str().unwrap(), "/old/Shadowless.AppImage");
    fs::write(&entry, &old).unwrap();
    ensure_desktop_identity(&places, &bundle(&home)).unwrap();
    assert_eq!(fs::read_to_string(&entry).unwrap(), written);
    let users = "[Desktop Entry]\nType=Application\nName=My Shadowless\nExec=custom\n";
    fs::write(&entry, users).unwrap();
    ensure_desktop_identity(&places, &bundle(&home)).unwrap();
    assert_eq!(fs::read_to_string(&entry).unwrap(), users);
    let with_user_key = format!("{written}StartupWMClass=MyOverlay\n");
    fs::write(&entry, &with_user_key).unwrap();
    ensure_desktop_identity(&places, &bundle(&home)).unwrap();
    assert_eq!(fs::read_to_string(&entry).unwrap(), with_user_key);
    // Without $APPIMAGE (not a release run) nothing is written.
    let bare = Home::new();
    ensure_desktop_identity(&bare.places(Profile::Production, None), &bundle(&bare)).unwrap();
    assert!(!bare.path(".local/share/applications").exists());
}

#[test]
fn launch_at_login_follows_a_moved_appimage_but_is_never_turned_on() {
    let home = Home::new();
    let appimage = home.path("Apps/Shadowless-0.4.0.AppImage");
    fs::create_dir_all(appimage.parent().unwrap()).unwrap();
    fs::write(&appimage, b"appimage").unwrap();
    let places = home.places(Profile::Production, Some(&appimage));
    let entry = home.path(".config/autostart/io.github.zefth051.Shadowless.desktop");
    refresh_autostart(&places).unwrap();
    assert!(!entry.exists(), "never turns launch at login on");

    fs::create_dir_all(entry.parent().unwrap()).unwrap();
    let stale = "[Desktop Entry]\nType=Application\nName=Shadowless\nExec=\"/gone/Shadowless-0.3.7.AppImage\" --background\nIcon=io.github.zefth051.Shadowless\nTerminal=false\n";
    fs::write(&entry, stale).unwrap();
    refresh_autostart(&places).unwrap();
    assert_eq!(fs::read_to_string(&entry).unwrap(), stale.replace("/gone/Shadowless-0.3.7.AppImage", appimage.to_str().unwrap()));

    // An entry whose AppImage still exists, or one the user edited, is left alone.
    let existing = home.path("Apps/Other.AppImage");
    fs::write(&existing, b"x").unwrap();
    let pinned = stale.replace("/gone/Shadowless-0.3.7.AppImage", existing.to_str().unwrap());
    fs::write(&entry, &pinned).unwrap();
    refresh_autostart(&places).unwrap();
    assert_eq!(fs::read_to_string(&entry).unwrap(), pinned);
    // The RC9 form (NotShowIn=Hyprland, paired with a hyprland.lua block) is normalised, keeping its existing target.
    fs::write(&entry, format!("{pinned}NotShowIn=Hyprland;\n")).unwrap();
    refresh_autostart(&places).unwrap();
    assert_eq!(fs::read_to_string(&entry).unwrap(), pinned);
    let custom = "[Desktop Entry]\nName=Shadowless\nExec=/usr/bin/env FOO=1 /gone/x --background\n";
    fs::write(&entry, custom).unwrap();
    refresh_autostart(&places).unwrap();
    assert_eq!(fs::read_to_string(&entry).unwrap(), custom);
    let edited = format!("{stale}Hidden=true\n");
    fs::write(&entry, &edited).unwrap();
    refresh_autostart(&places).unwrap();
    assert_eq!(fs::read_to_string(&entry).unwrap(), edited);
}

#[test]
fn development_launches_never_touch_the_production_identity() {
    let home = Home::new();
    let appimage = home.path("x.AppImage");
    fs::write(&appimage, b"x").unwrap();
    let places = home.places(Profile::Development, Some(&appimage));
    let spawn = Recorder::default();
    assert_eq!(run(&Invocation { verb: Verb::Show, background: false }, &places, &bundle(&home), &spawn), Outcome::Started);
    assert!(!home.path(".local/share/applications").exists());
    assert!(!home.path(".config/autostart").exists());
    assert!(places.layout.logs().starts_with(home.path(".local/state/shadowless-dev")));
}

#[test]
fn apprun_checks_dependencies_then_hands_the_0_3_options_to_the_launcher() {
    let home = Home::new();
    let bundle = home.path("bundle");
    let host = home.path("host-bin");
    let script = |path: &Path, body: &str| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    };
    script(&bundle.join("usr/engine/gpu-screen-recorder"), "exit 0");
    for tool in ["ffmpeg", "ffprobe", "pactl", "cat"] {
        script(&host.join(tool), "exit 0");
    }
    let record = home.path("launched");
    script(&bundle.join("usr/bin/shadowless-core"), &format!("printf '%s\\n' \"$@\" > '{}'", record.display()));
    let apprun = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../linux/packaging/AppRun");
    let run = |args: &[&str], path: &Path| {
        std::process::Command::new("/bin/sh")
            .arg(&apprun)
            .args(args)
            .env_clear()
            .env("APPDIR", &bundle)
            .env("PATH", path)
            .output()
            .unwrap()
    };
    let path = std::env::join_paths([host.as_path(), Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
    let ok = run(&["--background", "--save"], Path::new(&path));
    assert!(ok.status.success(), "{}", String::from_utf8_lossy(&ok.stderr));
    assert_eq!(fs::read_to_string(&record).unwrap(), "launch\n--background\n--save\n");

    // A missing engine tool stops before anything starts, with the 0.3 message.
    fs::remove_file(&record).unwrap();
    fs::remove_file(bundle.join("usr/engine/gpu-screen-recorder")).unwrap();
    let missing = run(&["--show"], Path::new(&path));
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("managed recording engine: gpu-screen-recorder"));
    assert!(!record.exists());
}

#[test]
fn launcher_leaves_occupied_socket_paths_untouched() {
    let home = Home::new();
    let places = home.places(Profile::Development, None);
    private_dir(&places.runtime).unwrap();
    fs::write(places.socket(), b"keep me").unwrap();
    let probe = alive(&places, Instant::now() + PROBE_TIMEOUT);
    assert!(matches!(probe, Err(error) if error.kind() == ErrorKind::PermissionDenied));
    struct CannotSpawn;
    impl Spawn for CannotSpawn {
        fn core(&self, _: &Bundle, _: &Places, _: File) -> io::Result<()> {
            Err(io::Error::other("unexpected spawn"))
        }
        fn app(&self, _: &Bundle, _: &Places, _: File) -> io::Result<()> {
            unreachable!()
        }
        fn overlay(&self, _: &Bundle, _: &Places, _: File) -> io::Result<()> {
            unreachable!()
        }
    }
    let spawn = CannotSpawn;
    let outcome = run(&parse(args(&["--show"])).unwrap(), &places, &bundle(&home), &spawn);
    assert!(matches!(outcome, Outcome::Refused(_)));
    assert_eq!(fs::read(places.socket()).unwrap(), b"keep me");
}

#[test]
fn launcher_rejects_insecure_runtime_base_before_startup() {
    let home = Home::new();
    let places = home.places(Profile::Development, None);
    fs::set_permissions(&places.legacy_runtime, fs::Permissions::from_mode(0o777)).unwrap();
    let outcome = run(&parse(args(&["--quit"])).unwrap(), &places, &bundle(&home), &Recorder::default());
    assert!(matches!(outcome, Outcome::Refused(reason) if reason.contains("runtime")));
}

#[test]
fn launcher_probe_deadline_expires_during_partial_reply() {
    let mut reads = 0;
    let error = read_reply(Instant::now() + Duration::from_millis(40), |chunk, remaining| {
        reads += 1;
        chunk[..5].copy_from_slice(b"caps ");
        std::thread::sleep(remaining);
        Ok(5)
    }).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::TimedOut);
    assert_eq!(reads, 1);
}

/// A Core that publishes its socket before tightening the mode, then accepts a probe but answers
/// only after the 500 ms probe timeout (startup work), like the real bind -> chmod -> build -> serve order.
struct SlowCore {
    started: Mutex<Vec<&'static str>>,
}

impl Spawn for SlowCore {
    fn core(&self, _: &Bundle, places: &Places, _: File) -> io::Result<()> {
        self.started.lock().unwrap().push("core");
        let socket = places.socket();
        fs::DirBuilder::new().recursive(true).mode(0o700).create(socket.parent().unwrap()).unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o755)).unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
            let mut first = true;
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                if std::mem::take(&mut first) {
                    std::thread::sleep(Duration::from_millis(800));
                    continue; // the first probe gets no reply: startup still running
                }
                let mut line = String::new();
                if BufReader::new(stream.try_clone().unwrap()).read_line(&mut line).is_ok() {
                    let _ = writeln!(stream, "{}", if line.trim_end() == "caps" { "caps {}" } else { "ok" });
                }
            }
        });
        Ok(())
    }
    fn app(&self, _: &Bundle, _: &Places, _: File) -> io::Result<()> {
        self.started.lock().unwrap().push("app");
        Ok(())
    }
    fn overlay(&self, _: &Bundle, _: &Places, _: File) -> io::Result<()> {
        self.started.lock().unwrap().push("overlay");
        Ok(())
    }
}

#[test]
fn cold_start_waits_for_a_core_that_is_still_starting() {
    let home = Home::new();
    let places = home.places(Profile::Production, None);
    let spawn = SlowCore { started: Mutex::new(Vec::new()) };
    assert_eq!(run(&Invocation { verb: Verb::Toggle, background: true }, &places, &bundle(&home), &spawn), Outcome::Started);
    assert_eq!(*spawn.started.lock().unwrap(), ["core", "app", "overlay"], "the resident app and overlay must still be spawned");
}

#[test]
fn a_busy_0_3_with_a_full_accept_queue_is_still_detected() {
    let home = Home::new();
    let places = home.places(Profile::Production, None);
    let socket = places.legacy_runtime.join("shadowless-linux.sock");
    // Backlog 0 and no accept: further connects fail with EAGAIN on a nonblocking socket.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    let listener = unsafe { <UnixListener as std::os::fd::FromRawFd>::from_raw_fd(fd) };
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as _;
    for (slot, &byte) in address.sun_path.iter_mut().zip(std::os::unix::ffi::OsStrExt::as_bytes(socket.as_os_str())) {
        *slot = byte as _;
    }
    let len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
    assert_eq!(unsafe { libc::bind(fd, (&address as *const libc::sockaddr_un).cast(), len) }, 0);
    assert_eq!(unsafe { libc::listen(fd, 0) }, 0);
    let mut held = Vec::new();
    loop {
        let stream = match connect(&socket, false) {
            Ok(stream) => stream,
            Err(error) => {
                assert_eq!(error.kind(), ErrorKind::WouldBlock, "the queue must fill: {error}");
                break;
            }
        };
        held.push(stream);
        assert!(held.len() < 64, "accept queue never filled");
    }
    assert!(running_legacy(&places.legacy_runtime).is_some(), "a busy 0.3 must not be mistaken for no 0.3");
    drop(listener);
}
