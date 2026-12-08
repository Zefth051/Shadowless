use super::super::protocol::MAX_LINE_BYTES;
use super::super::tests::wait_for_state;
use super::super::EngineHostSupervisor;
use super::*;
use crate::ipc::windows::accept_engine_fixture;
use contracts::EngineHostState;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
use windows_sys::Win32::System::Threading::{
    OpenProcess, TerminateProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    PROCESS_TERMINATE,
};

const EXIT_TIMEOUT_MS: u32 = 5_000;

fn config(restarts: u32) -> EngineHostConfig {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let mut config = EngineHostConfig::new(std::env::current_exe().unwrap());
    config.pipe_name = Some(format!(
        "shadowless-host-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    config.recovery = RecoveryPolicy {
        max_attempts: restarts,
        initial_delay: Duration::from_millis(25),
        max_delay: Duration::from_millis(100),
    };
    config
}

fn spawner(config: EngineHostConfig, mode: &str) -> WindowsSpawner {
    WindowsSpawner::with_args(
        config,
        &format!(
            " --ignored --exact engine_host::windows::tests::fixture -- --fixture-mode {mode}"
        ),
    )
    .unwrap()
}

fn run(config: EngineHostConfig, mode: &str) -> EngineHostSupervisor {
    let policy = config.recovery;
    let stable_period = config.stable_period;
    EngineHostSupervisor::start_with(spawner(config, mode), policy, stable_period, Instant::now)
        .unwrap()
}

fn ready(supervisor: &EngineHostSupervisor, previous: u32) -> u32 {
    let state = wait_for_state(supervisor, |state| {
        matches!(state, EngineHostState::Ready { pid, .. } if *pid != previous)
            || matches!(state, EngineHostState::Failed { .. })
    });
    let EngineHostState::Ready { pid, engine } = state else {
        panic!("Expected ready host, got {state:?}");
    };
    assert_eq!(engine, "fake");
    pid
}

fn failed(supervisor: &EngineHostSupervisor, expected: &str) {
    let state = wait_for_state(supervisor, |state| {
        matches!(state, EngineHostState::Failed { .. })
    });
    let EngineHostState::Failed { reason } = state else {
        unreachable!();
    };
    assert!(
        reason.contains(expected),
        "{reason:?} should contain {expected:?}"
    );
}

fn open_process(pid: u32) -> OwnedHandle {
    // SAFETY: OpenProcess returns a new owned handle to the specified process.
    unsafe {
        owned(OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
            0,
            pid,
        ))
        .unwrap()
    }
}

fn wait_for_exit(process: &OwnedHandle) -> u32 {
    let mut code = 0;
    // SAFETY: the borrowed handle and the output pointer are live for both calls.
    unsafe {
        assert_eq!(
            WaitForSingleObject(process.as_raw_handle(), EXIT_TIMEOUT_MS),
            WAIT_OBJECT_0
        );
        assert_ne!(GetExitCodeProcess(process.as_raw_handle(), &mut code), 0);
    }
    code
}

fn wait_for_pipe(endpoint: &[u16]) {
    let deadline = Instant::now() + Duration::from_secs(8);
    // SAFETY: the validated, terminated endpoint lives throughout each call.
    while unsafe { WaitNamedPipeW(endpoint.as_ptr(), 1) } == 0 {
        assert!(Instant::now() < deadline, "Fixture never claimed its pipe");
        thread::sleep(CONNECT_RETRY);
    }
}

#[test]
fn hello_and_graceful_stop() {
    let supervisor = run(config(0), "normal");
    let child = open_process(ready(&supervisor, 0));
    supervisor.stop();
    assert_eq!(wait_for_exit(&child), 0);
}

#[test]
fn rejects_bad_or_missing_hello_replies() {
    for (mode, reason) in [
        ("version", "protocol version mismatch"),
        ("malformed", "Malformed EngineHost reply"),
        ("oversized", "exceeds 64 KiB"),
        ("silent", "timed out"),
    ] {
        let supervisor = run(config(0), mode);
        failed(&supervisor, reason);
    }
}

#[test]
fn exit_restarts_the_host_until_the_cap() {
    let supervisor = run(config(1), "normal");
    let mut previous_pid = 0;
    let mut exited = Vec::new();
    for _ in 0..2 {
        let pid = ready(&supervisor, previous_pid);
        let child = open_process(pid);
        // SAFETY: this is the fixture process obtained from the supervisor.
        assert_ne!(unsafe { TerminateProcess(child.as_raw_handle(), 42) }, 0);
        assert_eq!(wait_for_exit(&child), 42);
        previous_pid = pid;
        exited.push(child);
    }
    failed(&supervisor, "EngineHost exited (42)");
}

#[test]
fn detects_pipe_eof_while_the_process_is_alive() {
    let supervisor = run(config(0), "eof");
    failed(&supervisor, "EngineHost pipe lost");
}

#[test]
fn drop_kills_a_host_that_acknowledges_shutdown_but_keeps_running() {
    let mut config = config(0);
    config.shutdown_timeout = Duration::from_millis(500);
    let supervisor = run(config, "hang-after-bye");
    let child = open_process(ready(&supervisor, 0));
    drop(supervisor);
    wait_for_exit(&child);
}

#[test]
fn abrupt_core_exit_closes_the_hosts_job() {
    let owner = spawner(config(0), "core-owner");
    let core = owner.launch().unwrap();
    wait_for_pipe(&owner.endpoint);
    let mut pipe = connect_to_child(&owner.endpoint, core.pid).unwrap();
    pipe.set_deadline(Instant::now() + Duration::from_secs(5));
    let mut report = BufReader::new(pipe);
    let ready = read_event(&mut report).unwrap();
    let pid = u32::try_from(ready["pid"].as_u64().unwrap()).unwrap();
    let host = open_process(pid);

    // SAFETY: core.process belongs to the fixture Core that owns the host job.
    assert_ne!(
        unsafe { TerminateProcess(core.process.as_raw_handle(), 43) },
        0
    );
    assert_eq!(wait_for_exit(&core.process), 43);
    // The test still holds the outer job. Only the fixture Core owned the host's job.
    wait_for_exit(&host);
}

#[test]
fn rejects_a_host_listening_on_the_wrong_pipe() {
    let supervisor = run(config(0), "wrong-pipe");
    failed(&supervisor, "pipe did not become available");
}

#[test]
fn rejects_a_foreign_host_on_the_expected_pipe_before_hello() {
    let config = config(0);
    let foreign = spawner(config.clone(), "foreign");
    let child = foreign.launch().unwrap();
    wait_for_pipe(&foreign.endpoint);
    let supervisor = run(config, "wrong-pipe");
    failed(&supervisor, "pipe belongs to a different process");
    assert_eq!(wait_for_exit(&child.process), 0);
}

// The same test executable serves as the fake host in a separate process.
#[test]
#[ignore = "run as a subprocess by the EngineHost supervisor tests"]
fn fixture() {
    let args: Vec<_> = std::env::args().collect();
    let value = |flag| {
        args.windows(2)
            .find(|pair| pair[0] == flag)
            .map(|pair| pair[1].as_str())
            .unwrap()
    };
    let mode = value("--fixture-mode");
    let mut name = value("--pipe").to_owned();
    if mode == "core-owner" {
        let mut config = config(0);
        config.pipe_name = Some(format!("{name}-host"));
        let supervisor = run(config, "hang-after-bye");
        let pid = ready(&supervisor, 0);
        let mut report =
            accept_engine_fixture(&name, Instant::now() + Duration::from_secs(15)).unwrap();
        writeln!(report, r#"{{"pid":{pid}}}"#).unwrap();
        report.drain_fixture().unwrap();
        thread::sleep(Duration::from_secs(30));
        return;
    }
    if mode == "wrong-pipe" {
        name.push_str("-different");
    }
    let mut pipe = BufReader::new(
        accept_engine_fixture(&name, Instant::now() + Duration::from_secs(15)).unwrap(),
    );
    let hello = read_event(&mut pipe);
    if mode == "foreign" {
        assert_eq!(hello.unwrap_err().kind(), ErrorKind::UnexpectedEof);
        return;
    }
    assert_eq!(hello.unwrap(), json!({"cmd": "hello", "v": 1}));
    match mode {
        "silent" => thread::sleep(Duration::from_secs(30)),
        "malformed" => {
            pipe.get_mut().write_all(b"{broken}\n").unwrap();
            let _ = pipe.get_ref().drain_fixture();
        }
        "oversized" => {
            let oversized = vec![b' '; MAX_LINE_BYTES + 1];
            let _ = pipe.get_mut().write_all(&oversized);
            let _ = pipe.get_ref().drain_fixture();
        }
        _ => {
            let version = if mode == "version" { 2 } else { VERSION };
            writeln!(
                pipe.get_mut(),
                r#"{{"ev":"hello","v":{version},"engine":"fake","connection":1}}"#
            )
            .unwrap();
            pipe.get_ref().drain_fixture().unwrap();
            if mode == "eof" {
                drop(pipe);
                thread::sleep(Duration::from_secs(30));
            } else if mode != "version" {
                assert_eq!(read_event(&mut pipe).unwrap(), json!({"cmd": "shutdown"}));
                writeln!(pipe.get_mut(), r#"{{"ev":"bye"}}"#).unwrap();
                pipe.get_ref().drain_fixture().unwrap();
                if mode == "hang-after-bye" {
                    thread::sleep(Duration::from_secs(30));
                }
            }
        }
    }
}
