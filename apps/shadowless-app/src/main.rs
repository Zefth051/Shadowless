mod launch;
mod model;
#[cfg(feature = "mpv")]
mod player;
mod selftest;
mod worker;

use chrono::{DateTime, TimeDelta, Utc};
use model::{ClipFile, Dashboard};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::env;
use std::error::Error;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc::SyncSender;
use std::time::{Duration, UNIX_EPOCH};
use worker::{Command, EditorUpdate, Update, Worker};

slint::include_modules!();

fn main() -> ExitCode {
    let options = match launch::Options::parse(env::args_os().skip(1)) {
        Ok(options) => options,
        Err(err) => {
            eprintln!("{err}\n{}", launch::USAGE);
            return ExitCode::FAILURE;
        }
    };
    if options.help {
        println!("{}", launch::USAGE);
        return ExitCode::SUCCESS;
    }
    if options.selftest {
        return selftest::run();
    }
    match run(options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Shadowless: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(options: launch::Options) -> Result<(), Box<dyn Error>> {
    // Start and clean up the optional child outside the UI event loop.
    let (endpoint, _child) = match options.launch() {
        Ok((endpoint, child)) => (Ok(endpoint), child),
        Err(err) => (Err(format!("Could not launch Core: {err}")), None),
    };
    #[cfg(feature = "mpv")]
    slint::BackendSelector::new().renderer_name("femtovg".into()).select()?;
    let window = MainWindow::new()?;
    // The bundle is registered by the first component, so select the language after creating it.
    select_language();
    #[cfg(feature = "mpv")]
    let _player = player::attach(&window, options.clips_dir.clone());
    let _worker = start_worker(&window, endpoint, options.clips_dir)?;
    window.run()?;
    Ok(())
}

/// Language from `SHADOWLESS_LANG`, else `LANG` (`es_ES.UTF-8` -> `es`); English is the fallback.
fn select_language() {
    let tag = env::var("SHADOWLESS_LANG").or_else(|_| env::var("LANG")).unwrap_or_default();
    let lang = tag.split(['_', '.', '@']).next().unwrap_or("");
    if !lang.is_empty() && lang != "C" {
        if let Err(err) = slint::select_bundled_translation(lang) {
            eprintln!("Shadowless: language {lang} unavailable ({err:?}); using English");
        }
    }
}

fn start_worker(
    window: &MainWindow,
    endpoint: Result<PathBuf, String>,
    clips_dir: Option<PathBuf>,
) -> io::Result<Worker> {
    let weak = window.as_weak();
    Worker::start(endpoint, clips_dir, move |update| {
        let weak = weak.clone();
        slint::invoke_from_event_loop(move || {
            if let Some(window) = weak.upgrade() {
                apply_update(&window, update);
            }
        })
        .is_ok()
    })
}

fn apply_update(window: &MainWindow, update: Update) {
    match update {
        Update::Dashboard(dashboard) => apply_dashboard(window, dashboard),
        Update::Connected(dashboard, actions) => {
            bind_actions(window, actions);
            apply_dashboard(window, dashboard);
        }
        Update::ActionFinished(dashboard) => {
            apply_dashboard(window, dashboard);
            window.set_action_pending(false);
        }
        Update::Toast(text) => {
            let generation = window.get_toast_generation().wrapping_add(1);
            window.set_toast_generation(generation);
            window.set_toast(text.into());
            let weak = window.as_weak();
            slint::Timer::single_shot(Duration::from_secs(3), move || {
                if let Some(window) = weak.upgrade() {
                    if window.get_toast_generation() == generation {
                        window.set_toast("".into());
                    }
                }
            });
        }
        Update::Editor(update) => match update {
            EditorUpdate::Probed { duration_ms, audio_tracks } => {
                window.set_editor_duration_ms(i32::try_from(duration_ms).unwrap_or(i32::MAX));
                window.set_editor_start_ms(0.0);
                window.set_editor_end_ms(duration_ms as f32);
                window.set_editor_audio_tracks(i32::try_from(audio_tracks).unwrap_or(0));
                window.set_editor_status("".into());
            }
            EditorUpdate::Progress(pct) => {
                window.set_editor_busy(true);
                window.set_editor_progress(i32::from(pct));
            }
            EditorUpdate::Done(name) => {
                window.set_editor_busy(false);
                window.set_editor_progress(100);
                window.set_editor_status(format!("{} {name}", "Saved as").into());
            }
            EditorUpdate::Failed(reason) => {
                window.set_editor_busy(false);
                window.set_editor_progress(0);
                window.set_editor_status(format!("{} {reason}", "Trim failed:").into());
            }
        },
        Update::Settings(pairs) => {
            for (key, value) in pairs {
                match key.as_str() {
                    "mic" => window.set_setting_mic(value == "on"),
                    "replay_secs" => window.set_setting_replay_secs(value.parse().unwrap_or(30)),
                    "codec" => window.set_setting_codec(value.into()),
                    "fps" => window.set_setting_fps(value.into()),
                    _ => {}
                }
            }
        }
        Update::Clips(clips, message) => {
            window.set_clips(ModelRc::new(VecModel::from(
                clips.into_iter().map(clip_row).collect::<Vec<_>>(),
            )));
            window.set_clips_message(message.into());
        }
    }
}

fn apply_dashboard(window: &MainWindow, dashboard: Dashboard) {
    if dashboard.connection != model::Connection::Connected {
        window.set_action_pending(false);
    }
    window.set_connection(dashboard.connection.text().into());
    window.set_replay(dashboard.replay);
    window.set_recording(dashboard.recording);
    window.set_caps_summary(dashboard.caps_summary().into());
    window.set_error_text(dashboard.error.into());
    window.set_last_event(
        dashboard
            .last_event
            .as_deref()
            .unwrap_or("Waiting for Core events")
            .into(),
    );
}

fn bind_actions(window: &MainWindow, actions: SyncSender<Command>) {
    let setting_actions = actions.clone();
    let (probe_actions, trim_actions, cancel_actions) =
        (actions.clone(), actions.clone(), actions.clone());
    let delete_actions = actions.clone();
    let weak = window.as_weak();
    window.on_action(move |action| {
        if let Some(window) = weak.upgrade() {
            if !window.get_action_pending() && window.get_connection() == "Connected" {
                send_command(&window, &actions, Command::Action(action));
            }
        }
    });
    let weak = window.as_weak();
    window.on_delete_clip(move |name| {
        if let Some(window) = weak.upgrade() {
            if !window.get_action_pending() && window.get_connection() == "Connected" {
                send_command(&window, &delete_actions, Command::Delete(name.to_string()));
            }
        }
    });
    let weak = window.as_weak();
    window.on_open_editor(move |name| {
        if let Some(window) = weak.upgrade() {
            window.set_editor_name(name.clone());
            window.set_editor_duration_ms(0);
            window.set_editor_progress(0);
            window.set_editor_busy(false);
            window.set_editor_status("".into());
            window.set_page("editor".into());
            if !window.get_action_pending() && window.get_connection() == "Connected" {
                send_command(&window, &probe_actions, Command::Probe(name.to_string()));
            }
        }
    });
    let weak = window.as_weak();
    window.on_export_trim(move |name, start, end, audio| {
        if let Some(window) = weak.upgrade() {
            if !window.get_action_pending() && window.get_connection() == "Connected" {
                window.set_editor_busy(true);
                window.set_editor_progress(0);
                window.set_editor_status("".into());
                send_command(
                    &window,
                    &trim_actions,
                    Command::Trim {
                        name: name.to_string(),
                        start_ms: start.max(0.0) as u64,
                        end_ms: end.max(0.0) as u64,
                        audio,
                    },
                );
            }
        }
    });
    let weak = window.as_weak();
    window.on_cancel_trim(move || {
        if let Some(window) = weak.upgrade() {
            // Cancel must work while a trim runs; the command slot may be busy, so retry later is up to the user.
            let _ = cancel_actions.try_send(Command::CancelTrim);
            window.set_editor_status("Cancelling…".into());
        }
    });
    let weak = window.as_weak();
    window.on_change_setting(move |key, value| {
        if let Some(window) = weak.upgrade() {
            if !window.get_action_pending() && window.get_connection() == "Connected" {
                send_command(
                    &window,
                    &setting_actions,
                    Command::Setting(key.to_string(), value.to_string()),
                );
            }
        }
    });
}

fn send_command(window: &MainWindow, actions: &SyncSender<Command>, command: Command) {
    match actions.try_send(command) {
        Ok(()) => window.set_action_pending(true),
        Err(err) => {
            window.set_error_text(format!("Could not send command to Core: {err}").into())
        }
    }
}

fn clip_row(file: ClipFile) -> Clip {
    let name = file.path.file_name().unwrap_or(file.path.as_os_str());
    let delta = match file.modified.duration_since(UNIX_EPOCH) {
        Ok(duration) => TimeDelta::from_std(duration),
        Err(err) => TimeDelta::from_std(err.duration()).map(|delta| -delta),
    };
    let modified = delta
        .ok()
        .and_then(|delta| DateTime::<Utc>::UNIX_EPOCH.checked_add_signed(delta))
        .map_or_else(
            || "Unknown".into(),
            |date| date.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
        );
    Clip {
        name: name.to_string_lossy().as_ref().into(),
        size: format!("{} B", file.bytes).into(),
        modified: modified.into(),
    }
}
