#![cfg(windows)]

use serde_json::json;
use shadowless_core_proto::{
    request, serve_with_engine_host, EngineHostConfig, EngineHostState, EngineHostSupervisor,
    MockBackend,
};
use std::env;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::process::{self, Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::Storage::FileSystem::{FILE_READ_DATA, FILE_WRITE_DATA, SYNCHRONIZE};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, TerminateProcess, WaitForSingleObject,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
};

const DLL_ENV: &str = "SHADOWLESS_ENGINE_HOST_DLL";
const OWNER_PIPE_ENV: &str = "SHADOWLESS_HOST_REAL_OWNER_PIPE";
const PID_REPORT: &str = "host-real-ready-pid=";
const READY_TIMEOUT: Duration = Duration::from_secs(15);
const EXIT_TIMEOUT_MS: u32 = 5_000;
const FORCED_EXIT: u32 = 42;

struct Host {
    dotnet: PathBuf,
    dll: PathBuf,
    pipe: String,
}

impl Host {
    fn from_env() -> Option<Self> {
        let Some(dll) = env::var_os(DLL_ENV) else {
            eprintln!("not run: SHADOWLESS_ENGINE_HOST_DLL unset");
            return None;
        };
        let dll = PathBuf::from(dll);
        assert!(
            dll.is_file(),
            "{DLL_ENV} must point to a built DLL: {dll:?}"
        );
        let dotnet = env::split_paths(&env::var_os("PATH").expect("PATH is unset"))
            .map(|dir| dir.join("dotnet.exe"))
            .find(|path| path.is_file())
            .expect("dotnet.exe not found on PATH");
        static NEXT_PIPE: AtomicUsize = AtomicUsize::new(0);
        Some(Self {
            dotnet,
            dll,
            pipe: format!(
                "shadowless-host-real-{}-{}",
                process::id(),
                NEXT_PIPE.fetch_add(1, Ordering::Relaxed)
            ),
        })
    }

    fn config(&self) -> EngineHostConfig {
        let mut config = EngineHostConfig::for_dotnet(&self.dotnet, &self.dll);
        config.pipe_name = Some(self.pipe.clone());
        config.startup_timeout = Duration::from_secs(10);
        config
    }

    fn supervise(&self, max_attempts: u32) -> EngineHostSupervisor {
        let mut config = self.config();
        config.recovery.max_attempts = max_attempts;
        EngineHostSupervisor::start(config).expect("start EngineHost supervisor")
    }
}

#[test]
fn replay_over_core_ipc_outlives_clients_and_publishes_one_final_path() {
    let Some(host) = Host::from_env() else {
        return;
    };
    let output = env::temp_dir().join(&host.pipe);
    let endpoint = PathBuf::from(format!(r"\\.\pipe\{}-core", host.pipe));
    let mut config = host.config();
    config.qa_fake_replay = true;
    config.organize_replays_by_game = true;
    config.replay_settings = json!({"outputDirectory": output});

    let (exited, exit) = mpsc::channel();
    let core_pipe = endpoint.clone();
    thread::spawn(move || {
        // Keep the mock's output separate to prove Core sends saves to the host.
        let mock_dir = output.join("unused-mock");
        let _ = exited.send(serve_with_engine_host(
            &core_pipe,
            Box::new(MockBackend::new(mock_dir)),
            config,
        ));
    });
    let fixture = ReplayCore {
        endpoint,
        output: env::temp_dir().join(host.pipe),
        exit,
    };
    assert!(fixture.command("caps").contains("game=true"));
    assert_eq!(fixture.command("start"), "ok");
    // Requests use one-shot clients. Capture must still be active after start's
    // client disappears, and the next subscriber sees the final routed file.
    let lines = fixture.subscribe();
    assert_eq!(lines.recv_timeout(READY_TIMEOUT).unwrap(), "ok");
    assert_eq!(fixture.command("save"), "ok");
    let deadline = Instant::now() + READY_TIMEOUT;
    let path = loop {
        let line = lines
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap();
        if let Some(path) = line.strip_prefix("event clip ") {
            break PathBuf::from(path);
        }
    };
    assert_eq!(
        path.parent().unwrap().canonicalize().unwrap(),
        fixture.output.join("fixture").canonicalize().unwrap()
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "Synthetic EngineHost replay fixture"
    );
    assert!(!fixture.output.join("unused-mock").exists());
    assert_eq!(fixture.command("stop"), "ok");
    assert!(fixture.command("save").contains("NotRunning"));
    assert_eq!(fixture.command("quit"), "bye");
    fixture.exit.recv_timeout(READY_TIMEOUT).unwrap().unwrap();
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        match lines.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(line) => assert!(
                !line.starts_with("event clip "),
                "duplicate completion: {line}"
            ),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("Core subscription did not close"),
        }
    }
}

struct ReplayCore {
    endpoint: PathBuf,
    output: PathBuf,
    exit: mpsc::Receiver<io::Result<u64>>,
}

impl ReplayCore {
    fn command(&self, command: &'static str) -> String {
        let (reply, result) = mpsc::channel();
        let endpoint = self.endpoint.clone();
        thread::spawn(move || {
            let deadline = Instant::now() + READY_TIMEOUT;
            let answer = loop {
                match request(&endpoint, command) {
                    Err(err)
                        if err.kind() == io::ErrorKind::NotFound && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(10));
                    }
                    result => break result,
                }
            };
            let _ = reply.send(answer);
        });
        result.recv_timeout(READY_TIMEOUT).unwrap().unwrap()
    }

    fn subscribe(&self) -> mpsc::Receiver<String> {
        let (events, lines) = mpsc::channel();
        let endpoint = self.endpoint.clone();
        thread::spawn(move || {
            let mut pipe = open_core_pipe(&endpoint).unwrap();
            writeln!(pipe, "subscribe").unwrap();
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                if events.send(line).is_err() {
                    break;
                }
            }
        });
        lines
    }
}

fn open_core_pipe(path: &Path) -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .access_mode(FILE_READ_DATA | FILE_WRITE_DATA | SYNCHRONIZE)
        .share_mode(0)
        .open(path)
}

impl Drop for ReplayCore {
    fn drop(&mut self) {
        if let Err(mpsc::TryRecvError::Empty) = self.exit.try_recv() {
            let endpoint = self.endpoint.clone();
            thread::spawn(move || {
                let _ = request(&endpoint, "quit");
            });
            let _ = self.exit.recv_timeout(READY_TIMEOUT);
        }
        let _ = std::fs::remove_dir_all(&self.output);
    }
}

#[test]
fn hello_caps_and_graceful_stop() {
    let Some(host) = Host::from_env() else {
        return;
    };
    let supervisor = host.supervise(0);
    let process = open_process(ready(&supervisor, None));
    let caps = supervisor.capabilities().expect("request EngineHost caps");
    // The fake engine has no native process-audio source, so it never reports processAudio; the OS rules add more fields.
    for (key, want) in [
        ("replay", json!(true)),
        ("recording", json!(true)),
        ("processAudio", json!(false)),
        ("tracks", json!(6)),
        ("audioFallback", json!("mixed")),
    ] {
        assert_eq!(caps[key], want, "caps.{key} in {caps}");
    }
    assert!(
        caps["os"].as_str().is_some_and(|os| os.starts_with("10.")),
        "caps.os in {caps}"
    );
    supervisor.stop();
    assert_eq!(exit_code(process.as_raw_handle()), 0);
}

#[test]
fn killed_host_is_replaced() {
    let Some(host) = Host::from_env() else {
        return;
    };
    let supervisor = host.supervise(1);
    let first_pid = ready(&supervisor, None);
    let first = open_process(first_pid);
    terminate(first.as_raw_handle());
    assert_eq!(exit_code(first.as_raw_handle()), FORCED_EXIT);

    let new_pid = ready(&supervisor, Some(first_pid));
    let replacement = open_process(new_pid);
    supervisor.stop();
    assert_eq!(exit_code(replacement.as_raw_handle()), 0);
}

#[test]
fn second_host_on_the_same_pipe_exits_with_code_three() {
    let Some(host) = Host::from_env() else {
        return;
    };
    let supervisor = host.supervise(0);
    let original = open_process(ready(&supervisor, None));
    let duplicate = TestChild::spawn(
        Command::new(&host.dotnet)
            .arg(&host.dll)
            .arg("--pipe")
            .arg(&host.pipe),
    );
    assert_eq!(exit_code(duplicate.0.as_raw_handle()), 3);
    assert!(supervisor.capabilities().is_ok());
    supervisor.stop();
    assert_eq!(exit_code(original.as_raw_handle()), 0);
}

#[test]
fn abrupt_core_exit_kills_the_host() {
    let Some(host) = Host::from_env() else {
        return;
    };
    let mut owner = TestChild::spawn(
        Command::new(env::current_exe().expect("locate integration test binary"))
            .args(["--ignored", "--exact", "core_owner", "--nocapture"])
            .env(OWNER_PIPE_ENV, &host.pipe)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped()),
    );
    let stdout = owner.0.stdout.take().expect("read Core fixture stdout");
    let (reported, report) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let line = line.expect("read Core fixture report");
            if let Some((_, pid)) = line.split_once(PID_REPORT) {
                let _ = reported.send(pid.parse().expect("parse reported EngineHost PID"));
                break;
            }
        }
    });
    let pid = report
        .recv_timeout(READY_TIMEOUT)
        .expect("Core fixture did not report a ready EngineHost PID");
    reader.join().expect("read Core fixture PID");
    let engine = open_process(pid);

    terminate(owner.0.as_raw_handle());
    assert_eq!(exit_code(owner.0.as_raw_handle()), FORCED_EXIT);
    // The parent holds a process handle only. The killed Core owned the EngineHost job.
    exit_code(engine.as_raw_handle());
}

#[test]
#[ignore = "subprocess for abrupt_core_exit_kills_the_host"]
fn core_owner() {
    let Ok(pipe) = env::var(OWNER_PIPE_ENV) else {
        return;
    };
    let mut host = Host::from_env().expect("Core fixture requires an EngineHost DLL");
    host.pipe = pipe;
    let supervisor = host.supervise(0);
    let pid = ready(&supervisor, None);
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{PID_REPORT}{pid}").expect("report ready EngineHost PID");
    stdout.flush().expect("flush EngineHost PID report");
    drop(stdout);
    // The parent leaves stdin open until it terminates this process.
    io::stdin().read(&mut [0]).expect("wait for test parent");
    supervisor.stop();
}

fn ready(supervisor: &EngineHostSupervisor, previous_pid: Option<u32>) -> u32 {
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        let state = supervisor.state();
        match state {
            EngineHostState::Ready { pid, engine } if Some(pid) != previous_pid => {
                assert_eq!(engine, "fake");
                return pid;
            }
            EngineHostState::Failed { reason } => panic!("EngineHost failed: {reason}"),
            _ => {}
        }
        assert!(Instant::now() < deadline, "Expected Ready, got {state:?}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn open_process(pid: u32) -> OwnedHandle {
    // SAFETY: OpenProcess returns a new handle that we own on success.
    let handle = unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
            0,
            pid,
        )
    };
    assert!(
        !handle.is_null(),
        "open EngineHost process {pid}: {}",
        io::Error::last_os_error()
    );
    // SAFETY: the non-null handle was returned by OpenProcess.
    unsafe { OwnedHandle::from_raw_handle(handle) }
}

fn terminate(handle: RawHandle) {
    // SAFETY: callers hold a live handle to a process started by this test.
    assert_ne!(
        unsafe { TerminateProcess(handle, FORCED_EXIT) },
        0,
        "terminate test process: {}",
        io::Error::last_os_error()
    );
}

fn exit_code(handle: RawHandle) -> u32 {
    let mut code = 0;
    // SAFETY: the process handle and exit code output remain live for both calls.
    unsafe {
        assert_eq!(
            WaitForSingleObject(handle, EXIT_TIMEOUT_MS),
            WAIT_OBJECT_0,
            "test process did not exit"
        );
        assert_ne!(GetExitCodeProcess(handle, &mut code), 0);
    }
    code
}

struct TestChild(Child);

impl TestChild {
    fn spawn(command: &mut Command) -> Self {
        Self(command.spawn().expect("start test subprocess"))
    }
}

impl Drop for TestChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
