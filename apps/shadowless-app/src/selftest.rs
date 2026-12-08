use crate::{launch::Runtime, start_worker, Action, MainWindow};
use i_slint_backend_testing::{TestingBackend, TestingBackendOptions};
use shadowless_client::Client;
use shadowless_core_proto::{serve, MockBackend};
use slint::{ComponentHandle, Timer, TimerMode};
use std::cell::RefCell;
use std::error::Error;
use std::io;
use std::process::ExitCode;
use std::rc::Rc;
use std::thread;
use std::time::{Duration, Instant};

const EXPECTED: [&str; 6] = ["Connected", "Replaying", "ClipSaved", "Stopped", "SettingChanged", "SettingPersisted"];

pub fn run() -> ExitCode {
    let observed = Rc::new(RefCell::new(Vec::new()));
    let result = exercise(observed.clone());
    let observed = observed.borrow();
    let ok = result.is_ok() && observed.as_slice() == EXPECTED;
    let error = result.err().map(|err| err.to_string());
    println!(
        "{}",
        serde_json::json!({ "ok": ok, "observed": *observed, "error": error })
    );
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn exercise(observed: Rc<RefCell<Vec<&'static str>>>) -> Result<(), Box<dyn Error>> {
    slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
        threading: true,
        renderer_name: Some("software".into()),
        ..Default::default()
    })))?;
    let window = MainWindow::new()?;
    let runtime = Runtime::new()?;
    let (endpoint, clips_dir) = (runtime.endpoint.clone(), runtime.path().to_owned());
    let server = thread::Builder::new()
        .name("shadowless-mock-core".into())
        .spawn(move || serve(&endpoint, Box::new(MockBackend::new(clips_dir))))?;
    let worker = start_worker(
        &window,
        Ok(runtime.endpoint.clone()),
        Some(runtime.path().into()),
    )?;

    let timer = Timer::default();
    let weak = window.as_weak();
    let trace = observed.clone();
    let deadline = Instant::now() + Duration::from_secs(8);
    timer.start(TimerMode::Repeated, Duration::from_millis(20), move || {
        let Some(window) = weak.upgrade() else { return };
        if Instant::now() >= deadline || trace.borrow().len() == EXPECTED.len() {
            let _ = slint::quit_event_loop();
            return;
        }
        if window.get_connection() != "Connected"
            || window.get_action_pending()
            || !window.get_error_text().is_empty()
        {
            return;
        }
        let mut trace = trace.borrow_mut();
        let (state, next) = match trace.len() {
            0 if !window.get_replay()
                && !window.get_recording()
                && window
                    .get_caps_summary()
                    .contains("Dynamic audio tracks · 6") =>
            {
                ("Connected", Some(Action::StartReplay))
            }
            1 if window.get_replay() && window.get_last_event() == "Replay started" => {
                ("Replaying", Some(Action::SaveClip))
            }
            2 if window.get_replay() && window.get_toast() == "Clip saved · clip-1.mp4" => {
                ("ClipSaved", Some(Action::Stop))
            }
            3 if !window.get_replay()
                && !window.get_recording()
                && window.get_last_event() == "Replay stopped" =>
            {
                trace.push("Stopped");
                window.invoke_change_setting("mic".into(), "on".into());
                window.set_action_pending(true);
                return;
            }
            4 if window.get_setting_mic() => {
                window.invoke_change_setting("replay_secs".into(), "45".into());
                window.set_action_pending(true);
                ("SettingChanged", None)
            }
            5 if window.get_setting_replay_secs() == 45 => ("SettingPersisted", None),
            _ => return,
        };
        trace.push(state);
        if let Some(action) = next {
            window.invoke_action(action);
        }
    });
    // Use the same callbacks and UI updates as the desktop app, with no call to show().
    slint::run_event_loop_until_quit()?;
    drop(worker);
    if observed.borrow().as_slice() != EXPECTED {
        if server.is_finished() {
            let result = server
                .join()
                .map_err(|_| io::Error::other("Mock Core thread panicked"))?;
            return Err(io::Error::other(format!("Mock Core exited early: {result:?}")).into());
        }
        return Err(io::Error::other(format!(
            "Timed out waiting for mock Core states ({}; {}; {})",
            window.get_connection(),
            window.get_last_event(),
            window.get_error_text()
        ))
        .into());
    }

    let reply = Client::connect(&runtime.endpoint)?.request("quit")?;
    if reply != "bye" {
        return Err(
            io::Error::other(format!("Unexpected mock Core shutdown reply: {reply}")).into(),
        );
    }
    server
        .join()
        .map_err(|_| io::Error::other("Mock Core thread panicked"))??;
    Ok(())
}
