use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::TryRecvError;

pub(super) fn wait_for_state(
    supervisor: &EngineHostSupervisor,
    matches: impl Fn(&EngineHostState) -> bool,
) -> EngineHostState {
    let start = std::time::Instant::now();
    loop {
        let state = supervisor.state();
        if matches(&state) {
            return state;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "Last state: {state:?}"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

struct FakeSpawner {
    started: Sender<(u32, Sender<()>)>,
    stopped: Sender<u32>,
    pid: u32,
}

struct FakeHost {
    pid: u32,
    crash: Receiver<()>,
    stopped: Sender<u32>,
}

impl ProcessSpawner for FakeSpawner {
    type Process = FakeHost;

    fn spawn(&mut self) -> io::Result<FakeHost> {
        self.pid += 1;
        let (crash, crashed) = mpsc::channel();
        self.started.send((self.pid, crash)).unwrap();
        Ok(FakeHost {
            pid: self.pid,
            crash: crashed,
            stopped: self.stopped.clone(),
        })
    }
}

impl HostProcess for FakeHost {
    fn identity(&self) -> (u32, &str) {
        (self.pid, "fake")
    }

    fn check(&mut self) -> io::Result<()> {
        if self.crash.try_recv().is_ok() {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "Fake engine crashed",
            ))
        } else {
            Ok(())
        }
    }

    fn shutdown(&mut self) {
        self.stopped.send(self.pid).unwrap();
    }
}

#[test]
fn restart_budget_spans_successful_relaunches() {
    let (started, launches) = mpsc::channel();
    let (stopped, stops) = mpsc::channel();
    let now = Instant::now();
    let supervisor = EngineHostSupervisor::start_with(
        FakeSpawner {
            started,
            stopped,
            pid: 0,
        },
        RecoveryPolicy {
            max_attempts: 3,
            initial_delay: Duration::from_millis(50),
            max_delay: Duration::from_millis(75),
        },
        DEFAULT_STABLE_PERIOD,
        move || now,
    )
    .unwrap();

    let mut earliest = std::time::Instant::now();
    for expected_pid in 1..=4 {
        let (pid, crash) = launches.recv_timeout(Duration::from_secs(2)).unwrap();
        if expected_pid > 1 {
            assert!(std::time::Instant::now() >= earliest);
        }
        assert_eq!(pid, expected_pid);
        wait_for_state(
            &supervisor,
            |state| matches!(state, EngineHostState::Ready { pid: current, .. } if *current == pid),
        );
        earliest = std::time::Instant::now()
            + Duration::from_millis(if expected_pid == 1 { 50 } else { 75 });
        crash.send(()).unwrap();
    }
    let state = wait_for_state(&supervisor, |state| {
        matches!(state, EngineHostState::Failed { .. })
    });
    assert_eq!(
        state,
        EngineHostState::Failed {
            reason: "Fake engine crashed".into()
        }
    );
    supervisor.stop();
    assert!(matches!(
        launches.try_recv(),
        Err(TryRecvError::Disconnected)
    ));
    assert_eq!(stops.try_recv(), Err(TryRecvError::Disconnected));
}

#[test]
fn stable_ready_period_replenishes_the_restart_budget() {
    let (started, launches) = mpsc::channel();
    let (stopped, _stops) = mpsc::channel();
    let elapsed = Arc::new(AtomicU64::new(0));
    let clock = elapsed.clone();
    let start = Instant::now();
    let supervisor = EngineHostSupervisor::start_with(
        FakeSpawner {
            started,
            stopped,
            pid: 0,
        },
        RecoveryPolicy {
            max_attempts: 2,
            initial_delay: Duration::from_millis(100),
            max_delay: Duration::from_millis(200),
        },
        Duration::from_secs(30),
        move || start + Duration::from_secs(clock.load(Ordering::Relaxed)),
    )
    .unwrap();

    for (pid, (uptime, attempt)) in [(29, 1), (29, 2), (30, 1), (86_400, 1), (29, 2)]
        .into_iter()
        .enumerate()
    {
        let (host_pid, crash) = launches.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(host_pid as usize, pid + 1);
        wait_for_state(
            &supervisor,
            |state| matches!(state, EngineHostState::Ready { pid, .. } if *pid == host_pid),
        );
        elapsed.fetch_add(uptime, Ordering::Relaxed);
        crash.send(()).unwrap();
        wait_for_state(
            &supervisor,
            |state| matches!(state, EngineHostState::Restarting { attempt: actual, .. } if *actual == attempt),
        );
    }
    let (_, crash) = launches.recv_timeout(Duration::from_secs(2)).unwrap();
    crash.send(()).unwrap();
    wait_for_state(&supervisor, |state| {
        matches!(state, EngineHostState::Failed { .. })
    });
}

#[test]
fn drop_stops_active_host_and_cancels_pending_restart() {
    let policy = RecoveryPolicy {
        max_attempts: 1,
        initial_delay: Duration::from_secs(60),
        max_delay: Duration::from_secs(60),
    };
    for crash_before_stop in [false, true] {
        let (started, launches) = mpsc::channel();
        let (stopped, stops) = mpsc::channel();
        let supervisor = EngineHostSupervisor::start_with(
            FakeSpawner {
                started,
                stopped,
                pid: 0,
            },
            policy,
            DEFAULT_STABLE_PERIOD,
            Instant::now,
        )
        .unwrap();
        let (pid, crash) = launches.recv_timeout(Duration::from_secs(2)).unwrap();
        wait_for_state(&supervisor, |state| {
            matches!(state, EngineHostState::Ready { .. })
        });
        if crash_before_stop {
            crash.send(()).unwrap();
            wait_for_state(&supervisor, |state| {
                matches!(state, EngineHostState::Restarting { attempt: 1, .. })
            });
        }
        supervisor.stop();
        assert_eq!(stops.try_recv().ok(), (!crash_before_stop).then_some(pid));
        assert!(matches!(
            launches.try_recv(),
            Err(TryRecvError::Disconnected)
        ));
    }
}
