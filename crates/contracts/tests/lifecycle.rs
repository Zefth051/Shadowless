use shadowless_capture_contracts::*;
use std::num::NonZeroU8;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, SystemTime};

const EXPECT_EVENT_WITHIN: Duration = Duration::from_secs(2);
const CRASH: BackendError = BackendError::EngineCrashed { code: 137 };

fn next(events: &mpsc::Receiver<Event>) -> Event {
    events.recv_timeout(EXPECT_EVENT_WITHIN).unwrap()
}

fn state(events: &mpsc::Receiver<Event>, expected: State) {
    assert_eq!(next(events), Event::StateChanged(expected));
}

fn policy(max_attempts: u32) -> RecoveryPolicy {
    RecoveryPolicy {
        max_attempts,
        initial_delay: Duration::from_millis(5),
        max_delay: Duration::from_millis(20),
    }
}

fn app_track(number: u8) -> AudioPlan {
    AudioPlan::Tracks(vec![AudioTrack {
        number: NonZeroU8::new(number).unwrap(),
        role: TrackRole::Application(AppIdentity("game.exe".into())),
    }])
}

#[test]
fn save_before_start_returns_not_running() {
    let mut backend = ObsLike::new(22631, "clips");
    assert_eq!(backend.save_clip(), Err(BackendError::NotRunning));
    let supervisor = Supervisor::new(backend, policy(3));
    assert_eq!(supervisor.save_clip(), Err(BackendError::NotRunning));
}

#[test]
fn windows_10_starts_with_mixed_audio_and_preserves_the_saved_plan() {
    let obs = ObsLike::new(19045, "clips");
    let saved = app_track(2);
    assert_eq!(
        saved.resolve(&obs.capabilities()),
        Err(Degraded {
            to: AudioPlan::Mixed,
            reason: AudioDegradation::PerAppUnavailable,
        })
    );

    let supervisor = Supervisor::new(obs, policy(3));
    let events = supervisor.subscribe();
    state(&events, State::Stopped);
    assert_eq!(supervisor.start(CaptureMode::Replay, saved.clone()), Ok(()));
    state(&events, State::Starting);
    assert_eq!(
        next(&events),
        Event::AudioDegraded {
            reason: AudioDegradation::PerAppUnavailable,
        }
    );
    state(&events, State::Replaying);
    assert_eq!(saved, app_track(2));
    assert_eq!(supervisor.save_clip(), Ok(()));
}

#[test]
fn obs_track_limit_applies_to_sparse_tracks() {
    let obs = ObsLike::new(20348, "clips");
    assert_eq!(app_track(6).resolve(&obs.capabilities()), Ok(app_track(6)));
    assert_eq!(
        app_track(7).resolve(&obs.capabilities()),
        Err(Degraded {
            to: AudioPlan::Mixed,
            reason: AudioDegradation::TrackLimit { max: 6 },
        })
    );

    let (gsr, _) = GsrLike::new("clips");
    assert_eq!(app_track(7).resolve(&gsr.capabilities()), Ok(app_track(7)));
}

#[test]
fn gsr_start_requests_permission_and_can_be_retried_after_grant() {
    let (gsr, faults) = GsrLike::new("clips");
    let supervisor = Supervisor::new(gsr, policy(3));
    let events = supervisor.subscribe();
    state(&events, State::Stopped);
    assert_eq!(
        supervisor.start(CaptureMode::Replay, AudioPlan::Mixed),
        Err(BackendError::PermissionRequired(PermissionKind::Kms))
    );
    state(&events, State::Starting);
    state(&events, State::Stopped);

    faults.grant_kms();
    assert_eq!(
        supervisor.start(CaptureMode::Replay, AudioPlan::Mixed),
        Ok(())
    );
    state(&events, State::Starting);
    state(&events, State::Replaying);
}

#[test]
fn replay_crash_recovers_and_publishes_ordered_states() {
    let (gsr, faults) = GsrLike::new("clips");
    faults.grant_kms();
    let supervisor = Supervisor::new(gsr, policy(3));
    let events = supervisor.subscribe();
    state(&events, State::Stopped);
    supervisor
        .start(CaptureMode::Replay, AudioPlan::Mixed)
        .unwrap();
    state(&events, State::Starting);
    state(&events, State::Replaying);

    assert!(faults.crash(137));
    state(&events, State::Recovering);
    state(&events, State::Replaying);
    assert_eq!(supervisor.save_clip(), Ok(()));
    assert!(matches!(next(&events), Event::ClipSaved { .. }));
}

#[test]
fn portal_recovery_waits_for_the_overlay_and_ignores_stale_permission() {
    let (gsr, faults) = GsrLike::new("clips");
    faults.grant_kms();
    let supervisor = Supervisor::new(gsr, policy(3));
    let events = supervisor.subscribe();
    state(&events, State::Stopped);
    supervisor
        .start_with_dialog(CaptureMode::Replay, AudioPlan::Mixed, CaptureConfig::default())
        .unwrap()
        .recv_timeout(EXPECT_EVENT_WITHIN)
        .unwrap()
        .unwrap();
    state(&events, State::Starting);
    state(&events, State::Replaying);

    assert!(faults.crash(137));
    state(&events, State::Recovering);
    let Event::DialogRecoveryReady(generation) = next(&events) else {
        panic!("the portal retry must wait for the overlay");
    };
    assert_eq!(
        supervisor.finish_dialog_recovery(generation + 1, true).unwrap().recv().unwrap(),
        Err(BackendError::NotRunning),
    );
    assert_eq!(supervisor.state(), State::Recovering);
    supervisor.finish_dialog_recovery(generation, true).unwrap()
        .recv_timeout(EXPECT_EVENT_WITHIN).unwrap().unwrap();
    state(&events, State::Replaying);
}

#[test]
fn crash_loop_stops_after_the_restart_budget() {
    let (gsr, faults) = GsrLike::new("clips");
    faults.grant_kms();
    let supervisor = Supervisor::new(gsr, policy(3));
    supervisor
        .start(CaptureMode::Replay, AudioPlan::Mixed)
        .unwrap();
    let events = supervisor.subscribe();
    state(&events, State::Replaying);

    // Two relaunches crash during startup. The third relaunch comes up and
    // then crashes, so restarting successfully must not reset the budget.
    faults.crash_next_starts(2, 137);
    assert!(faults.crash(137));
    state(&events, State::Recovering);
    state(&events, State::Replaying);
    assert!(faults.crash(137));
    state(&events, State::Failed);
    assert_eq!(next(&events), Event::Failed(CRASH));
    assert_eq!(supervisor.save_clip(), Err(BackendError::NotRunning));
    assert_eq!(
        events.recv_timeout(Duration::from_millis(50)),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
}

#[test]
fn backend_keeps_saving_clips_without_ui_subscribers() {
    let obs = ObsLike::new(22631, "clips");
    let supervisor = Supervisor::new(obs, policy(3));
    let ui = supervisor.subscribe();
    supervisor
        .start(CaptureMode::Replay, AudioPlan::Mixed)
        .unwrap();
    state(&ui, State::Stopped);
    state(&ui, State::Starting);
    state(&ui, State::Replaying);
    drop(ui);

    assert_eq!(supervisor.save_clip(), Ok(()));
    let replacement_ui = supervisor.subscribe();
    state(&replacement_ui, State::Replaying);
    assert_eq!(supervisor.save_clip(), Ok(()));
    let Event::ClipSaved { path, ts } = next(&replacement_ui) else {
        panic!("expected a clip event for the replacement subscriber");
    };
    assert!(path.ends_with("clip-2.mp4"));
    assert!(ts >= SystemTime::UNIX_EPOCH);
}

#[test]
fn save_during_backoff_returns_not_running_before_the_retry() {
    let (gsr, faults) = GsrLike::new("clips");
    faults.grant_kms();
    let delay = Duration::from_secs(30);
    let supervisor = Arc::new(Supervisor::new(
        gsr,
        RecoveryPolicy {
            max_attempts: 1,
            initial_delay: delay,
            max_delay: delay,
        },
    ));
    supervisor
        .start(CaptureMode::Replay, AudioPlan::Mixed)
        .unwrap();
    let events = supervisor.subscribe();
    state(&events, State::Replaying);
    assert!(faults.crash(137));
    state(&events, State::Recovering);

    let (send, result) = mpsc::channel();
    let client = Arc::clone(&supervisor);
    thread::spawn(move || {
        send.send(client.save_clip()).unwrap();
        send.send(client.stop()).unwrap();
    });
    assert_eq!(
        result.recv_timeout(EXPECT_EVENT_WITHIN).unwrap(),
        Err(BackendError::NotRunning)
    );

    assert_eq!(result.recv_timeout(EXPECT_EVENT_WITHIN).unwrap(), Ok(()));
    state(&events, State::Stopped);
}

#[test]
fn combined_mode_starts_by_enabling_replay() {
    let obs = ObsLike::new(22631, "clips");
    let supervisor = Supervisor::new(obs, policy(3));
    let events = supervisor.subscribe();
    supervisor
        .start(CaptureMode::RecordingWithReplay, AudioPlan::Mixed)
        .unwrap();
    state(&events, State::Stopped);
    state(&events, State::Starting);
    state(&events, State::Replaying);
    assert!(supervisor.capture_state().unwrap().replay_active);
    assert!(!supervisor.capture_state().unwrap().recording_active);
    assert_eq!(supervisor.save_clip(), Ok(()));
    assert!(matches!(next(&events), Event::ClipSaved { .. }));
}

/// What the native Windows engine does when its capture thread gives up or panics.
#[test]
fn a_final_engine_error_leaves_replay_at_once_and_save_says_not_running() {
    struct Engine(mpsc::Sender<EventSink>);
    impl CaptureBackend for Engine {
        fn capabilities(&self) -> Capabilities { Capabilities::default() }
        fn start(&mut self, _: CaptureMode, _: &AudioPlan) -> Result<(), BackendError> { Ok(()) }
        fn save_clip(&mut self) -> Result<(), BackendError> { Ok(()) }
        fn stop(&mut self) {}
        fn events(&mut self, sink: EventSink) { let _ = self.0.send(sink); }
    }

    let (tx, rx) = mpsc::channel();
    let supervisor = Supervisor::new(Engine(tx), policy(3));
    let events = supervisor.subscribe();
    state(&events, State::Stopped);
    assert_eq!(supervisor.start(CaptureMode::Replay, AudioPlan::Mixed), Ok(()));
    state(&events, State::Starting);
    state(&events, State::Replaying);

    let sink = rx.recv_timeout(EXPECT_EVENT_WITHIN).unwrap();
    let error = BackendError::Transient("capture thread panicked: test".into());
    sink(Event::Failed(error.clone()));
    state(&events, State::Failed);
    assert_eq!(next(&events), Event::Failed(error));
    assert!(!supervisor.capture_state().unwrap().replay_active);
    assert_eq!(supervisor.save_clip(), Err(BackendError::NotRunning));
}
