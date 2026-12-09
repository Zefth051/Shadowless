#[cfg(feature = "layer")]
mod layer_host;
#[cfg(feature = "layer")]
mod monitors;
mod editor_markers;
mod media_jobs;
mod recovery_ui;
mod i18n;
mod keys;
mod launch;
mod model;
#[cfg(feature = "mpv")]
mod player;
mod ui_state;
mod video_geometry;
mod language;
mod selftest;
mod staging;
mod worker;
mod audio_groups;
mod editor_audio;
#[cfg_attr(not(feature = "layer"), allow(dead_code))]
mod editor_session;
mod win_capture;

use chrono::{DateTime, TimeDelta, Utc};
use model::{ClipFile, Dashboard};
use slint::Model as _;
use slint::{ComponentHandle, ModelRc, VecModel};
use std::env;
use std::error::Error;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc::SyncSender;
use std::time::{Duration, UNIX_EPOCH};
use shadowless_client::{escape_setting, AudioDevices};
use std::cell::RefCell;
use worker::{Command, EditorUpdate, Update, Worker};

slint::include_modules!();

#[cfg(feature = "layer")]
thread_local! { static RESIDENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }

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
    // The desktop (winit) backend is only selected for the windowed mode; the layer host installs its own platform.
    #[cfg(all(feature = "mpv", feature = "layer"))]
    if !options.layer { slint::BackendSelector::new().renderer_name("femtovg".into()).select()?; }
    #[cfg(all(feature = "mpv", not(feature = "layer")))]
    slint::BackendSelector::new().renderer_name("femtovg".into()).select()?;
    #[cfg(feature = "layer")]
    let layer_hooks = if options.layer { Some(layer_host::install()?) } else { None };
    let window = MainWindow::new()?;
    #[cfg(feature = "layer")]
    if let Some(hooks) = layer_hooks {
        let weak = window.as_weak();
        // Escape closes the overlay unless the UI is somewhere Escape means "go back" (editor, full screen).
        *hooks.escape.borrow_mut() = Some(Box::new(move || weak.upgrade().is_some_and(|w| w.get_page() == "editor")));
        // Whatever closed the surface, Core must learn it so the next hotkey press opens the dashboard again.
        let weak_hidden = window.as_weak();
        *hooks.hidden.borrow_mut() = Some(Box::new(move || {
            // Hiding only parks an open editing session (trim, zoom, panels, audio gains, export profile stay in the
            // editor page; Core keeps any export running). Everything that only made sense on screen ends: playback
            // stops and the player's GL resources are released, gallery requests are made obsolete. Without a session
            // the next opening starts from the dashboard.
            if let Some(w) = weak_hidden.upgrade() {
                let parked = park_session(&w);
                if !parked { CLIP_GENERATION.with(|g| g.set(g.get() + 1)); }
                player::OVERLAY_HIDDEN.with(|h| h.set(true));
                w.invoke_leave_player();
                player::OVERLAY_HIDDEN.with(|h| h.set(false));
                w.invoke_gallery_cancel();
                if parked { w.set_paused(true); } else { w.set_page("dashboard".into()); }
            }
            if let Some(actions) = staging::current_actions() { let _ = actions.try_send(worker::Command::OverlayClosed); }
        }));
        let weak = window.as_weak();
        window.on_hide_overlay(move || { if let Some(w) = weak.upgrade() { let _ = w.hide(); } });
    }
    // The bundle is registered by the first component, so select the language after creating it.
    select_language(&window);
    // Development aid for screenshots in a headless compositor: `SHADOWLESS_DEBUG_PAGE=settings|overlays|player:<clip>|editor:<clip>`.
    if let Ok(page) = std::env::var("SHADOWLESS_DEBUG_PAGE") {
        match page.split_once(':') {
            Some(("player", clip)) => {
                window.set_current_name(clip.into());
                window.set_page("player".into());
                let (weak, clip) = (window.as_weak(), clip.to_owned());
                slint::Timer::single_shot(Duration::from_millis(800), move || if let Some(w) = weak.upgrade() { w.invoke_open_clip(clip.as_str().into()); });
            }
            Some(("editor", clip)) => {
                let (weak, clip) = (window.as_weak(), clip.to_owned());
                slint::Timer::single_shot(Duration::from_millis(800), move || if let Some(w) = weak.upgrade() { w.invoke_open_editor(clip.as_str().into()); });
            }
            Some(("editor-export", clip)) => {
                // Capture aid: runs the editor export through the real UI callback (H.264, 720p, merged audio, 2 s to 9 s).
                let (weak, clip) = (window.as_weak(), clip.to_owned());
                slint::Timer::single_shot(Duration::from_millis(800), { let (weak, clip) = (weak.clone(), clip.clone()); move || if let Some(w) = weak.upgrade() { w.invoke_open_editor(clip.as_str().into()); } });
                slint::Timer::single_shot(Duration::from_millis(5000), move || if let Some(w) = weak.upgrade() {
                    w.set_editor_out_vcodec(1); w.set_editor_out_height(2); w.set_editor_out_merge(true); 
                    w.invoke_export_trim(clip.as_str().into(), 2000.0, 9000.0, false);
                });
            }
            Some((mode @ ("editor-save" | "editor-space" | "editor-recovery"), clip)) => {
                // Layout capture aid: synthetic fixtures (NOT Core data) for the dialogs that Core does not serve yet.
                let (weak, clip, mode) = (window.as_weak(), clip.to_owned(), mode.to_owned());
                slint::Timer::single_shot(Duration::from_millis(800), { let (weak, clip) = (weak.clone(), clip.clone()); move || if let Some(w) = weak.upgrade() { w.invoke_open_editor(clip.as_str().into()); } });
                slint::Timer::single_shot(Duration::from_millis(4500), move || if let Some(w) = weak.upgrade() {
                    w.set_save_summary("0:02 → 0:09 · 3 audio tracks · synthetic fixture".into());
                    w.set_save_chapters_note("2 of 3 chapters are kept".into());
                    w.set_recovery_retention("Kept 24 h".into());
                    w.set_recovery_usage("2 versions · 3.6 GB".into());
                    w.set_recovery_entries(ModelRc::new(VecModel::from(vec![
                        RecoveryEntry { id: "a".into(), name: "Recording_demo.mp4".into(), size: "1.8 GB".into(), when: "2 h ago".into(), expires: "expires in 22 h".into(), replaced_by: "Recording_demo.mp4".into(), duration: "".into(), thumb: Default::default(), has_thumb: false },
                        RecoveryEntry { id: "b".into(), name: "Boss_fight.mp4".into(), size: "1.8 GB".into(), when: "yesterday".into(), expires: "expires in 3 h".into(), replaced_by: "".into(), duration: "".into(), thumb: Default::default(), has_thumb: false },
                    ])));
                    match mode.as_str() {
                        "editor-recovery" => w.set_recovery_open(true),
                        "editor-space" => { w.set_save_new_fits(false); w.set_save_new_space_text("Not even a new file fits: 1.8 GB needed, 1.1 GB free. Free space first.".into()); w.set_save_insufficient(true); w.set_save_space_text("3.6 GB needed, 2.1 GB free.".into()); w.set_save_dialog_open(true); }
                        _ => w.set_save_dialog_open(true),
                    }
                });
            }
            _ => window.set_page(page.as_str().into()),
        }
    }
    #[cfg(feature = "mpv")]
    let _player = player::attach(&window, options.clips_dir.clone(), endpoint.as_ref().ok().cloned());
    let _worker = start_worker(&window, endpoint, options.clips_dir)?;
    #[cfg(feature = "layer")]
    if options.layer && options.resident {
        // Resident dashboard: no window until Core's interactive flag turns on; the process outlives each presentation.
        RESIDENT.with(|r| r.set(true));
        slint::run_event_loop_until_quit()?;
        return Ok(());
    }
    window.run()?;
    Ok(())
}

/// Initial UI language (see `language::initial`); English is the fallback.
fn select_language(window: &MainWindow) {
    let code = language::initial();
    if let Err(err) = slint::select_bundled_translation(code) {
        eprintln!("Shadowless: language {code} unavailable ({err:?}); using English");
    }
    window.set_language(code.into());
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

/// Translated text for a message composed in Rust (verbatim when unknown).
fn localize(window: &MainWindow, text: &str) -> slint::SharedString {
    let tr = window.global::<Tr>();
    let Some((key, args)) = i18n::classify(text) else { return text.into() };
    let arg = |i: usize| args.get(i).map_or_else(Default::default, |a| {
        // A few arguments are themselves translatable labels.
        tr.invoke_message(a.as_str().into(), a.as_str().into(), "".into())
    });
    let (a, b) = match key {
        "Could not {}: {}" => (arg(0), args[1].as_str().into()),
        _ => (args.first().map_or_else(Default::default, |a| a.as_str().into()), "".into()),
    };
    tr.invoke_message(key.into(), a, b)
}

fn localize_caps(window: &MainWindow, text: &str) -> slint::SharedString {
    let tr = window.global::<Tr>();
    if let Some(known) = i18n::classify(text) {
        return tr.invoke_message(known.0.into(), "".into(), "".into());
    }
    text.lines()
        .map(|line| match i18n::caps_line(line) {
            Some((label, value)) => format!(
                "{} · {}",
                tr.invoke_message(label.into(), "".into(), "".into()),
                tr.invoke_message(value.as_str().into(), value.as_str().into(), "".into())
            ),
            None => line.to_owned(),
        })
        .collect::<Vec<_>>()
        .join("\n")
        .into()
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
            staging::pump(window);
        }
        Update::Overlay(on) => {
            #[cfg(feature = "layer")]
            if RESIDENT.with(|r| r.get()) {
                if on { if !resume_session(window) { window.set_page("dashboard".into()); } let _ = window.show(); } else { let _ = window.hide(); }
            }
            #[cfg(not(feature = "layer"))]
            let _ = (window, on);
        }
        Update::Toast(text) => {
            let generation = window.get_toast_generation().wrapping_add(1);
            window.set_toast_generation(generation);
            window.set_toast(localize(window, &text));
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
            EditorUpdate::Probed { generation, duration_ms, audio, video, thumbs, layout } => {
                if !current_editor_request(window, generation) { return; }
                window.set_editor_detail_span(0.0);
                window.set_editor_video_info(video.into());
                window.set_editor_duration_ms(i32::try_from(duration_ms).unwrap_or(i32::MAX));
                window.set_editor_start_ms(0.0);
                window.set_editor_end_ms(duration_ms as f32);
                window.set_editor_thumbs(ModelRc::new(VecModel::from(vec![slint::Image::default(); thumbs])));
                window.set_editor_audio_tracks(i32::try_from(audio.len()).unwrap_or(0));
                // Gain belongs to one clip: a new clip starts at 0 dB with no limiter.
                window.set_editor_master_gain(0);
                window.set_editor_limiter(false);
                window.set_editor_tracks(ModelRc::new(VecModel::from(
                    audio
                        .into_iter()
                        .map(|(index, label)| TrackRow { label: label.into(), index: i32::try_from(index).unwrap_or(0), on: true, wave: slint::Image::default(), gain: 0 })
                        .collect::<Vec<_>>(),
                )));
                // Hierarchy only when the clip itself carries a recording-time layout; old clips keep plain streams.
                EDITOR_AUDIO.with(|e| *e.borrow_mut() = layout.as_ref().map(editor_audio::build).unwrap_or_default());
                window.set_editor_audio_mode("streams".into());
                clear_destroy_ack(window);
                refresh_editor_audio(window);
                window.set_editor_status("".into());
            }
            EditorUpdate::Thumb { generation, index, path } => {
                if !current_editor_request(window, generation) { return; }
                if let Ok(image) = slint::Image::load_from_path(&path) {
                    if let Some(model) = window.get_editor_thumbs().as_any().downcast_ref::<VecModel<slint::Image>>() {
                        if index < model.row_count() {
                            model.set_row_data(index, image);
                        }
                    }
                }
            }
            EditorUpdate::RecoveryPreview { id, duration_ms, thumb } => recovery_ui::preview_arrived(window, &id, duration_ms, thumb),
            EditorUpdate::GalleryItem { name, tag, duration_ms, thumb, .. } => gallery_item_arrived(window, &name, &tag, duration_ms, thumb),
            EditorUpdate::DetailStart { clip, generation, from_ms, to_ms, count } => {
                if !current_editor_request(window, clip) { return; }
                DETAIL_GENERATION.with(|g| g.set(generation));
                window.set_editor_detail_from(from_ms as f32);
                window.set_editor_detail_span((to_ms.saturating_sub(from_ms)) as f32);
                window.set_editor_detail_thumbs(ModelRc::new(VecModel::from(vec![slint::Image::default(); count])));
            }
            EditorUpdate::Detail { clip, generation, index, path } => {
                if DETAIL_GENERATION.with(|g| g.get()) == generation && current_editor_request(window, clip) {
                    if let Ok(image) = slint::Image::load_from_path(&path) {
                        if let Some(model) = window.get_editor_detail_thumbs().as_any().downcast_ref::<VecModel<slint::Image>>() {
                            if index < model.row_count() {
                                model.set_row_data(index, image);
                            }
                        }
                    }
                }
            }
            EditorUpdate::Wave { generation, pos, path } => {
                if !current_editor_request(window, generation) { return; }
                if let Ok(image) = slint::Image::load_from_path(&path) {
                    if let Some(model) = window.get_editor_tracks().as_any().downcast_ref::<VecModel<TrackRow>>() {
                        if let Some(mut row) = model.row_data(pos) {
                            row.wave = image;
                            model.set_row_data(pos, row);
                        }
                    }
                }
            }
            EditorUpdate::Markers { generation, rows } => {
                if current_editor_request(window, generation) { editor_markers::set_from_core(&window, rows) }
            }
            EditorUpdate::Progress(pct) => {
                window.set_editor_busy(true);
                window.set_editor_progress(i32::from(pct));
            }
            EditorUpdate::Insufficient { needed, available } => {
                // Raced with another writer after the pre-flight: show the real numbers Core refused with.
                window.set_editor_busy(false);
                window.set_editor_progress(0);
                window.set_save_space_text(localize(window, &format!("{} needed, {} free.", human_bytes(needed), human_bytes(available))));
                window.set_save_insufficient(true);
                window.set_save_dialog_open(true);
            }
            EditorUpdate::Done(name) => {
                window.set_editor_busy(false);
                window.set_editor_progress(100);
                window.set_editor_status(localize(window, &format!("Saved as {name}")));
            }
            EditorUpdate::Failed(reason) => {
                window.set_editor_busy(false);
                window.set_editor_progress(0);
                if reason.to_ascii_lowercase().contains("cancel") { window.set_editor_status(localize(window, "Export cancelled")); }
                else { window.set_editor_status(localize(window, &format!("Trim failed: {reason}"))); }
            }
        },
        Update::Space(outcome) => {
            // Conservative capacity check from Core (`space`): source size + 5 % for a new file; Replace also keeps the original.
            match outcome {
                Ok(c) => {
                    window.set_save_insufficient(c.free < c.replace_needed);
                    window.set_save_new_fits(c.free >= c.new_needed);
                    window.set_save_space_text(localize(window, &format!("About {} needed to replace and keep the original, {} free.", human_bytes(c.replace_needed), human_bytes(c.free))));
                    window.set_save_new_space_text(localize(window, &format!("Not even a new file fits: about {} needed, {} free. Free space first.", human_bytes(c.new_needed), human_bytes(c.free))));
                }
                Err(_) => {
                    // Core could not tell: do not block; the export itself still refuses when there is no room.
                    window.set_save_insufficient(false);
                    window.set_save_new_fits(true);
                }
            }
            window.set_save_dialog_open(true);
        }
        Update::Recovery(snapshot) => recovery_ui::apply(window, snapshot),
        Update::RecoveryFailed(reason) => window.set_editor_status(localize(window, &format!("Recovery: {reason}"))),
        Update::Shortcuts(status) => {
            window.set_shortcut_backend(status.backend.as_str().into());
            window.set_shortcut_note(localize(window, &status.note));
            window.set_shortcut_counters(format!("↯ {} / {}", status.received, status.executed).into());
            window.set_shortcut_rows(ModelRc::new(VecModel::from(
                status
                    .rows
                    .into_iter()
                    .map(|r| ShortcutRow { id: r.id.into(), trigger: r.trigger.into(), state: r.state.into() })
                    .collect::<Vec<_>>(),
            )));
        }
        Update::AudioStatus(status) => window.set_audio_app_status(audio_status_text(status.as_ref()).into()),
        Update::Displays(monitors, gpu, encoders) => {
            let mut ids = vec![slint::SharedString::from("auto")];
            let mut labels = vec![slint::SharedString::from("Automatic · primary display")];
            for (id, label) in monitors { ids.push(format!("monitor:{id}").into()); labels.push(label.into()); }
            DISPLAYS.with(|d| *d.borrow_mut() = ids.iter().map(ToString::to_string).zip(labels.iter().map(ToString::to_string)).collect());
            refresh_prefs(window);
            window.set_display_ids(ModelRc::new(VecModel::from(ids)));
            window.set_display_labels(ModelRc::new(VecModel::from(labels)));
            let enc = if encoders.is_empty() { String::new() } else { encoders.join(", ") };
            window.set_gpu_text(if gpu.is_empty() { String::new() } else if enc.is_empty() { gpu } else { format!("{gpu} · {enc}") }.into());
        }
        Update::WinCaps(caps) => {
            let choices = caps.as_ref().map(win_capture::choices);
            let model = |list: Option<&Vec<(String, String)>>, ids: bool| {
                let items: Vec<slint::SharedString> = list.map(|l| l.iter()
                    .map(|(id, label)| slint::SharedString::from(if ids { id.as_str() } else { label.as_str() })).collect()).unwrap_or_default();
                ModelRc::new(VecModel::from(items))
            };
            window.set_win_gpu_ids(model(choices.as_ref().map(|c| &c.gpu), true));
            window.set_win_gpu_labels(model(choices.as_ref().map(|c| &c.gpu), false));
            window.set_win_method_ids(model(choices.as_ref().map(|c| &c.method), true));
            window.set_win_method_labels(model(choices.as_ref().map(|c| &c.method), false));
            window.set_win_restart(choices.as_ref().is_some_and(|c| c.restart));
            WIN.with(|w| *w.borrow_mut() = choices);
            refresh_win(window);
        }
        Update::Audio(devices) => {
            AUDIO.with(|a| a.borrow_mut().devices = devices);
            GROUPS.with(|g| g.borrow_mut().notice.clear());
            refresh_audio(window);
            refresh_groups(window);
        }
        Update::AudioGroups(set, max_tracks) => {
            GROUPS.with(|g| {
                let mut g = g.borrow_mut();
                g.committed = set;
                g.max_tracks = max_tracks;
                // Staged edits stay visible until committed or cancelled.
                if window.get_pending_count() == 0 { g.draft = None; }
            });
            refresh_groups(window);
        }
        Update::Settings(pairs) => {
            // Cleared choices are absent from the reply: start from "nothing stored".
            AUDIO.with(|a| {
                let mut a = a.borrow_mut();
                (a.output, a.input, a.app) = Default::default();
            });
            PREFS.with(|p| {
                let mut p = p.borrow_mut();
                p.committed = pairs.iter().filter(|(k, _)| PREF_KEYS.iter().any(|(pk, _)| pk == k) || WIN_KEYS.contains(&k.as_str())).cloned().collect();
                if window.get_pending_count() == 0 { p.draft.clear(); }
            });
            refresh_prefs(window);
            for (key, value) in pairs {
                match key.as_str() {
                    "isolate_apps" => window.set_setting_isolate(value == "on"),
                    "recovery_retention" => window.set_recovery_retention(recovery_ui::retention_text(&value).into()),
                    "output_device" | "input_device" | "app_audio" => {
                        AUDIO.with(|a| {
                            let mut a = a.borrow_mut();
                            // Only the app list keeps its `,` and `+` separators while decoding.
                            let value = if key == "app_audio" {
                                value
                                    .split(',')
                                    .map(|g| g.split('+').map(unescape_setting).collect::<Vec<_>>().join("+"))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            } else {
                                unescape_setting(&value)
                            };
                            match key.as_str() {
                                "output_device" => a.output = value,
                                "input_device" => a.input = value,
                                _ => a.app = value,
                            }
                        });
                        refresh_audio(window);
                    }
                    "mic" => window.set_setting_mic(value == "on"),
                    "replay_secs" => window.set_setting_replay_secs(value.parse().unwrap_or(30)),
                    "codec" => window.set_setting_codec(value.into()),
                    "fps" => window.set_setting_fps(value.into()),
                    "game_folders" => window.set_setting_game_folders(value == "on"),
                    "icon" => {
                        window.global::<Theme>().set_accent_name(value.as_str().into());
                        window.set_look_icon(value.into())
                    }
                    "indicator" => window.set_look_indicator(value == "on"),
                    "indicator_pos" => window.set_look_ipos(value.into()),
                    "notify_style" => window.set_look_nstyle(value.into()),
                    "notify_size" => window.set_look_nsize(value.into()),
                    "notify_pos" => window.set_look_npos(value.into()),
                    "notify_ms" => window.set_look_nms(value.parse().unwrap_or(3200)),
                    "sound" => window.set_look_sound(value == "on"),
                    "size_limit_mb" => window.set_look_limit(value.into()),
                    "autostart" => window.set_setting_autostart(value == "on"),
                    "presence" => window.set_setting_presence(value == "on"),
                    _ => {}
                }
            }
        }
        Update::Clips(clips, message) => {
            ALL_CLIPS.with(|all| *all.borrow_mut() = clips.into_iter().map(clip_row).collect());
            apply_clip_filter(window);
            window.set_clips_message(localize(window, &message));
            window.set_selected_count(0);
        }
    }
}

/// What the audio pickers know: Core's device list and the ids currently stored in settings.
#[derive(Default)]
struct AudioState {
    devices: AudioDevices,
    output: String,
    input: String,
    app: String,
}

/// Settings keys the sections read through `prefs` (same order as the Slint indexes) and their display defaults.
/// Windows-only capture keys; they are read through `refresh_win` instead of the numbered `prefs` list.
const WIN_KEYS: [&str; 2] = ["capture_gpu", "capture_method"];

const PREF_KEYS: [(&str, &str); 9] = [
    ("capture_source", "auto"), ("video_bitrate_kbps", "0"), ("resolution", "source"), ("container", "mp4"),
    ("replay_on_launch", "off"), ("output_root", ""), ("mic_boost_db", "0"), ("audio_codec", "aac"), ("audio_bitrate_kbps", "0"),
];

#[derive(Default)]
struct Prefs {
    committed: Vec<(String, String)>,
    /// Staged edits (key, value) not yet committed; shown immediately, dropped on Cancel.
    draft: Vec<(String, String)>,
}

fn pref_value(p: &Prefs, key: &str, default: &str) -> String {
    let raw = p.draft.iter().rev().chain(p.committed.iter().rev()).find(|(k, _)| k == key).map(|(_, v)| v.as_str());
    match (key, raw) {
        (_, None) => default.to_owned(),
        // Only the two plain sources are offered; anything else (auto, a chosen monitor) shows as Desktop.
        ("capture_source", Some(v)) => { let v = unescape_setting(v); if v.starts_with("monitor:") { v } else { "auto".into() } }
        ("output_root" | "capture_gpu", Some(v)) => unescape_setting(v),
        (_, Some(v)) => v.to_owned(),
    }
}

/// Windows capture rows: hidden unless the recorder host advertised them; the shown value is the saved one.
fn refresh_win(window: &MainWindow) {
    let (available, gpu_cur, method_cur, note) = WIN.with(|w| match w.borrow().as_ref() {
        Some(c) => {
            let saved = |key: &str| PREFS.with(|p| pref_value(&p.borrow(), key, "auto"));
            let gpu = win_capture::current_gpu(c, &saved("capture_gpu"));
            let note = if gpu == win_capture::MISSING_GPU { win_capture::MISSING_GPU_NOTE.to_owned() } else { c.note.clone() };
            (true, gpu, win_capture::current_method(c, &saved("capture_method")), note)
        }
        None => (false, String::new(), String::new(), String::new()),
    });
    window.set_win_note(note.into());
    window.set_win_available(available);
    window.set_win_gpu_current(gpu_cur.into());
    window.set_win_method_current(method_cur.into());
}

fn refresh_prefs(window: &MainWindow) {
    let values: Vec<slint::SharedString> = PREFS.with(|p| {
        let p = p.borrow();
        let mut values: Vec<slint::SharedString> = PREF_KEYS.iter().map(|(k, d)| pref_value(&p, k, d).into()).collect();
        // Index 9: label of the chosen display; a monitor that is no longer present reads as Automatic (Core falls back the same way).
        let chosen = values[0].to_string();
        let label = DISPLAYS.with(|d| d.borrow().iter().find(|(id, _)| *id == chosen).map(|(_, l)| l.clone()))
            .unwrap_or_else(|| "Automatic · primary display".into());
        values.push(label.into());
        values
    });
    window.set_prefs(ModelRc::new(VecModel::from(values)));
    refresh_win(window);
}

thread_local! {
    static WIN: RefCell<Option<win_capture::Choices>> = const { RefCell::new(None) };
    static DISPLAYS: RefCell<Vec<(String, String)>> = RefCell::new(Vec::new());
    static PREFS: RefCell<Prefs> = RefCell::new(Prefs::default());
    static AUDIO: RefCell<AudioState> = RefCell::new(AudioState::default());
    static GROUPS: RefCell<GroupsState> = RefCell::new(GroupsState::default());
}

/// The audio group editor: what Core has (`committed`), what the user changed and staged (`draft`), which cards are open.
struct GroupsState {
    committed: shadowless_client::GroupSet,
    draft: Option<shadowless_client::GroupSet>,
    max_tracks: u8,
    expanded: std::collections::HashSet<String>,
    notice: String,
}
impl Default for GroupsState {
    fn default() -> Self {
        Self { committed: shadowless_client::GroupSet::defaults(), draft: None, max_tracks: 6, expanded: Default::default(), notice: String::new() }
    }
}

fn refresh_groups(window: &MainWindow) {
    let detected = audio_groups::Detected {
        apps: AUDIO.with(|a| a.borrow().devices.apps.clone()),
        mic_on: window.get_setting_mic(),
    };
    GROUPS.with(|g| {
        let g = g.borrow();
        let set = g.draft.as_ref().unwrap_or(&g.committed);
        let rows: Vec<AudioGroupRow> = audio_groups::views(set, &detected, &g.expanded).into_iter().map(|v| AudioGroupRow {
            removable: v.icon == "custom",
            id: v.id.into(),
            name: v.name.into(),
            icon: v.icon.into(),
            enabled: v.enabled,
            individual: v.individual,
            tracks: v.tracks as i32,
            expanded: v.expanded,
            members: ModelRc::new(VecModel::from(v.members.into_iter().map(|m| AudioMember {
                key: m.key.into(), label: m.label.into(), kind: m.kind.into(), active: m.active,
            }).collect::<Vec<_>>())),
            add_labels: ModelRc::new(VecModel::from(v.candidates.iter().map(|c| slint::SharedString::from(c.1.as_str())).collect::<Vec<_>>())),
            add_keys: ModelRc::new(VecModel::from(v.candidates.iter().map(|c| slint::SharedString::from(c.0.as_str())).collect::<Vec<_>>())),
        }).collect();
        let (summary, warning) = audio_groups::summary(set, g.max_tracks);
        window.set_audio_groups(ModelRc::new(VecModel::from(rows)));
        window.set_audio_groups_summary(localize(window, &summary));
        window.set_audio_groups_warning(localize(window, &warning));
        window.set_audio_groups_notice(localize(window, &g.notice));
    });
}

/// One click in the group editor. Changes are staged like every other setting (Done commits, Cancel drops them).
fn audio_group_action(window: &MainWindow, actions: &SyncSender<Command>, action: &str, id: &str, arg: &str) {
    match action {
        "expand" => GROUPS.with(|g| {
            let mut g = g.borrow_mut();
            if !g.expanded.remove(id) { g.expanded.insert(id.to_owned()); }
        }),
        "refresh" => {
            GROUPS.with(|g| g.borrow_mut().notice = "Looking for sources…".into());
            let _ = actions.try_send(Command::RefreshAudio);
        }
        _ => {
            let result = GROUPS.with(|g| {
                let g = g.borrow();
                audio_groups::apply(g.draft.as_ref().unwrap_or(&g.committed), g.max_tracks, action, id, arg)
            });
            match result {
                Ok(next) => {
                    let wire = shadowless_client::group_wire::format(&next);
                    GROUPS.with(|g| { let mut g = g.borrow_mut(); g.draft = Some(next); g.notice.clear(); });
                    staging::stage(window, staging::Staged::Setting("audio_groups".into(), wire));
                }
                Err(reason) => GROUPS.with(|g| g.borrow_mut().notice = reason),
            }
        }
    }
    refresh_groups(window);
}

/// Cancel: the staged group changes are gone, show what Core has.
pub(crate) fn discard_group_draft(window: &MainWindow) {
    GROUPS.with(|g| { let mut g = g.borrow_mut(); g.draft = None; g.notice.clear(); });
    refresh_groups(window);
}

/// `%XX` decoding for values Core prints in `settings` (the app list is comma separated).
fn unescape_setting(value: &str) -> String {
    let (mut out, bytes, mut i) = (Vec::new(), value.as_bytes(), 0);
    while i < bytes.len() {
        match (bytes[i], value.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (b, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// One line about application audio, from what the capture really does. Empty when nothing is known or running, so no
/// control can claim a track is being recorded when it is not.
fn audio_status_text(status: Option<&worker::AudioStatus>) -> String {
    let Some(s) = status.filter(|s| s.running) else { return String::new() };
    let mut parts = Vec::new();
    if !s.skipped.is_empty() {
        parts.push(format!("Not recorded: {}. Application audio is unavailable on this recorder; other tracks are unchanged.", s.skipped.join(", ")));
    }
    if !s.captured.is_empty() {
        let list = s.captured.join(", ");
        parts.push(if s.unconfirmed {
            format!("Trying to record: {list}. This recorder cannot confirm application audio.")
        } else {
            format!("Recording: {list}.")
        });
    }
    if s.restart_required {
        parts.push("Saved changes apply the next time capture starts.".to_owned());
    }
    parts.join(" ")
}

fn refresh_audio(window: &MainWindow) {
    let default = localize(window, "System default");
    AUDIO.with(|a| {
        let a = a.borrow();
        // Monitors ("Monitor of …") capture system output; the rest are microphones.
        let is_output = |id: &str| id == "default_output" || id.contains(".monitor");
        let labels = |outputs: bool, first: &slint::SharedString| {
            let mut rows = vec![first.clone()];
            rows.extend(
                a.devices
                    .devices
                    .iter()
                    .filter(|(id, _)| is_output(id) == outputs && !id.starts_with("default_"))
                    .map(|(_, label)| label.as_str().into()),
            );
            ModelRc::new(VecModel::from(rows))
        };
        let current = |id: &str, fallback: &slint::SharedString| -> slint::SharedString {
            a.devices.devices.iter().find(|(d, _)| d == id).map_or_else(|| fallback.clone(), |(_, l)| l.as_str().into())
        };
        window.set_audio_output_labels(labels(true, &default));
        window.set_audio_input_labels(labels(false, &default));
        window.set_audio_app_hint(a.devices.apps.join(", ").into());
        window.set_audio_output_current(current(&a.output, &default));
        window.set_audio_input_current(current(&a.input, &default));
        window.set_audio_app_text(a.app.as_str().into());
    });
}

pub(crate) fn apply_audio_choice(window: &MainWindow, actions: &SyncSender<Command>, kind: &str, label: &str) {
    let default = localize(window, "System default");
    let id_of = |label: &str| {
        AUDIO.with(|a| a.borrow().devices.devices.iter().find(|(_, l)| l == label).map(|(id, _)| id.clone()))
    };
    let (key, value) = match kind {
        "output" => ("output_device", if label == default.as_str() { String::new() } else { id_of(label).unwrap_or_default() }),
        "input" => ("input_device", if label == default.as_str() { String::new() } else { id_of(label).unwrap_or_default() }),
        _ => {
            // "Game+Chat, Music" -> %XX-escaped names, `+` inside a track and `,` between tracks.
            let groups: Vec<String> = label
                .split(',')
                .map(|g| g.split('+').map(str::trim).filter(|n| !n.is_empty()).map(escape_setting).collect::<Vec<_>>().join("+"))
                .filter(|g| !g.is_empty())
                .collect();
            return send_command(window, actions, Command::Setting("app_audio".into(), if groups.is_empty() { "-".into() } else { groups.join(",") }));
        }
    };
    // An empty value clears the choice; Core would otherwise read it as a missing argument.
    let value = if value.is_empty() { "default".to_owned() } else { escape_setting(&value) };
    let value = if key == "app_audio" && value == "default" { "-".to_owned() } else { value };
    send_command(window, actions, Command::Setting(key.into(), value));
}

fn apply_dashboard(window: &MainWindow, dashboard: Dashboard) {
    if dashboard.connection != model::Connection::Connected {
        window.set_action_pending(false);
    }
    window.set_connection(dashboard.connection.text().into());
    window.set_replay(dashboard.replay);
    window.set_recording(dashboard.recording);
    window.set_capture_paused(dashboard.paused);
    window.set_caps_summary(localize_caps(window, &dashboard.caps_summary()));
    window.set_error_text(localize(window, &dashboard.error));
    window.set_win_error(win_capture::hint(&dashboard.error).unwrap_or_default().into());
    window.set_last_event(localize(
        window,
        dashboard.last_event.as_deref().unwrap_or("Waiting for Core events"),
    ));
}

fn bind_actions(window: &MainWindow, actions: SyncSender<Command>) {
    staging::set_actions(actions.clone());
    let setting_actions = actions.clone();
    let (trim_actions, cancel_actions, merge_actions) = (actions.clone(), actions.clone(), actions.clone());
    let delete_actions = actions.clone();
    let shared = actions.clone();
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
    editor_markers::connect(&window);
    let weak = window.as_weak();
    window.on_open_editor(move |name| {
        if let Some(window) = weak.upgrade() {
            let req = CLIP_GENERATION.with(|g| { g.set(g.get() + 1); g.get() });
            window.set_editor_detail_span(0.0);
            window.set_editor_name(name.clone());
            window.set_editor_duration_ms(0);
            window.set_editor_progress(0);
            window.set_editor_busy(false);
            window.set_editor_status("".into());
            editor_markers::clear(&window);
            window.set_editor_markers_visible(is_recording(&name));
            window.set_editor_playhead_ms(0.0);
            window.set_page("editor".into());
            window.set_current_name(name.clone());
            window.invoke_open_clip(name.clone());
            // Probe now, or as soon as the worker is free (always through the CURRENT session's sender, which a
            // reconnect replaces): a busy worker must not leave the editor showing the previous clip's data.
            let try_probe = move |window: &MainWindow, name: &slint::SharedString| -> bool {
                if window.get_connection() != "Connected" { return false; }
                if window.get_action_pending() { return false; }
                let Some(actions) = staging::current_actions() else { return false };
                actions.try_send(Command::Probe { name: name.to_string(), req, thumbs: worker::overview_thumbs(window.window().size().to_logical(window.window().scale_factor()).width) }).is_ok_and(|()| { window.set_action_pending(true); true })
            };
            if !try_probe(&window, &name) {
                let weak = window.as_weak();
                let name = name.clone();
                PROBE_RETRY.with(|t| t.start(slint::TimerMode::Repeated, std::time::Duration::from_millis(100), move || {
                    let Some(window) = weak.upgrade() else { return };
                    // Stop when the selection changed (a newer open owns the retry) or the editor was left.
                    if CLIP_GENERATION.with(|g| g.get()) != req || window.get_page() != "editor" || try_probe(&window, &name) {
                        PROBE_RETRY.with(|t| t.stop());
                    }
                }));
            } else {
                PROBE_RETRY.with(|t| t.stop());
            }
        }
    });
    let weak = window.as_weak();
    window.on_filter_changed(move |text, mode, game| {
        if let Some(window) = weak.upgrade() {
            window.set_library_filter(text);
            window.set_library_mode(mode);
            // The picked entry is remembered as a game identity, so a refresh that re-sorts the list keeps the same game selected.
            let picked = usize::try_from(game).ok().and_then(|i| GAME_CHOICES.with(|c| c.borrow().get(i).cloned())).unwrap_or(None);
            SELECTED_GAME.with(|g| *g.borrow_mut() = picked);
            apply_clip_filter(&window);
        }
    });
    let weak = window.as_weak();
    let detail_actions = shared.clone();
    let detail_timer = slint::Timer::default();
    let detail_timer = std::rc::Rc::new(detail_timer);
    window.on_editor_view_changed(move |start, span, zoom| {
        // Debounced: wheel/drag emits many changes; only the settled view asks Core for pictures.
        let weak = weak.clone();
        let actions = detail_actions.clone();
        // The viewport belongs to the clip that was open when it was emitted: capture its identity now, recheck at fire time,
        // so a clip switch inside the debounce window can never pair an old viewport with the new clip's name/generation.
        let Some(origin) = weak.upgrade() else { return };
        let (name, req) = (origin.get_editor_name(), CLIP_GENERATION.with(|g| g.get()));
        detail_timer.start(slint::TimerMode::SingleShot, std::time::Duration::from_millis(180), move || {
            let Some(window) = weak.upgrade() else { return };
            if !media_jobs::editor_result_applies(window.get_page().as_str(), CLIP_GENERATION.with(|g| g.get()), req) { return; }
            if zoom <= 1.01 {
                window.set_editor_detail_span(0.0);
                return;
            }
            if name.is_empty() || window.get_connection() != "Connected" { return; }
            let tiles = (window.window().size().width as f32 / 100.0).ceil().clamp(6.0, 24.0) as usize;
            // Best effort: when the worker is busy the next settled view asks again; no error toast for pictures.
            let command = Command::DetailThumbs {
                name: name.to_string(), req, from_ms: start.max(0.0) as u64, to_ms: (start + span).max(0.0) as u64, count: tiles,
            };
            if actions.try_send(command).is_ok() {
                window.set_action_pending(true);
            }
        });
    });
    let weak = window.as_weak();
    let gallery_actions = shared.clone();
    window.on_gallery_visible(move |first, last| {
        // Debounced: scrolling emits many ranges, only the settled one asks for pictures.
        let (weak, actions) = (weak.clone(), gallery_actions.clone());
        GALLERY_DEBOUNCE.with(|t| t.start(slint::TimerMode::SingleShot, std::time::Duration::from_millis(120), move || {
            let Some(window) = weak.upgrade() else { return };
            if window.get_page() != "editor" || window.get_connection() != "Connected" { return; }
            let names = gallery_wanted(&window, first, last);
            if names.is_empty() { return; }
            // Newest request wins: bumping the shared counter obsoletes any older job without touching the command queue.
            let generation = worker::GALLERY_LATEST.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            let _ = actions.try_send(Command::GalleryThumbs { names, generation }); // best effort: the next settled range asks again
        }));
    });
    window.on_gallery_cancel(move || {
        // Leaving the editor / hiding the gallery: whatever the gallery job still has queued is obsolete (no queue involved).
        GALLERY_DEBOUNCE.with(|t| t.stop());
        worker::GALLERY_LATEST.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    });
    let recovery_actions = shared.clone();
    let weak = window.as_weak();
    let preview_generation = std::cell::Cell::new(0u64);
    window.on_recovery_previews_wanted(move || {
        let Some(window) = weak.upgrade() else { return };
        let ids = recovery_ui::wanted(&window);
        if ids.is_empty() { return; }
        preview_generation.set(preview_generation.get() + 1);
        let _ = recovery_actions.try_send(Command::RecoveryPreviews { ids, generation: preview_generation.get() });
    });
    // Remembered editor layout: restore at start, save (debounced) whenever the user changes it.
    {
        let layout = ui_state::load();
        window.set_editor_gallery_pref(layout.gallery);
        window.set_editor_panel_pref(layout.panel);
        window.set_editor_gallery_width(layout.gallery_width);
        window.set_editor_panel_width(layout.panel_width);
        let weak = window.as_weak();
        let timer = std::rc::Rc::new(slint::Timer::default());
        window.on_editor_layout_changed(move || {
            let weak = weak.clone();
            timer.start(slint::TimerMode::SingleShot, Duration::from_millis(500), move || {
                let Some(window) = weak.upgrade() else { return };
                ui_state::save(&ui_state::Layout {
                    gallery: window.get_editor_gallery_pref(),
                    panel: window.get_editor_panel_pref(),
                    gallery_width: window.get_editor_gallery_width().clamp(ui_state::GALLERY_RANGE.0, ui_state::GALLERY_RANGE.1),
                    panel_width: window.get_editor_panel_width().clamp(ui_state::PANEL_RANGE.0, ui_state::PANEL_RANGE.1),
                });
            });
        });
    }
    let weak = window.as_weak();
    window.on_step_clip(move |delta| {
        // Previous/next clip in library order (the order of the list the user came from).
        if let Some(window) = weak.upgrade() {
            if window.get_editor_busy() { return; }
            let current = window.get_editor_name();
            let names: Vec<_> = window.get_clips().iter().map(|c| c.name).collect();
            if let Some(i) = names.iter().position(|n| *n == current) {
                let j = i as i64 + i64::from(delta);
                if j >= 0 && (j as usize) < names.len() {
                    window.invoke_open_editor(names[j as usize].clone());
                }
            }
        }
    });
    let weak = window.as_weak();
    window.on_export_trim(move |name, start, end, precise| {
        if let Some(window) = weak.upgrade() {
            if let Some(command) = export_command(&window, &name, start, end, precise, false) {
                send_command(&window, &trim_actions, command);
            }
        }
    });
    let weak = window.as_weak();
    let replace_actions = shared.clone();
    window.on_replace_original(move |name, start, end, precise| {
        if let Some(window) = weak.upgrade() {
            if let Some(command) = export_command(&window, &name, start, end, precise, true) {
                send_command(&window, &replace_actions, command);
            }
        }
    });
    let weak = window.as_weak();
    let recovery_actions = shared.clone();
    window.on_recovery_restore(move |id| recovery_send(&weak, &recovery_actions, Command::RecoveryRestore(id.to_string())));
    let weak = window.as_weak();
    let recovery_actions = shared.clone();
    window.on_recovery_save_copy(move |id| recovery_send(&weak, &recovery_actions, Command::RecoverySaveCopy(id.to_string())));
    let weak = window.as_weak();
    let recovery_actions = shared.clone();
    window.on_recovery_delete(move |id| recovery_send(&weak, &recovery_actions, Command::RecoveryDelete(id.to_string())));
    let weak = window.as_weak();
    let recovery_actions = shared.clone();
    window.on_recovery_empty(move |text| recovery_send(&weak, &recovery_actions, Command::RecoveryEmpty(text.to_string())));
    let weak = window.as_weak();
    let space_actions = shared.clone();
    window.on_check_space(move |name| {
        let Some(w) = weak.upgrade() else { return };
        if !w.get_action_pending() && w.get_connection() == "Connected" {
            send_command(&w, &space_actions, Command::SpaceCheck(name.to_string()));
        } else {
            w.set_save_dialog_open(true);
        }
    });
    let weak = window.as_weak();
    let recovery_actions = shared.clone();
    window.on_recovery_refresh(move || recovery_send(&weak, &recovery_actions, Command::RecoveryRefresh));
    let weak = window.as_weak();
    window.on_toggle_select(move |index| {
        let Some(window) = weak.upgrade() else { return };
        let model = window.get_clips();
        let Some(rows) = model.as_any().downcast_ref::<VecModel<Clip>>() else { return };
        let Ok(index) = usize::try_from(index) else { return };
        if let Some(mut row) = rows.row_data(index) {
            row.selected = !row.selected;
            rows.set_row_data(index, row);
        }
        let count = rows.iter().filter(|row| row.selected).count();
        window.set_selected_count(i32::try_from(count).unwrap_or(0));
    });
    let weak = window.as_weak();
    window.on_merge_selected(move || {
        let Some(window) = weak.upgrade() else { return };
        let names: Vec<String> = window
            .get_clips()
            .iter()
            .filter(|row| row.selected)
            .map(|row| row.name.to_string())
            .collect();
        if (2..=16).contains(&names.len()) && !window.get_action_pending() && window.get_connection() == "Connected" {
            window.set_editor_status(localize(&window, "Merging…"));
            send_command(&window, &merge_actions, Command::Merge(names));
        } else {
            window.set_editor_status(localize(&window, "Select 2 to 16 clips to merge"));
        }
    });
    let weak = window.as_weak();
    window.on_cancel_trim(move || {
        if let Some(window) = weak.upgrade() {
            // Cancel must work while a trim runs; the command slot may be busy, so retry later is up to the user.
            let _ = cancel_actions.try_send(Command::CancelTrim);
            window.set_editor_status(localize(&window, "Cancelling…"));
        }
    });
    let weak = window.as_weak();
    window.on_stage_setting(move |key, value| {
        if let Some(window) = weak.upgrade() {
            // The folder path is user text: it travels %XX-escaped like every other free-text setting.
            let value = if key == "output_root" { escape_setting(value.trim()) } else { value.to_string() };
            if PREF_KEYS.iter().any(|(k, _)| *k == key.as_str()) || WIN_KEYS.contains(&key.as_str()) {
                PREFS.with(|p| { let mut p = p.borrow_mut(); p.draft.retain(|(k, _)| k != key.as_str()); p.draft.push((key.to_string(), value.clone())); });
                refresh_prefs(&window);
            }
            staging::stage(&window, staging::Staged::Setting(key.to_string(), value));
        }
    });
    let weak = window.as_weak();
    window.on_stage_audio(move |kind, label| {
        if let Some(window) = weak.upgrade() {
            staging::stage(&window, staging::Staged::Audio(kind.to_string(), label.to_string()));
        }
    });
    let weak = window.as_weak();
    window.on_commit_settings(move || {
        if let Some(window) = weak.upgrade() {
            staging::commit(&window);
        }
    });
    let weak = window.as_weak();
    window.on_discard_settings(move || {
        if let Some(window) = weak.upgrade() {
            discard_group_draft(&window);
            PREFS.with(|p| p.borrow_mut().draft.clear());
            refresh_prefs(&window);
            staging::discard(&window);
        }
    });
    let weak = window.as_weak();
    window.on_set_language(move |code| {
        if let Some(window) = weak.upgrade() {
            window.set_language(language::apply(&code).into());
        }
    });
    window.on_open_link(|url| {
        // Only the project's own GitHub pages are ever opened from the About popup.
        if url.starts_with("https://github.com/Zefth051/Shadowless") {
            #[cfg(windows)]
            let _ = std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", url.as_str()]).spawn();
            #[cfg(not(windows))]
            let _ = std::process::Command::new("xdg-open").arg(url.as_str()).spawn();
        }
    });
    let weak = window.as_weak();
    window.on_destroy_ack_changed({ let weak = weak.clone(); move |on| {
        let Some(w) = weak.upgrade() else { return };
        ACK_SIG.with(|a| *a.borrow_mut() = on.then(|| current_ack_signature(&w)));
    } });
    window.on_audio_mode_changed({ let weak = weak.clone(); move |_| if let Some(w) = weak.upgrade() { refresh_editor_audio(&w); } });
    window.on_audio_row_action({ let weak = weak.clone(); move |index, action| {
        let Some(w) = weak.upgrade() else { return };
        EDITOR_AUDIO.with(|e| {
            let mut e = e.borrow_mut();
            let Some(row) = e.get_mut(index as usize) else { return };
            match action.as_str() {
                "open" => row.open = !row.open,
                "mute" => row.mute = !row.mute,
                "gain+" => row.gain = (row.gain + 10).min(120),
                "gain-" => row.gain = (row.gain - 10).max(-300),
                _ => {}
            }
        });
        refresh_editor_audio(&w);
    } });
    let weak = window.as_weak();
    window.on_reset_track_gains(move || {
        if let Some(window) = weak.upgrade() {
            EDITOR_AUDIO.with(|e| for r in e.borrow_mut().iter_mut() { r.gain = 0; r.mute = false; });
            refresh_editor_audio(&window);
            if let Some(model) = window.get_editor_tracks().as_any().downcast_ref::<VecModel<TrackRow>>() {
                for i in 0..model.row_count() {
                    if let Some(mut row) = model.row_data(i) { row.gain = 0; model.set_row_data(i, row); }
                }
            }
        }
    });
    let weak = window.as_weak();
    window.on_audio_group_action(move |action, id, arg| {
        let (Some(window), Some(actions)) = (weak.upgrade(), staging::current_actions()) else { return };
        audio_group_action(&window, &actions, &action, &id, &arg);
    });
    let refresh_actions = setting_actions.clone();
    window.on_refresh_shortcuts(move || {
        let _ = refresh_actions.try_send(Command::RefreshShortcuts);
    });
    let weak = window.as_weak();
    let audio_actions = setting_actions.clone();
    window.on_change_audio(move |kind, label| {
        if let Some(window) = weak.upgrade() {
            if !window.get_action_pending() && window.get_connection() == "Connected" {
                apply_audio_choice(&window, &audio_actions, &kind, &label);
            }
        }
    });
    let weak = window.as_weak();
    window.on_capture_shortcut(move |id, text, ctrl, alt, shift, meta| {
        let Some(window) = weak.upgrade() else { return };
        if std::env::var_os("SHADOWLESS_DEBUG_KEYS").is_some() { eprintln!("key capture: text={:?} ctrl={ctrl} alt={alt} shift={shift} meta={meta}", text.as_str()); }
        let Some(combo) = keys::combo(&text, ctrl, alt, shift, meta) else { return };
        let key = match id.as_str() {
            "toggle-overlay" => "shortcut_overlay",
            "save-replay" => "shortcut_save",
            "toggle-capture" => "shortcut_capture",
            _ => "shortcut_pause",
        };
        // Staged like every other settings edit; the row shows the pending combination until Done/Cancel.
        let model = window.get_shortcut_rows();
        if let Some(rows) = model.as_any().downcast_ref::<VecModel<ShortcutRow>>() {
            if let Some(i) = rows.iter().position(|r| r.id == id) {
                let mut row = rows.row_data(i).unwrap();
                row.trigger = combo.clone().into();
                row.state = "pending".into();
                rows.set_row_data(i, row);
            }
        }
        staging::stage(&window, staging::Staged::Setting(key.into(), combo));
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

pub(crate) fn human_bytes(b: u64) -> String {
    recovery_ui::human_bytes(b)
}

fn recovery_send(weak: &slint::Weak<MainWindow>, actions: &SyncSender<Command>, command: Command) {
    if let Some(window) = weak.upgrade() {
        if !window.get_action_pending() && window.get_connection() == "Connected" {
            send_command(&window, actions, command);
        }
    }
}

/// The editor's Save request as a Core command (`replace`: Replace original, otherwise Save as new video).
fn export_command(window: &MainWindow, name: &str, start: f32, end: f32, precise: bool, replace: bool) -> Option<Command> {
    if window.get_action_pending() || window.get_connection() != "Connected" {
        return None;
    }
    // All tracks selected = keep everything (None); otherwise exactly the checked ones.
    let rows: Vec<_> = window.get_editor_tracks().iter().collect();
    let layered_mode = EDITOR_AUDIO.with(|e| !e.borrow().is_empty()) && audio_mode(window) != shadowless_client::AudioExportMode::Streams;
    let tracks = if layered_mode || rows.iter().all(|r| r.on) { None } else { Some(rows.iter().filter(|r| r.on).map(|r| r.index as u32).collect::<Vec<_>>()) };
    let mode = audio_mode(window);
    let layered = EDITOR_AUDIO.with(|e| !e.borrow().is_empty()) && mode != shadowless_client::AudioExportMode::Streams;
    let acked = destroy_ack_valid(window);
    if replace && layered && mode.destroys_sources() && !acked {
        // Grouped/single-mix Replace removes the independent source tracks of the original: ask first (no job started).
        window.set_editor_audio_open(true);
        window.set_editor_status("Replace would remove the separate source tracks. Confirm in Audio, or use Save as new video.".into());
        return None;
    }
    let audio_plan = EDITOR_AUDIO.with(|e| editor_audio::plan(&e.borrow(), mode));
    window.set_editor_busy(true);
    window.set_editor_progress(0);
    window.set_editor_status("".into());
    let options = shadowless_client::ExportOptions {
        audio_mode: if layered { audio_plan.mode } else { Default::default() },
        group_gain_tenths_db: if layered { audio_plan.group_gain } else { Vec::new() },
        source_gain_tenths_db: if layered { audio_plan.source_gain } else { Vec::new() },
        muted_groups: if layered { audio_plan.muted_groups } else { Vec::new() },
        muted_sources: if layered { audio_plan.muted_sources } else { Vec::new() },
        confirm_destructive_audio: acked && layered,
        precise,
        // The As recorded controls (merge, per-track gain, track selection) are staged, not sent, for the other layouts.
        merge_audio: !layered && window.get_editor_out_merge() && rows.iter().filter(|r| r.on).count() >= 2,
        overwrite: replace,
        video_codec: [None, Some("h264"), Some("hevc")].get(window.get_editor_out_vcodec() as usize).copied().flatten().map(str::to_owned),
        audio_codec: [None, Some("aac"), Some("opus")].get(window.get_editor_out_acodec() as usize).copied().flatten().map(str::to_owned),
        max_height: [None, Some(1080), Some(720), Some(480)].get(window.get_editor_out_height() as usize).copied().flatten(),
        video_kbps: window.get_editor_out_kbps().trim().parse::<u32>().ok().filter(|k| *k > 0),
        master_gain_tenths_db: window.get_editor_master_gain().clamp(-300, 120) as i16,
        // One entry per KEPT track, in order, exactly as Core/media expect.
        track_gain_tenths_db: if layered { Vec::new() } else { rows.iter().filter(|r| r.on).map(|r| r.gain.clamp(-300, 120) as i16).collect() },
        limiter: window.get_editor_limiter(),
        ..Default::default()
    };
    let (name, start_ms, end_ms) = (name.to_string(), start.max(0.0) as u64, end.max(0.0) as u64);
    Some(if replace { Command::Replace { name, start_ms, end_ms, tracks, options } } else { Command::Trim { name, start_ms, end_ms, tracks, options } })
}

fn current_ack_signature(window: &MainWindow) -> String {
    let plan = EDITOR_AUDIO.with(|e| editor_audio::plan(&e.borrow(), audio_mode(window)));
    editor_audio::plan_signature(window.get_editor_name().as_str(), CLIP_GENERATION.with(|g| g.get()), &plan)
}

/// The Replace confirmation holds only for the clip revision and destructive plan it was given for.
fn destroy_ack_valid(window: &MainWindow) -> bool {
    window.get_editor_destroy_ack() && ACK_SIG.with(|a| editor_audio::ack_valid(a.borrow().as_deref(), &current_ack_signature(window)))
}

fn clear_destroy_ack(window: &MainWindow) {
    window.set_editor_destroy_ack(false);
    ACK_SIG.with(|a| *a.borrow_mut() = None);
}

fn audio_mode(window: &MainWindow) -> shadowless_client::AudioExportMode {
    use shadowless_client::AudioExportMode as M;
    match window.get_editor_audio_mode().as_str() { "grouped" => M::Grouped, "individual" => M::Individual, "mix" => M::SingleMix, _ => M::Streams }
}

fn refresh_editor_audio(window: &MainWindow) {
    let mode = audio_mode(window);
    if window.get_editor_destroy_ack() && !destroy_ack_valid(window) { clear_destroy_ack(window); }
    let merge_tracks = if window.get_editor_out_merge() { window.get_editor_tracks().iter().filter(|r| r.on).count() } else { 0 };
    let (rows, tracks, warn, shared) = EDITOR_AUDIO.with(|e| {
        let e = e.borrow();
        let rows: Vec<EditorAudioRow> = e.iter().enumerate().map(|(i, r)| EditorAudioRow {
            label: r.label.clone().into(), detail: r.detail.clone().into(),
            kind: if matches!(r.kind, editor_audio::Kind::Group { .. }) { 0 } else { 1 },
            open: r.open, visible: editor_audio::visible(&e, i), mute: r.mute, gain: r.gain }).collect();
        let warn = editor_audio::clipping_advisory(&e, mode, window.get_editor_master_gain(), window.get_editor_limiter(), merge_tracks);
        (rows, editor_audio::output_tracks(&e, mode), warn, editor_audio::has_shared(&e))
    });
    let mut summary = format!("Export will contain {tracks} audio track{}.", if tracks == 1 { "" } else { "s" });
    if shared { summary.push(' '); summary.push_str(editor_audio::SHARED_NOTE); }
    window.set_editor_audio_summary(summary.into());
    window.set_editor_audio_warn(warn.unwrap_or("").into());
    window.set_editor_audio_rows(ModelRc::new(VecModel::from(rows)));
}

fn send_command(window: &MainWindow, actions: &SyncSender<Command>, command: Command) {
    match actions.try_send(command) {
        Ok(()) => window.set_action_pending(true),
        Err(err) => {
            window.set_error_text(localize(window, &format!("Could not send command to Core: {err}")))
        }
    }
}

thread_local! {
    static EDITOR_AUDIO: RefCell<Vec<editor_audio::Row>> = const { RefCell::new(Vec::new()) };
    /// Signature (clip revision + effective destructive plan) the Replace confirmation was given for.
    static ACK_SIG: RefCell<Option<String>> = const { RefCell::new(None) };
    static PROBE_RETRY: slint::Timer = slint::Timer::default();
    static CLIP_GENERATION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Gallery pictures/durations per clip, valid while the clip's size+modified identity is unchanged (Replace/Restore invalidates).
    static GALLERY_META: std::cell::RefCell<std::collections::HashMap<String, (String, GalleryMeta)>> = std::cell::RefCell::new(std::collections::HashMap::new());
    static GALLERY_DEBOUNCE: std::rc::Rc<slint::Timer> = std::rc::Rc::new(slint::Timer::default());
    static SELECTED_GAME: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    static GAME_CHOICES: std::cell::RefCell<Vec<Option<String>>> = const { std::cell::RefCell::new(Vec::new()) };
    static DETAIL_GENERATION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static ALL_CLIPS: std::cell::RefCell<Vec<Clip>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Show the clips matching the library filter (name substring, case-insensitive; mode 0 all / 1 Recording / 2 Instant Replay).
/// Editor results are applied only for the current editor-open request while the editor is showing.
fn current_editor_request(window: &MainWindow, got: u64) -> bool {
    media_jobs::editor_result_applies(window.get_page().as_str(), CLIP_GENERATION.with(|g| g.get()), got)
}

fn apply_clip_filter(window: &MainWindow) {
    let text = window.get_library_filter().to_lowercase();
    let mode = window.get_library_mode();
    // Game choices come from the clips themselves (folder names Core reported): All, each game, then Unknown for clips outside a folder.
    let mut games: Vec<String> = ALL_CLIPS.with(|all| all.borrow().iter().map(|c| c.game.to_string()).filter(|g| !g.is_empty()).collect());
    games.sort_unstable();
    games.dedup();
    let has_unknown = ALL_CLIPS.with(|all| all.borrow().iter().any(|c| c.game.is_empty()));
    let mut names = vec![localize(window, "All games").to_string()];
    names.extend(games.iter().cloned());
    if has_unknown && !games.is_empty() { names.push(localize(window, "Unknown game").to_string()); }
    // The dropdown is positional, the selection is by identity: choices[i] is the game behind entry i (None = All, "" = Unknown).
    let choices = game_choices(&games, has_unknown && !games.is_empty());
    let (selected_game, wanted) = resolve_game(SELECTED_GAME.with(|g| g.borrow().clone()), &choices);
    SELECTED_GAME.with(|g| *g.borrow_mut() = selected_game.clone());
    GAME_CHOICES.with(|c| *c.borrow_mut() = choices);
    window.set_library_game(wanted as i32);
    window.set_library_games(ModelRc::new(VecModel::from(names.iter().map(|n| slint::SharedString::from(n.as_str())).collect::<Vec<_>>())));
    let rows: Vec<Clip> = ALL_CLIPS.with(|all| {
        all.borrow().iter()
            .filter(|c| text.is_empty() || c.name.to_lowercase().contains(&text))
            .filter(|c| selected_game.as_ref().is_none_or(|g| c.game.as_str() == g.as_str()))
            .filter(|c| match mode { 1 => c.mode == "Recording", 2 => c.mode == "Instant Replay", _ => true })
            .cloned().collect()
    });
    window.set_clips(ModelRc::new(VecModel::from(rows)));
    window.set_selected_count(0);
}

/// Markers belong to full Recordings; a clip inside a game folder is named `Game/Recording_x.mp4`, so judge the file part.
fn is_recording(name: &str) -> bool {
    model::mode_of(name.rsplit('/').next().unwrap_or(name)) == "Recording"
}

#[cfg(test)]
mod recording_name_tests {
    use super::is_recording;
    #[test]
    fn a_recording_is_recognised_inside_and_outside_game_folders() {
        assert!(is_recording("Recording_2026.mp4"));
        assert!(is_recording("Hades/Recording_2026.mp4"));
        assert!(!is_recording("Hades/Replay_2026.mp4"));
        assert!(!is_recording("Recording_folder/Replay_x.mp4")); // only the file part counts
        assert!(!is_recording("clip.mp4"));
    }
}

/// Dropdown entries as game identities: All, each game (sorted by the caller), then Unknown ("") when some clips sit outside any folder.
fn game_choices(games: &[String], with_unknown: bool) -> Vec<Option<String>> {
    let mut choices: Vec<Option<String>> = vec![None];
    choices.extend(games.iter().cloned().map(Some));
    if with_unknown { choices.push(Some(String::new())); }
    choices
}

/// Keep the remembered game selected by identity: its new position, or All when the game is gone.
fn resolve_game(selected: Option<String>, choices: &[Option<String>]) -> (Option<String>, usize) {
    match selected.and_then(|g| choices.iter().position(|c| c.as_deref() == Some(g.as_str())).map(|i| (Some(g), i))) {
        Some(found) => found,
        None => (None, 0),
    }
}

#[cfg(test)]
mod game_selection_tests {
    use super::*;
    fn names(v: &[&str]) -> Vec<String> { v.iter().map(|s| s.to_string()).collect() }

    #[test]
    fn selection_follows_the_game_when_a_new_one_sorts_ahead() {
        let before = game_choices(&names(&["Hades", "Zelda"]), true);
        let (sel, idx) = resolve_game(Some("Zelda".into()), &before);
        assert_eq!((sel.as_deref(), idx), (Some("Zelda"), 2));
        // "Apex" appears and sorts first: the index of Zelda moves, the selection must not.
        let after = game_choices(&names(&["Apex", "Hades", "Zelda"]), true);
        let (sel, idx) = resolve_game(sel, &after);
        assert_eq!((sel.as_deref(), idx), (Some("Zelda"), 3));
    }
    #[test]
    fn unknown_is_an_identity_and_a_vanished_game_falls_back_to_all() {
        let choices = game_choices(&names(&["Hades"]), true);
        assert_eq!(resolve_game(Some(String::new()), &choices), (Some(String::new()), 2));
        assert_eq!(resolve_game(Some("Gone".into()), &choices), (None, 0));
        // Unknown is only offered next to at least one game.
        assert_eq!(resolve_game(Some(String::new()), &game_choices(&[], false)), (None, 0));
    }
}

#[derive(Clone, Default)]
struct GalleryMeta {
    duration: String,
    thumb: Option<slint::Image>,
}

fn clip_identity(clip: &Clip) -> String {
    format!("{}|{}", clip.size, clip.modified)
}

#[cfg(feature = "layer")]
thread_local! { static PARKED: RefCell<Option<editor_session::Parked>> = const { RefCell::new(None) }; }

/// Remembers the open editing session while the overlay is hidden. False when no clip is being edited.
#[cfg(feature = "layer")]
fn park_session(window: &MainWindow) -> bool {
    let name = window.get_editor_name().to_string();
    if window.get_page() != "editor" || name.is_empty() { PARKED.with(|p| *p.borrow_mut() = None); return false; }
    let identity = ALL_CLIPS.with(|all| all.borrow().iter().find(|c| c.name == name).map(clip_identity)).unwrap_or_default();
    PARKED.with(|p| *p.borrow_mut() = Some(editor_session::Parked { name, identity, playhead_ms: window.get_editor_playhead_ms().max(0.0) as u64 }));
    true
}

/// The overlay is about to show again: bring a parked session back (true) or tell the caller to start at the dashboard.
/// The player is reloaded lazily, paused at the saved playhead; an export running in Core is only displayed, never restarted.
#[cfg(feature = "layer")]
fn resume_session(window: &MainWindow) -> bool {
    let Some(parked) = PARKED.with(|p| p.borrow_mut().take()) else { return false };
    if window.get_page() != "editor" { return false; }
    let current = ALL_CLIPS.with(|all| all.borrow().iter().find(|c| c.name == parked.name).map(clip_identity));
    match editor_session::decide(&parked, current.as_deref()) {
        editor_session::Resume::Keep { playhead_ms } => {
            // A destructive confirmation never survives hiding the overlay.
            clear_destroy_ack(window);
            player::RESUME_AT.with(|r| r.set(Some(playhead_ms as f64 / 1000.0)));
            // The released player reported its initial 0 while hidden; the saved position is the truth.
            window.set_editor_playhead_ms(playhead_ms as f32);
            window.invoke_open_clip(parked.name.as_str().into());
            window.set_paused(true);
            true
        }
        editor_session::Resume::Reload => {
            // The file under this name changed: stale edits and any destructive acknowledgement must not apply to it.
            clear_destroy_ack(window);
            window.invoke_open_editor(parked.name.as_str().into());
            true
        }
        editor_session::Resume::Drop => {
            clear_destroy_ack(window);
            window.set_editor_name("".into());
            false
        }
    }
}

/// "m:ss", or "h:mm:ss" from one hour.
pub(crate) fn format_duration(ms: u64) -> String {
    let secs = ms / 1000;
    if secs >= 3600 { format!("{}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60) } else { format!("{}:{:02}", secs / 60, secs % 60) }
}

fn apply_gallery_cache(row: &mut Clip) {
    let id = clip_identity(row);
    GALLERY_META.with(|m| {
        if let Some((cached, meta)) = m.borrow().get(row.name.as_str()) {
            if *cached == id {
                row.duration = meta.duration.as_str().into();
                if let Some(image) = &meta.thumb { row.thumb = image.clone(); row.has_thumb = true; }
            }
        }
    });
}

/// A gallery result arrived: remember it by clip identity and update the clip's row (library list and the filtered model).
fn gallery_item_arrived(window: &MainWindow, name: &str, tag: &str, duration_ms: Option<u64>, thumb: Option<std::path::PathBuf>) {
    let meta = GalleryMeta { duration: duration_ms.map(format_duration).unwrap_or_default(), thumb: thumb.and_then(|p| slint::Image::load_from_path(&p).ok()) };
    let identity = ALL_CLIPS.with(|all| all.borrow().iter().find(|c| c.name == name).map(clip_identity));
    // The clip must still be the file the job was asked about (Replace/Restore under the same name changes its identity).
    let Some(identity) = identity.filter(|id| id == tag) else { return };
    GALLERY_META.with(|m| { m.borrow_mut().insert(name.to_owned(), (identity, meta.clone())); });
    let apply = |c: &mut Clip| {
        c.duration = meta.duration.as_str().into();
        if let Some(image) = &meta.thumb { c.thumb = image.clone(); c.has_thumb = true; }
    };
    ALL_CLIPS.with(|all| { if let Some(c) = all.borrow_mut().iter_mut().find(|c| c.name == name) { apply(c); } });
    if let Some(model) = window.get_clips().as_any().downcast_ref::<VecModel<Clip>>() {
        for i in 0..model.row_count() {
            if let Some(mut c) = model.row_data(i) {
                if c.name == name { apply(&mut c); model.set_row_data(i, c); break; }
            }
        }
    }
}

/// Names in the visible range that still have no cached metadata (at most 12; the newest request wins in the worker).
fn gallery_wanted(window: &MainWindow, first: i32, last: i32) -> Vec<(String, String)> {
    let model = window.get_clips();
    let (first, last) = (usize::try_from(first).unwrap_or(0), usize::try_from(last).unwrap_or(0));
    (first..=last.saturating_add(1)).filter_map(|i| model.row_data(i)).filter(|c| {
        GALLERY_META.with(|m| m.borrow().get(c.name.as_str()).is_none_or(|(id, _)| *id != clip_identity(c)))
    }).map(|c| (c.name.to_string(), clip_identity(&c))).take(12).collect()
}

#[cfg(test)]
mod gallery_tests {
    use super::format_duration;
    #[test]
    fn durations_read_like_a_player_clock() {
        assert_eq!(format_duration(0), "0:00");
        assert_eq!(format_duration(65_400), "1:05");
        assert_eq!(format_duration(3_600_000), "1:00:00");
        assert_eq!(format_duration(5_025_000), "1:23:45");
    }
}

fn clip_row(file: ClipFile) -> Clip {
    let name = std::ffi::OsString::from(&file.name);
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
    let mut row = Clip {
        name: name.to_string_lossy().as_ref().into(),
        size: format!("{} B", file.bytes).into(),
        modified: modified.into(),
        selected: false,
        mode: file.mode.into(),
        game: file.game.as_str().into(),
        duration: "".into(),
        thumb: slint::Image::default(),
        has_thumb: false,
        base: name.to_string_lossy().rsplit(['/', '\\']).next().unwrap_or_default().into(),
    };
    apply_gallery_cache(&mut row);
    row
}

#[cfg(test)]
mod audio_status_tests {
    use super::{audio_status_text, worker::AudioStatus};

    fn s(f: impl FnOnce(&mut AudioStatus)) -> AudioStatus {
        let mut s = AudioStatus { running: true, ..AudioStatus::default() };
        f(&mut s);
        s
    }

    #[test]
    fn says_nothing_unless_a_capture_is_running() {
        assert_eq!(audio_status_text(None), "");
        let stopped = AudioStatus { captured: vec!["Zen".into()], ..AudioStatus::default() };
        assert_eq!(audio_status_text(Some(&stopped)), "");
    }

    #[test]
    fn skipped_apps_are_never_reported_as_recorded() {
        let text = audio_status_text(Some(&s(|s| s.skipped = vec!["Zen".into()])));
        assert!(text.contains("Not recorded: Zen") && !text.contains("Recording"), "{text}");
    }

    #[test]
    fn unconfirmed_support_says_trying_not_recording() {
        let text = audio_status_text(Some(&s(|s| { s.captured = vec!["Zen".into()]; s.unconfirmed = true; })));
        assert!(text.starts_with("Trying to record: Zen") && !text.contains("Recording:"), "{text}");
        let ok = audio_status_text(Some(&s(|s| s.captured = vec!["Zen".into()])));
        assert_eq!(ok, "Recording: Zen.");
    }
}
