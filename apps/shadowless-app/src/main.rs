mod tray;
mod tray_icons;
#[cfg(unix)]
mod termination;
mod editor_dirty;
mod library_view;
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
#[cfg(test)]
mod ui_state;
mod video_geometry;
mod language;
mod selftest;
mod staging;
mod system_page;
mod system_ui;
mod dialogs;
mod capture_overlays;
mod input_playback;
mod worker;
mod audio_plan;
mod audio_exclusions;
mod mic_meter;
mod editor_audio;
mod mixer;
#[cfg(any(feature = "mpv", test))]
mod playback_mix;
#[cfg_attr(not(feature = "layer"), allow(dead_code))]
mod editor_session;
mod win_capture;

use chrono::{DateTime, Utc};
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

#[cfg(any(feature = "layer", windows))]
thread_local! {
    static RESIDENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static IDLE_UNLOAD_TIMER: std::cell::RefCell<Option<slint::Timer>> = const { std::cell::RefCell::new(None) };
    #[cfg(windows)]
    static START_TRAY_ACTION: std::cell::Cell<Option<tray::TrayAction>> = const { std::cell::Cell::new(None) };
}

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
    {
        let backend = slint::BackendSelector::new().renderer_name("femtovg".into());
        #[cfg(windows)]
        let backend = if dev_monitor().is_some() {
            backend.with_winit_window_attributes_hook(|attributes| attributes.with_active(false))
        } else {
            backend
        };
        backend.select()?;
    }
    #[cfg(feature = "layer")]
    let layer_hooks = if options.layer { Some(layer_host::install()?) } else { None };
    let window = MainWindow::new()?;
    window.set_advanced_app_audio(shadowless_client::ADVANCED_APP_AUDIO);
    window.global::<ComboLabels>().on_index_of(|values, current| {
        values.iter().position(|value| value == current).map_or(-1, |index| index as i32)
    });
    window.global::<ComboLabels>().on_digits_only(|text| {
        text.chars().filter(char::is_ascii_digit).take(4).collect::<String>().into()
    });
    #[cfg(feature = "layer")]
    if let Some(hooks) = layer_hooks.as_ref() {
        window.global::<Theme>().set_overlay(true);
        let weak = window.as_weak();
        // Navigation contract (RC3 Stage B): popup/dialog -> explicit full screen -> unsaved edits confirmation ->
        // Dashboard directly -> only on the Dashboard the overlay hides. See `escape_action`.
        *hooks.escape.borrow_mut() = Some(Box::new(move || weak.upgrade().map_or(layer_host::EscapeAction::Hide, |w| escape_action(&w))));
        let weak = window.as_weak();
        *hooks.rebinding.borrow_mut() = Some(Box::new(move || weak.upgrade().is_some_and(|w| !w.global::<Rebind>().get_id().is_empty())));
        // Whatever closed the surface, Core must learn it so the next hotkey press opens the dashboard again.
        let weak_hidden = window.as_weak();
        *hooks.hidden.borrow_mut() = Some(Box::new(move || {
            if dialogs::suppressed() { return; }
            // Hiding preserves the view, editor interval and audio selection, and staged Settings.
            // Core keeps any export running. Everything that
            // only made sense on screen ends: playback pauses and the player's GL resources are released.
            if let Some(w) = weak_hidden.upgrade() {
                stop_rebinding(&w);
                // Revised contract (RC4 physical test): the Quick Editor is the only view that comes back after a normal hide.
                // Everything else (Dashboard, Library, Player, Settings) reopens on the Dashboard; the player's resources are
                // released. Staged Settings never reach this point through a user hide (refused first).
                let parked = park_session(&w);
                if !parked { CLIP_GENERATION.with(|g| g.set(g.get() + 1)); }
                player::OVERLAY_HIDDEN.with(|h| h.set(true));
                mic_meter::set_overlay_visible(&w, false, "");
                w.invoke_leave_player();
                player::OVERLAY_HIDDEN.with(|h| h.set(false));
                w.invoke_gallery_cancel();
                if parked { w.set_paused(true); }
                else if !settings_dirty(&w) && w.get_page() != "editor" {
                    w.set_page("dashboard".into());
                }
            }
            // The wish is recorded first (never lost); the wake-up is best effort because the worker also reconciles it.
            worker::want_overlay(false);
            if let Some(actions) = staging::current_actions() { let _ = actions.try_send(worker::Command::OverlayClosed); }
            if let Some(w) = weak_hidden.upgrade() { arm_idle_unload(&w); }
        }));
        let weak = window.as_weak();
        window.on_hide_overlay(move || { if let Some(w) = weak.upgrade() { if !refuse_hide(&w) { let _ = w.hide(); } } });
    }
    #[cfg(windows)]
    {
        window.global::<Theme>().set_overlay(true);
        let weak = window.as_weak();
        window.on_hide_overlay(move || {
            if let Some(w) = weak.upgrade() {
                hide_windows_overlay(&w);
            }
        });
    }
    {
        let weak = window.as_weak();
        window.on_close_requested(move || {
            let Some(w) = weak.upgrade() else { return };
            if !contextual_close(&w) {
                w.invoke_hide_overlay();
            }
        });
        let weak = window.as_weak();
        window.on_escape_pressed(move || {
            let Some(w) = weak.upgrade() else { return };
            if !contextual_close(&w) {
                w.invoke_hide_overlay();
            }
        });
    }
    // The bundle is registered by the first component, so select the language after creating it.
    select_language(&window);
    window.set_version_text(env!("SHADOWLESS_BUILD_VERSION").into());
    // Tray / notification-area entry: one per running instance, available while the overlay is hidden. No tray host is fine.
    if cfg!(windows) || options.layer {
        let weak = window.as_weak();
        let handler: tray::Handler = std::sync::Arc::new(move |action| {
            let weak = weak.clone();
            let _ = slint::invoke_from_event_loop(move || if let Some(w) = weak.upgrade() { tray_action(&w, action); });
        });
        TRAY.with(|t| *t.borrow_mut() = tray::Tray::start(handler, tray_labels(&window)));
    }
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
            Some(("editor-busy", clip)) => {
                // Capture aid (UI-state mock, no real export): the editor shows a running export so the quit dialogs can be shown.
                let (weak, clip) = (window.as_weak(), clip.to_owned());
                slint::Timer::single_shot(Duration::from_millis(800), { let (weak, clip) = (weak.clone(), clip.clone()); move || if let Some(w) = weak.upgrade() { w.invoke_open_editor(clip.as_str().into()); } });
                slint::Timer::single_shot(Duration::from_millis(3500), move || if let Some(w) = weak.upgrade() { w.set_editor_busy(true); w.set_editor_progress(40); });
            }
            Some(("editor-export", clip)) => {
                // Capture aid: runs the real copy export with merged audio from 2 s to 9 s.
                let (weak, clip) = (window.as_weak(), clip.to_owned());
                slint::Timer::single_shot(Duration::from_millis(800), { let (weak, clip) = (weak.clone(), clip.clone()); move || if let Some(w) = weak.upgrade() { w.invoke_open_editor(clip.as_str().into()); } });
                slint::Timer::single_shot(Duration::from_millis(5000), move || if let Some(w) = weak.upgrade() {
                    w.set_editor_start_ms(2000.0);
                    w.set_editor_end_ms(9000.0);
                    w.set_editor_merge(true);
                    w.invoke_audio_merge_changed();
                    w.invoke_export_trim();
                });
            }
            Some(("editor-recovery", clip)) => {
                // Layout capture aid: synthetic fixtures (NOT Core data) for the dialogs that Core does not serve yet.
                let (weak, clip) = (window.as_weak(), clip.to_owned());
                slint::Timer::single_shot(Duration::from_millis(800), { let (weak, clip) = (weak.clone(), clip.clone()); move || if let Some(w) = weak.upgrade() { w.invoke_open_editor(clip.as_str().into()); } });
                slint::Timer::single_shot(Duration::from_millis(4500), move || if let Some(w) = weak.upgrade() {
                    w.set_recovery_retention("Kept 24 h".into());
                    w.set_recovery_usage("2 versions · 3.6 GB".into());
                    w.set_recovery_entries(ModelRc::new(VecModel::from(vec![
                        RecoveryEntry { id: "a".into(), name: "Recording_demo.mp4".into(), size: "1.8 GB".into(), when: "2 h ago".into(), expires: "expires in 22 h".into(), replaced_by: "Recording_demo.mp4".into(), duration: "".into(), thumb: Default::default(), has_thumb: false },
                        RecoveryEntry { id: "b".into(), name: "Boss_fight.mp4".into(), size: "1.8 GB".into(), when: "yesterday".into(), expires: "expires in 3 h".into(), replaced_by: "".into(), duration: "".into(), thumb: Default::default(), has_thumb: false },
                    ])));
                    w.set_recovery_open(true);
                });
            }
            _ => window.set_page(page.as_str().into()),
        }
    }
    CLIPS_ROOT.with(|r| *r.borrow_mut() = options.clips_dir.clone());
    // On Windows libmpv is delay-loaded: without it (or its driver-provided Vulkan loader) the app still starts and
    // only clip playback is disabled.
    #[cfg(feature = "mpv")]
    let _player = match player::available() {
        Ok(()) => Some(player::attach(&window, options.clips_dir.clone(), endpoint.as_ref().ok().cloned())),
        Err(reason) => {
            eprintln!("shadowless-app: clip playback disabled: {reason}");
            playback_unavailable(&window, "Playback is unavailable on this PC: libmpv or one of its system libraries (such as the Vulkan loader installed by GPU drivers) could not be loaded.");
            None
        }
    };
    #[cfg(not(feature = "mpv"))]
    playback_unavailable(&window, "Playback is unavailable: this build does not include libmpv.");
    // The player has its own notifier, which also calls this. The software renderer has none: see `FRAMES_REPORTED`.
    #[cfg(windows)]
    {
        #[cfg(feature = "mpv")]
        let player = _player.is_some();
        #[cfg(not(feature = "mpv"))]
        let player = false;
        if !player {
            let weak = window.as_weak();
            let _ = window.window().set_rendering_notifier(move |state, _| if let Some(w) = weak.upgrade() { on_windows_frame(&w, &state); });
        }
    }
    // Resident: the launcher's dashboard (Linux layer surface, Windows window). Hidden until Core's interactive flag
    // turns on; ends with Core.
    let resident = options.resident && (options.layer || cfg!(windows));
    eprintln!(
        "shadowless-app: starting version={} layer={} resident={}",
        env!("SHADOWLESS_BUILD_VERSION"),
        options.layer,
        resident
    );
    #[cfg(feature = "layer")]
    let _visibility = match (endpoint.as_ref(), layer_hooks) {
        (Ok(endpoint), Some(hooks)) => Some(dialogs::watch(endpoint.clone(), &window, hooks, resident)?),
        _ => None,
    };
    let _worker = start_worker(&window, endpoint, options.clips_dir, resident)?;
    // SIGTERM/SIGINT: the normal quit path on the UI thread (window hidden, tray dropped, loop left), then `run`'s
    // locals drop in reverse order: worker, player, window.
    #[cfg(unix)]
    let _termination = termination::install({
        let weak = window.as_weak();
        move || {
            if let Some(window) = weak.upgrade() {
                let _ = window.hide();
            }
            TRAY.with(|t| t.borrow_mut().take());
            let _ = slint::quit_event_loop();
        }
    });
    #[cfg(any(feature = "layer", windows))]
    if resident {
        // Resident dashboard: no window until Core's interactive flag turns on; the process outlives each presentation.
        RESIDENT.with(|r| r.set(true));
        // Windows: the close button hides the dashboard and tells Core (Core and the tray keep running).
        #[cfg(windows)]
        window.window().on_close_requested({
            let weak = window.as_weak();
            move || {
                if let Some(w) = weak.upgrade() {
                    if refuse_hide(&w) { return slint::CloseRequestResponse::KeepWindowShown; }
                    // Everything a hide does, the player and the microphone meter included: Core's echo finds it hidden.
                    #[cfg(windows)]
                    {
                        hide_windows_overlay_now(&w);
                        return slint::CloseRequestResponse::HideWindow;
                    }
                    #[cfg(not(windows))]
                    stop_rebinding(&w);
                }
                worker::want_overlay(false);
                if let Some(actions) = staging::current_actions() { let _ = actions.try_send(worker::Command::OverlayClosed); }
                if let Some(w) = weak.upgrade() { arm_idle_unload(&w); }
                slint::CloseRequestResponse::HideWindow
            }
        });
        #[cfg(windows)]
        {
            hide_on_focus_loss(&window);
            START_TRAY_ACTION.with(|a| a.set(match options.tray_action.as_ref().and_then(|action| action.to_str()) {
                Some("folder") => Some(tray::TrayAction::OpenFolder),
                Some("settings") => Some(tray::TrayAction::Settings),
                Some("quit") => Some(tray::TrayAction::Quit),
                _ => None,
            }));
            arm_idle_unload(&window);
        }
        slint::run_event_loop_until_quit()?;
        return Ok(());
    }
    // Standalone Quick Editor handler: works immediately even without Core (e.g. --open-editor or
    // clicking "Quick Edit" from the player). When Core connects, `bind_actions` replaces this with
    // the full Core-backed handler that also requests overview thumbnails and keyframes.
    {
        let weak = window.as_weak();
        window.on_open_editor(move |name| {
            let Some(window) = weak.upgrade() else { return };
            window.set_editor_name(name.clone());
            window.set_current_name(name.clone());
            window.set_editor_playhead_ms(0.0);
            window.set_editor_start_ms(0.0);
            window.set_editor_end_ms(0.0);
            window.set_editor_duration_ms(0);
            window.set_editor_status("".into());
            window.set_page("editor".into());
            window.invoke_open_clip(name);
        });
    }
    // 0.4.1 Visual-verification / direct-open CLI hooks (`--open-player <clip>`, `--open-editor <clip>`).
    if let Some(clip) = options.open_player.as_ref().or(options.open_editor.as_ref()) {
        let open_editor = options.open_editor.is_some();
        if let Some(parent) = clip.parent().filter(|p| !p.as_os_str().is_empty()) {
            CLIPS_ROOT.with(|r| *r.borrow_mut() = Some(parent.to_path_buf()));
        }
        let name = clip
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| clip.to_string_lossy().into_owned());
        if open_editor {
            window.invoke_open_editor(name.into());
        } else {
            window.set_current_name(name.as_str().into());
            window.set_page("player".into());
            window.invoke_open_clip(name.into());
        }
    }
    #[cfg(windows)]
    {
        show_windows_overlay(&window);
    }
    window.run()?;
    Ok(())
}

/// The video area is see-through: without libmpv it would show whatever is behind the overlay as if it were the clip.
fn playback_unavailable(window: &MainWindow, why: &str) {
    window.set_player_error(why.into());
    window.set_preview_state("failed".into());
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
    exit_when_core_gone: bool,
) -> io::Result<Worker> {
    let weak = window.as_weak();
    Worker::start(endpoint, clips_dir, exit_when_core_gone, move |update| {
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
pub(crate) fn localize_message(window: &MainWindow, text: &str) -> slint::SharedString { localize(window, text) }
fn localize(window: &MainWindow, text: &str) -> slint::SharedString {
    let tr = window.global::<Tr>();
    let Some((key, args)) = i18n::classify(text) else { return text.into() };
    let arg = |i: usize| args.get(i).map_or_else(Default::default, |a| {
        // A few arguments are themselves translatable labels.
        tr.invoke_message(a.as_str().into(), a.as_str().into(), "".into())
    });
    let (a, b) = match key {
        "Could not {}: {}" => (arg(0), args[1].as_str().into()),
        _ if args.len() == 2 => (args[0].as_str().into(), args[1].as_str().into()),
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
        Update::CaptureOverlays(scene) => capture_overlays::load(window, scene),
        Update::CaptureOverlaysSaved(result) => capture_overlays::saved(window, result),
        Update::Connected(dashboard, actions) => {
            bind_actions(window, actions);
            apply_dashboard(window, dashboard);
        }
        Update::ActionFinished(dashboard) => {
            apply_dashboard(window, dashboard);
            window.set_action_pending(false);
            quit_progress(window);
            staging::pump(window);
        }
        Update::Overlay(on) => {
            #[cfg(any(feature = "layer", windows))]
            if RESIDENT.with(|r| r.get()) {
                #[cfg(feature = "layer")]
                if dialogs::suppressed() { return; }
                apply_overlay_visibility(window, on);
            }
            #[cfg(not(any(feature = "layer", windows)))]
            let _ = (window, on);
        }
        #[cfg(windows)]
        Update::Unload => if idle_unload_allowed(window) {
            eprintln!("shadowless-app: hidden and unused; closing to free RAM");
            TRAY.with(|t| t.borrow_mut().take());
            let _ = slint::quit_event_loop();
        } else if let Some(actions) = staging::current_actions() {
            let _ = actions.try_send(worker::Command::AppStays);
        },
        Update::CoreGone => { TRAY.with(|t| t.borrow_mut().take()); let _ = slint::quit_event_loop(); }
        Update::Quit(attempt, error) => match error {
            // Core really shut down: leave whatever attempt this answers (a late acknowledgement still counts).
            None => { TRAY.with(|t| t.borrow_mut().take()); let _ = slint::quit_event_loop(); }
            // A refusal only concerns the attempt that asked: a stale answer must not disturb a newer one.
            Some(error) if attempt == QUIT_ATTEMPT.with(std::cell::Cell::get) && QUIT.with(std::cell::Cell::get) == QuitState::Quitting => {
                quit_reset(window);
                staging::notify(window, &format!("Could not shut down: {error}"));
            }
            Some(_) => {}
        },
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
            EditorUpdate::Probed { generation, duration_ms, audio, titles, keyframe_cut, thumbs, layout } => {
                if !current_editor_request(window, generation) { return; }
                window.set_editor_detail_span(0.0);
                window.set_editor_duration_ms(i32::try_from(duration_ms).unwrap_or(i32::MAX));
                window.set_editor_start_ms(0.0);
                window.set_editor_end_ms(duration_ms as f32);
                window.set_editor_thumbs(ModelRc::new(VecModel::from(vec![slint::Image::default(); thumbs])));
                let selection = editor_audio::Selection::new(audio.clone(), &titles, layout.as_ref());
                window.set_editor_audio_inferred(selection.inferred);
                EDITOR_AUDIO.with(|state| *state.borrow_mut() = selection);
                window.set_editor_tracks(ModelRc::new(VecModel::from(audio.into_iter().map(|index| {
                    TrackRow { index: index as i32, on: true, wave: slint::Image::default() }
                }).collect::<Vec<_>>())));
                window.set_editor_merge(false);
                window.set_editor_keyframe_cut(keyframe_cut);
                window.set_editor_keyframes_loading(keyframe_cut);
                refresh_editor_cut(window);
                refresh_editor_audio(window);
                window.set_editor_status("".into());
            }
            EditorUpdate::Keyframes { generation, result } => {
                if !current_editor_request(window, generation) { return; }
                window.set_editor_keyframes_loading(false);
                EDITOR_KEYFRAMES.with(|keys| *keys.borrow_mut() = result.unwrap_or_default());
                refresh_editor_cut(window);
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
                // Only our own job's progress; another client's export must not turn this editor busy.
                if ACTIVE_JOB.with(std::cell::Cell::get).is_some() {
                    window.set_editor_busy(true);
                    window.set_editor_progress(i32::from(pct));
                }
            }
            EditorUpdate::Outcome { job, result } => {
                media_jobs::replace_ended(job);
                // Only the outcome of the job this editor submitted counts; anything else is somebody else's export.
                if ACTIVE_JOB.with(std::cell::Cell::get) != Some(job) { return; }
                ACTIVE_JOB.with(|a| a.set(None));
                let was_replace = ACTIVE_JOB_OVERWRITE.with(|o| o.replace(false));
                window.set_editor_busy(false);
                window.set_action_pending(false);
                match result {
                    Ok(name) => {
                        // The state this job was SUBMITTED with becomes the clean baseline; edits made since stay unsaved.
                        DIRTY.with(|d| d.borrow_mut().export_done(job));
                        window.set_editor_progress(100);
                        window.set_editor_status(localize(window, &format!("Saved as {name}")));
                        quit_progress(window);
                        if let PostExportNav::OpenPlayer { clip, paused } =
                            post_export_nav(Ok(name.as_str()), was_replace, window.get_page().as_str())
                        {
                            #[cfg(feature = "mpv")]
                            if paused {
                                player::RESUME_AT.with(|r| r.set(Some(0.0)));
                            }
                            window.set_editor_duration_ms(0);
                            window.set_current_name(clip.as_str().into());
                            window.set_page("player".into());
                            window.invoke_open_clip(clip.as_str().into());
                            if paused {
                                window.set_paused(true);
                            }
                        }
                    }
                    Err(failure) => {
                        // Failed or cancelled: every edit is still unsaved. Present the outcome, then settle a pending quit.
                        DIRTY.with(|d| d.borrow_mut().export_failed(job));
                        window.set_editor_progress(0);
                        match failure {
                            worker::ExportFailure::Insufficient { needed, available } => {
                                window.set_editor_status(localize(window, &format!("{} needed, {} free.", human_bytes(needed), human_bytes(available))));
                            }
                            worker::ExportFailure::Other(reason) => {
                                if reason.to_ascii_lowercase().contains("cancel") { window.set_editor_status(localize(window, "Export cancelled")); }
                                else { window.set_editor_status(localize(window, &format!("Trim failed: {reason}"))); }
                            }
                        }
                        quit_job_failed(window);
                    }
                }
            }
        },
        Update::Recovery(snapshot) => recovery_ui::apply(window, snapshot),
        Update::System(status) => system_ui::apply(window, status),
        Update::DiagnosticsDone(result) => system_ui::diagnostics_done(window, result),
        Update::InputAccess(message) => system_ui::access_done(window, &message),
        Update::RecoveryFailed(reason) => window.set_editor_status(localize(window, &format!("Recovery: {reason}"))),
        Update::Shortcuts(status) => {
            window.set_shortcut_backend(status.backend.as_str().into());
            window.set_shortcut_note(localize(window, &status.note));
            window.set_shortcut_counters(format!("↯ {} / {}", status.received, status.executed).into());
            let mut rows: Vec<_> = status.rows.into_iter()
                .map(|r| ShortcutRow { id: r.id.into(), trigger: r.trigger.into(), state: r.state.into() })
                .collect();
            rows.sort_by_key(|r| shortcut_display_rank(r.id.as_str()));
            window.set_saved_shortcut_rows(ModelRc::new(VecModel::from(rows.clone())));
            window.set_shortcut_rows(ModelRc::new(VecModel::from(rows)));
        }
        Update::ShortcutCaptureReady(token) => {
            let rebind = window.global::<Rebind>();
            if !rebind.get_id().is_empty() && worker::is_current_shortcut_capture(token) {
                rebind.set_ready(true);
            }
        }
        Update::ShortcutCaptured(token, trigger) => {
            let rebind = window.global::<Rebind>();
            let id = rebind.get_id();
            if !id.is_empty() && rebind.get_ready() && worker::is_current_shortcut_capture(token)
                && stage_shortcut(window, &id, Ok(trigger))
            {
                stop_rebinding(window);
            }
        }
        Update::AudioStatus(status) => window.set_audio_app_status(audio_status_text(status.as_ref()).into()),
        Update::AudioExclusions { fingerprint, apps } => {
            window.set_audio_exclusions_names(apps.join(", ").into());
            window.set_audio_exclusions_fingerprint(fingerprint.into());
        }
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
            refresh_audio(window);
            refresh_prefs(window);
        }
        Update::AudioLimits(limits) => {
            AUDIO_LIMITS.with(|l| l.set(limits));
            refresh_prefs(window);
        }
        Update::Settings(pairs) => {
            // Cleared choices are absent from the reply: start from "nothing stored".
            AUDIO.with(|a| {
                let mut a = a.borrow_mut();
                (a.output, a.input, a.app) = Default::default();
            });
            PREFS.with(|p| {
                let mut p = p.borrow_mut();
                p.committed = pairs.iter().filter(|(k, _)| is_pref_key(k)).cloned().collect();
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
                    "system_mute" => window.set_dash_system_muted(value == "on"),
                    "mic_mute" => window.set_dash_mic_muted(value == "on"),
                    "system_gain" => window.set_dash_system_volume(value.parse().unwrap_or(100)),
                    "mic_gain" => window.set_dash_mic_volume(value.parse().unwrap_or(100)),
                    "replay_secs" => window.set_setting_replay_secs(value.parse().unwrap_or(30)),
                    "codec" => window.set_setting_codec(value.into()),
                    "fps" => window.set_setting_fps(value.into()),
                    "game_folders" => window.set_setting_game_folders(value == "on"),
                    "icon" => {
                        window.global::<Theme>().set_accent_name(value.as_str().into());
                        window.set_look_icon(value.into());
                        sync_tray_state(window);
                    }
                    "indicator" => window.set_look_indicator(value == "on"),
                    "indicator_pos" => window.set_look_ipos(value.into()),
                    "notify_style" => window.set_look_nstyle(value.into()),
                    "notify_size" => window.set_look_nsize(value.into()),
                    "notify_pos" => window.set_look_npos(value.into()),
                    "notify_ms" => window.set_look_nms(value.parse().unwrap_or(3200)),
                    "sound" => window.set_look_sound(value == "on"),
                    "hide_overlay" => window.set_look_hidden(value == "on"),
                    "size_limit_mb" => window.set_look_limit(value.into()),
                    "autostart" => window.set_setting_autostart(value == "on"),
                    "presence" => window.set_setting_presence(value == "on"),
                    _ => {}
                }
            }
            // Everything the tray menu needs is known now: the capture state, the clips folder and the settings.
            #[cfg(windows)]
            if let Some(action) = START_TRAY_ACTION.with(std::cell::Cell::take) { tray_action(window, action); }
        }
        Update::AudioDegraded { reason, path, sources } => {
            let clip_name = std::path::Path::new(&path)
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|n| !n.is_empty());
            let title = match clip_name {
                Some(name) => format!("Replay saved with audio warning ({name})"),
                None => "Replay saved with audio warning".to_string(),
            };
            let mut lines = vec![format!("Reason: {reason}")];
            for (name, why) in sources {
                if why.is_empty() {
                    lines.push(format!("• {name}"));
                } else {
                    lines.push(format!("• {name}: {why}"));
                }
            }
            window.set_audio_degraded_reason(title.into());
            window.set_audio_degraded_details(lines.join("\n").into());
            window.set_audio_degraded_open(false);
        }
        Update::GameIdentity(st) => {
            window.set_detected_game(st.display_name.into());
            window.set_detected_exe(st.exe_name.into());
            window.set_detected_override(st.is_override);
        }
        Update::ClipsDir(dir) => {
            CLIPS_ROOT.with(|r| *r.borrow_mut() = dir.clone());
            window.set_dash_folder(dir.as_ref().map_or_else(Default::default, |d| display_path(&d.to_string_lossy())).into());
            window.set_dash_folder_full(dir.as_ref().map_or_else(Default::default, |d| d.to_string_lossy().into_owned()).into());
        }
        Update::Clips(clips, message) => {
            // Newest first across the whole library (game folders included); equal timestamps fall back to the name so the order is stable.
            CLIP_STATS.with(|s| *s.borrow_mut() = clips.iter().map(|c| (c.name.clone(), (c.modified.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()), c.bytes))).collect());
            let mut clips = clips;
            clips.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| a.name.cmp(&b.name)));
            let rows: Vec<Clip> = clips.into_iter().map(clip_row).collect();
            let live_names: std::collections::HashSet<String> = rows.iter().map(|c| c.name.to_string()).collect();
            GALLERY_META.with(|m| m.borrow_mut().retain(|k, _| live_names.contains(k)));
            let mut quick_games: Vec<slint::SharedString> = Vec::new();
            for c in &rows {
                let g = c.game.as_str();
                if !g.is_empty() && !quick_games.iter().any(|existing| existing.as_str().eq_ignore_ascii_case(g)) {
                    quick_games.push(slint::SharedString::from(g));
                }
            }
            quick_games.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()));
            quick_games.truncate(8);
            quick_games.push(slint::SharedString::from("Desktop"));
            window.set_library_quick_games(ModelRc::new(VecModel::from(quick_games)));
            let refresh_names: Vec<(String, String)> = rows
                .iter()
                .take(24)
                .filter(|c| !c.has_thumb)
                .map(|c| (c.name.to_string(), clip_identity(c)))
                .collect();
            ALL_CLIPS.with(|all| *all.borrow_mut() = rows);
            if window.get_lib_game_open() {
                if let Some(open_key) = LIB_OPEN_GAME.with(|g| g.borrow().clone()) {
                    let still_has = ALL_CLIPS.with(|all| all.borrow().iter().any(|c| c.game.as_str() == open_key));
                    if !still_has {
                        LIB_OPEN_GAME.with(|g| *g.borrow_mut() = None);
                        window.set_lib_game_open(false);
                    }
                }
            }
            apply_clip_filter(window);
            window.set_clips_message(localize(window, &message));
            window.set_selected_count(0);
            // F1/F4: immediately refresh thumbnails, durations, and metadata for recent/visible clips
            // using `clip_identity` + `worker::GALLERY_LATEST` so `gallery_item_arrived` accepts them.
            if !refresh_names.is_empty() {
                if let Some(actions) = staging::current_actions() {
                    let generation = worker::GALLERY_LATEST.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    let _ = actions.try_send(Command::GalleryThumbs { names: refresh_names, generation });
                }
            }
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

/// Input overlay settings, appended to `prefs` after the display label (indices 10..14); Core stores none by default.
/// Audio plan inputs, appended after the input keys (indices 15..18): mode and separation are read by the Audio
/// section; mic and system audio only feed the clip-track summary.
const AUDIO_PREF_KEYS: [(&str, &str); 11] = [
    ("audio_mode", "dual"), ("audio_separate", "game,chat,music,mic"), ("mic", "on"), ("system_audio", "on"),
    ("audio_app_choices", ""), ("app_audio_disabled", ""),
    ("mic_noise_suppression", "off"), ("mic_auto_sensitivity", "on"), ("mic_sensitivity_db", "-45"),
    ("replay_storage", "disk"), ("communications_audio", "on"),
];

const INPUT_PREF_KEYS: [(&str, &str); 5] = [
    ("input_layout", "none"), ("input_sidecar", "off"), ("input_corner", "bottom-left"), ("input_scale", "100"), ("input_opacity", "85"),
];

fn is_pref_key(key: &str) -> bool {
    PREF_KEYS.iter().chain(INPUT_PREF_KEYS.iter()).chain(AUDIO_PREF_KEYS.iter()).any(|(k, _)| *k == key) || WIN_KEYS.contains(&key)
}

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
        ("mic_noise_suppression", Some(v)) => match shadowless_client::parse_mic_noise_suppression(v) {
            Some(true) => "on".into(),
            _ => "off".into(),
        },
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
        values.extend(INPUT_PREF_KEYS.iter().map(|(k, d)| slint::SharedString::from(pref_value(&p, k, d))));
        values.extend(AUDIO_PREF_KEYS.iter().map(|(k, d)| slint::SharedString::from(pref_value(&p, k, d))));
        refresh_audio_plan(window, &p);
        values
    });
    window.set_prefs(ModelRc::new(VecModel::from(values)));
    // Dashboard resolution: only an explicitly configured one (the recorder's actual size is not exposed to the UI).
    let res = PREFS.with(|p| p.borrow().committed.iter().rev().find(|(k, _)| k == "resolution").map(|(_, v)| v.clone()).unwrap_or_default());
    window.set_capture_overlay_aspect(res.split_once('x')
        .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
        .filter(|&(w, h)| w > 0 && h > 0)
        .map_or(16.0 / 9.0, |(w, h)| w as f32 / h as f32));
    // On Windows it is a limit: the video can be smaller, and keeps the shape of the screen.
    let limit = if cfg!(windows) { "max " } else { "" };
    window.set_dash_resolution(if res.is_empty() || res == "source" { String::new() } else { format!("{limit}{res}") }.into());
    refresh_win(window);
}

thread_local! {
    static WIN: RefCell<Option<win_capture::Choices>> = const { RefCell::new(None) };
    static DISPLAYS: RefCell<Vec<(String, String)>> = RefCell::new(Vec::new());
    static PREFS: RefCell<Prefs> = RefCell::new(Prefs::default());
    static AUDIO: RefCell<AudioState> = RefCell::new(AudioState::default());
    static AUDIO_LIMITS: std::cell::Cell<audio_plan::Limits> = const { std::cell::Cell::new(audio_plan::Limits {
        max_tracks: 6, per_app: true, windows: cfg!(windows) }) };
}

/// Settings -> Audio: the clip tracks the saved (or staged) recording mode produces, and any limit that applies.
fn refresh_audio_plan(window: &MainWindow, p: &Prefs) {
    use shadowless_client::{AudioMode, Separation};
    let mode = AudioMode::parse(&pref_value(p, "audio_mode", "dual")).unwrap_or_default();
    let separate = Separation::parse(&pref_value(p, "audio_separate", "game,chat,music,mic")).unwrap_or_default();
    let mic = pref_value(p, "mic", "on") == "on";
    let system = pref_value(p, "system_audio", "on") != "off";
    let limits = AUDIO_LIMITS.with(|l| l.get());
    let (line, mut notice) = audio_plan::summary(mode, separate, system, mic, limits);
    let excluded = audio_exclusions::excluded(&pref_value(p, "audio_app_choices", ""), &pref_value(p, "app_audio_disabled", ""));
    let exclusions_supported = !(limits.windows && !limits.per_app);
    window.set_audio_exclusions_supported(exclusions_supported);
    // Before any capture: user exclusions cannot be honoured here, so say it where the tracks are summarised.
    if !exclusions_supported && system && excluded.iter().any(|app| !app.eq_ignore_ascii_case(shadowless_client::OWN_PLAYER_AUDIO_NAME)) {
        let line = "Excluded applications are still recorded on this PC: leaving them out needs Windows 11 (build 20348 or newer).";
        notice = if notice.is_empty() { line.into() } else { format!("{notice} {line}") };
    }
    window.set_audio_separate(ModelRc::new(VecModel::from(audio_plan::switches(separate).to_vec())));
    window.set_audio_tracks_summary(localize(window, &line));
    window.set_audio_mode_notice(localize(window, &notice));
    let candidates: Vec<slint::SharedString> = AUDIO.with(|a| a.borrow().devices.apps.iter()
        .filter(|app| !excluded.iter().any(|e| e.eq_ignore_ascii_case(app))).map(|app| app.as_str().into()).collect());
    window.set_audio_exclude_candidates(ModelRc::new(VecModel::from(candidates)));
    window.set_audio_excluded(ModelRc::new(VecModel::from(excluded.into_iter().map(slint::SharedString::from).collect::<Vec<_>>())));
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
    let has = |reason: &str| s.fallback.iter().any(|r| r == reason);
    if has("ReducedCapabilityStaticAudio") {
        parts.push("Per-app audio is unavailable on this recorder: applications are not recorded on separate tracks.".to_owned());
    }
    if has("DynamicAudioUsesAllOutputs") {
        parts.push("Per-app audio records apps on every output device; the selected system audio device does not limit it.".to_owned());
    }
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

fn is_output_device_id(id: &str) -> bool {
    // Linux PulseAudio/PipeWire monitors end in `.monitor`; Windows WASAPI render endpoints start with `{0.0.0.`.
    id == "default_output" || id.contains(".monitor") || id.starts_with("{0.0.0.")
}

fn refresh_audio(window: &MainWindow) {
    let default = localize(window, "System default");
    AUDIO.with(|a| {
        let a = a.borrow();
        let labels = |outputs: bool, first: &slint::SharedString| {
            let mut rows = vec![first.clone()];
            rows.extend(
                a.devices
                    .devices
                    .iter()
                    .filter(|(id, _)| is_output_device_id(id) == outputs && !id.starts_with("default_"))
                    .map(|(_, label)| label.as_str().into()),
            );
            ModelRc::new(VecModel::from(rows))
        };
        let current = |id: &str, fallback: &slint::SharedString| -> slint::SharedString {
            match a.devices.devices.iter().find(|(d, _)| d == id) {
                Some((_, label)) => label.as_str().into(),
                // Still chosen, and used again once it is back: the default must stay selectable.
                None if !id.is_empty() && !a.devices.devices.is_empty() => localize(window, "Not connected"),
                None => fallback.clone(),
            }
        };
        window.set_audio_output_labels(labels(true, &default));
        window.set_audio_input_labels(labels(false, &default));
        window.set_audio_app_hint(a.devices.apps.join(", ").into());
        window.set_audio_output_current(current(&a.output, &default));
        window.set_audio_input_current(current(&a.input, &default));
        window.set_audio_app_text(a.app.as_str().into());
        mic_meter::sync(window, &a.input);
    });
}

pub(crate) fn apply_audio_choice(window: &MainWindow, actions: &SyncSender<Command>, kind: &str, label: &str) {
    let default = localize(window, "System default");
    let want_output = kind == "output";
    let id_of = |label: &str| {
        AUDIO.with(|a| {
            let audio = a.borrow();
            audio
                .devices
                .devices
                .iter()
                .find(|(id, l)| l == label && is_output_device_id(id) == want_output)
                .or_else(|| audio.devices.devices.iter().find(|(_, l)| l == label))
                .map(|(id, _)| id.clone())
        })
    };
    let (key, value) = match kind {
        "output" | "input" => {
            let id = if label == default.as_str() { String::new() } else {
                // Unplugged since it was listed: never record the default as if it had been chosen.
                let Some(id) = id_of(label) else {
                    window.set_error_text(localize(window, "That audio device is no longer connected."));
                    return;
                };
                id
            };
            (if want_output { "output_device" } else { "input_device" }, id)
        }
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
    if key == "input_device" {
        let mic_dev = if value == "default" { String::new() } else { unescape_setting(&value) };
        mic_meter::sync(window, &mic_dev);
    }
    send_command(window, actions, Command::Setting(key.into(), value));
}

fn apply_dashboard(window: &MainWindow, dashboard: Dashboard) {
    if dashboard.connection != model::Connection::Connected {
        window.set_action_pending(false);
        stop_rebinding(window);
    }
    window.set_connection(dashboard.connection.text().into());
    window.set_replay(dashboard.replay);
    window.set_recording(dashboard.recording);
    window.set_capture_paused(dashboard.paused);
    let recording_action = dashboard.recording_action();
    let pause_action = dashboard.pause_action();
    window.set_recording_supported(dashboard.recording_supported());
    window.set_recording_action_enabled(recording_action.is_some());
    window.set_recording_action(recording_action.unwrap_or(Action::StartRecording));
    window.set_pause_action_enabled(pause_action.is_some());
    window.set_pause_action(pause_action.unwrap_or(Action::Pause));
    window.set_caps_summary(localize_caps(window, &dashboard.caps_summary()));
    window.set_error_text(localize(window, &dashboard.error));
    window.set_win_error(win_capture::hint(&dashboard.error).unwrap_or_default().into());
    window.set_last_event(localize(
        window,
        dashboard.last_event.as_deref().unwrap_or("Waiting for Core events"),
    ));
    sync_tray_state(window);
}

fn sync_tray_state(window: &MainWindow) {
    thread_local! {
        static TRAY_TIMER: RefCell<Option<(slint::Timer, u64)>> = const { RefCell::new(None) };
        static TRAY_FRAME: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
    }
    let error = window.get_error_text();
    let accent_name = window.global::<Theme>().get_accent_name();
    let accent = tray_icons::accent_rgb_from_name(accent_name.as_str());
    let replay = window.get_replay();
    let recording = window.get_recording();
    let paused = window.get_capture_paused();
    let saving = window.get_action_pending() && replay && error.is_empty();
    let frame = if cfg!(target_os = "linux") && !saving { 0 } else { TRAY_FRAME.with(|f| f.get()) };

    let (visual, tip) = if !error.is_empty() {
        (tray_icons::TrayVisual::Error, format!("Shadowless — Error: {error}"))
    } else if saving {
        (
            tray_icons::TrayVisual::Saving { accent, frame: frame % tray_icons::SAVING_FRAMES },
            "Shadowless — Saving replay…".into(),
        )
    } else if recording {
        let label = if paused { "Shadowless — Recording paused" } else { "Shadowless — Recording" };
        let rec_frame = if replay { frame % tray_icons::REPLAY_FRAMES } else { 0 };
        (tray_icons::TrayVisual::Recording { accent, replay, paused, frame: rec_frame }, label.into())
    } else if replay {
        (
            tray_icons::TrayVisual::Replay { accent, frame: frame % tray_icons::REPLAY_FRAMES },
            "Shadowless — Instant Replay active".into(),
        )
    } else {
        (tray_icons::TrayVisual::Idle, "Shadowless".into())
    };

    TRAY.with(|t| {
        if let Some(tray) = t.borrow().as_ref() {
            tray.set_state(visual, &tip);
        }
    });

    let animate_tray = if cfg!(target_os = "linux") {
        matches!(visual, tray_icons::TrayVisual::Saving { .. })
    } else {
        visual.is_animated()
    };
    if animate_tray {
        let step_ms = visual.step_ms();
        let steps = visual.frame_count();
        TRAY_TIMER.with(|slot| {
            let needs_timer = slot.borrow().as_ref().is_none_or(|(_, ms)| *ms != step_ms);
            if needs_timer {
                let timer = slint::Timer::default();
                let weak = window.as_weak();
                timer.start(slint::TimerMode::Repeated, Duration::from_millis(step_ms), move || {
                    let Some(w) = weak.upgrade() else { return };
                    TRAY_FRAME.with(|f| f.set((f.get().wrapping_add(1)) % steps));
                    sync_tray_state(&w);
                });
                *slot.borrow_mut() = Some((timer, step_ms));
            }
        });
    } else {
        TRAY_TIMER.with(|slot| { *slot.borrow_mut() = None; });
        TRAY_FRAME.with(|f| f.set(0));
    }
}

fn bind_actions(window: &MainWindow, actions: SyncSender<Command>) {
    capture_overlays::bind(window, actions.clone());
    let w = window.as_weak();
    let send = actions.clone();
    window.on_audio_exclusions_acknowledged(move |fingerprint| {
        let Some(window) = w.upgrade() else { return };
        match send.try_send(Command::AudioExclusionsResponse(Some(fingerprint.to_string()))) {
            Ok(()) => window.set_audio_exclusions_fingerprint("".into()),
            Err(err) => staging::notify(&window, &format!("Could not send command to Core: {err}")),
        }
    });
    let w = window.as_weak();
    let send = actions.clone();
    window.on_audio_exclusions_cancelled(move || {
        let Some(window) = w.upgrade() else { return };
        match send.try_send(Command::AudioExclusionsResponse(None)) {
            Ok(()) => window.set_audio_exclusions_fingerprint("".into()),
            Err(err) => staging::notify(&window, &format!("Could not send command to Core: {err}")),
        }
    });
    staging::set_actions(actions.clone());
    let setting_actions = actions.clone();
    let (trim_actions, cancel_actions, merge_actions) = (actions.clone(), actions.clone(), actions.clone());
    let delete_actions = actions.clone();
    let shared = actions.clone();
    let weak = window.as_weak();
    window.on_action(move |action| {
        if let Some(window) = weak.upgrade() {
            if !work_blocked_by_quit(&window) && !window.get_action_pending() && window.get_connection() == "Connected" {
                send_command(&window, &actions, Command::Action(action));
            }
        }
    });
    let recat_actions = shared.clone();
    let weak = window.as_weak();
    window.on_set_clip_game(move |name, game| {
        if let Some(window) = weak.upgrade() {
            if !window.get_action_pending() && window.get_connection() == "Connected" {
                // Release any active mpv file handle (critical on Windows) and cancel in-flight thumb probes before moving.
                if window.get_current_name() == name {
                    window.invoke_leave_player();
                }
                worker::GALLERY_LATEST.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                GALLERY_META.with(|m| { m.borrow_mut().remove(name.as_str()); });
                send_command(
                    &window,
                    &recat_actions,
                    Command::SetClipGame { name: name.to_string(), game: game.to_string() },
                );
            }
        }
    });
    let gid_refresh = shared.clone();
    window.on_refresh_game_identity(move || {
        let _ = gid_refresh.try_send(Command::RefreshGameIdentity);
    });
    let gid_override = shared.clone();
    let weak = window.as_weak();
    window.on_set_game_override(move |exe, display_name| {
        if let Some(window) = weak.upgrade() {
            if !window.get_action_pending() && window.get_connection() == "Connected" {
                send_command(
                    &window,
                    &gid_override,
                    Command::SetGameOverride { exe: exe.to_string(), display_name: display_name.to_string() },
                );
            }
        }
    });
    let gid_clear = shared.clone();
    let weak = window.as_weak();
    window.on_clear_game_override(move || {
        if let Some(window) = weak.upgrade() {
            if !window.get_action_pending() && window.get_connection() == "Connected" {
                send_command(&window, &gid_clear, Command::ClearGameOverride);
            }
        }
    });
    let weak = window.as_weak();
    window.on_delete_clip(move |name| {
        if let Some(window) = weak.upgrade() {
            if !window.get_action_pending() && window.get_connection() == "Connected" {
                if window.get_current_name() == name {
                    window.invoke_leave_player();
                }
                send_command(&window, &delete_actions, Command::Delete(name.to_string()));
            }
        }
    });
    editor_markers::connect(&window);
    {
        // Replay folder: native folder dialog. The overlay holds exclusive focus, so it is hidden while the dialog is open and
        // comes back on the Settings page afterwards. Cancel changes nothing; the picked path is only STAGED (Done applies it,
        // Core validates it and refuses a bad one), so a running recorder is never retargeted by the picker itself.
        let weak = window.as_weak();
        window.on_browse_folder(move || {
            let Some(window) = weak.upgrade() else { return };
            let start = CLIPS_ROOT.with(|r| r.borrow().as_ref().map(|p| p.to_string_lossy().into_owned())).unwrap_or_default();
            dialogs::pick(&window, start, |window, picked| match picked {
                Ok(Some(path)) if std::path::Path::new(&path).is_dir() => window.invoke_stage_setting("output_root".into(), path.into()),
                Ok(Some(path)) => window.set_editor_status(localize(window, &format!("Not a folder: {path}"))),
                Ok(None) => {}
                Err(why) => window.set_editor_status(localize(window, &why)),
            });
        });
        let weak_open = window.as_weak();
        window.on_open_folder(move || {
            if let Some(root) = CLIPS_ROOT.with(|r| r.borrow().clone()) {
                show_in_folder(&root);
                #[cfg(windows)]
                PREV_FOREGROUND.with(|p| p.set(0));
                if let Some(w) = weak_open.upgrade() { w.invoke_hide_overlay(); }
            }
        });
    }
    {
        // Show in folder: the clip's directory in the platform file manager, the file selected where that is supported.
        let weak_show = window.as_weak();
        window.on_show_in_folder(move |name| {
            let Some(root) = CLIPS_ROOT.with(|r| r.borrow().clone()) else { return };
            if name.contains("..") { return; }
            let path = root.join(name.as_str());
            show_in_folder(&path);
            #[cfg(windows)]
            PREV_FOREGROUND.with(|p| p.set(0));
            if let Some(w) = weak_show.upgrade() { w.invoke_hide_overlay(); }
        });
    }
    let weak = window.as_weak();
    window.on_open_editor(move |name| {
        if let Some(window) = weak.upgrade() {
            // Switching to ANOTHER clip with unsaved edits asks first (confirmed switches pass FORCE_OPEN).
            if !FORCE_OPEN.with(std::cell::Cell::get) && window.get_page() == "editor" && window.get_editor_name() != name && editor_dirty(&window) {
                leave_guarded(&window, Nav::Clip(name.to_string()), "editor-clip");
                return;
            }
            DIRTY.with(|d| d.borrow_mut().reset());
            let req = CLIP_GENERATION.with(|g| { g.set(g.get() + 1); g.get() });
            window.set_editor_detail_span(0.0);
            window.set_editor_name(name.clone());
            EDITOR_AUDIO.with(|state| *state.borrow_mut() = Default::default());
            EDITOR_KEYFRAMES.with(|keys| keys.borrow_mut().clear());
            window.set_editor_tracks(ModelRc::default());
            window.set_editor_monitor_error(false);
            window.set_editor_audio_rows(ModelRc::default());
            window.set_editor_effective_start_ms(-1.0);
            window.set_editor_duration_ms(0);
            window.set_editor_progress(0);
            window.set_editor_busy(false);
            window.set_editor_status("".into());
            editor_markers::clear(&window);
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
    {
        let weak = window.as_weak();
        window.on_lib_view_changed(move |v| { if let Some(w) = weak.upgrade() { w.set_lib_view(v); LIB_OPEN_GAME.with(|g| *g.borrow_mut() = None); w.set_lib_scroll(0.0); apply_clip_filter(&w); } });
        let weak = window.as_weak();
        window.on_lib_sort_changed(move |s| { if let Some(w) = weak.upgrade() { w.set_lib_sort(s); w.set_lib_scroll(0.0); apply_clip_filter(&w); } });
        let weak = window.as_weak();
        window.on_lib_open_game(move |key| { if let Some(w) = weak.upgrade() { LIB_OPEN_GAME.with(|g| *g.borrow_mut() = Some(key.to_string())); w.set_lib_scroll(0.0); apply_clip_filter(&w); } });
        let weak = window.as_weak();
        window.on_lib_back_from_game(move || { if let Some(w) = weak.upgrade() { LIB_OPEN_GAME.with(|g| *g.borrow_mut() = None); w.set_lib_scroll(0.0); apply_clip_filter(&w); } });
    }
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
            // Dashboard and library posters are requested only while visible.
            let page = window.get_page();
            if !((page == "dashboard" || page == "library") && window.window().is_visible()) || window.get_connection() != "Connected" { return; }
            let names = gallery_wanted(&window, first, last);
            if names.is_empty() { return; }
            // Newest request wins: bumping the shared counter obsoletes any older job without touching the command queue.
            let generation = worker::GALLERY_LATEST.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            let _ = actions.try_send(Command::GalleryThumbs { names, generation }); // best effort: the next settled range asks again
        }));
    });
    window.on_gallery_cancel(move || {
        // Leaving the visible library invalidates any outstanding poster work.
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
    let weak = window.as_weak();
    window.on_leave_editor(move || { if let Some(w) = weak.upgrade() { leave_guarded(&w, Nav::Library, "editor-back"); } });
    let weak = window.as_weak();
    window.on_discard_cancelled(move || { if let Some(w) = weak.upgrade() { discard_cancel(&w); } });
    let weak = window.as_weak();
    window.on_quit_choice(move |c| { if let Some(w) = weak.upgrade() { quit_choice(&w, c.as_str()); } });
    let weak = window.as_weak();
    window.on_discard_confirmed(move || {
        let Some(w) = weak.upgrade() else { return };
        let kind = w.get_discard_kind();
        w.set_discard_kind("".into());
        // Quitting: only record the consent. Nothing is discarded now, so a later Cancel / Keep recording leaves the
        // staged Settings and the editor session exactly as they were.
        if matches!(NAV_TARGET.with(|t| t.borrow().clone()), Some(Nav::Quit)) {
            NAV_TARGET.with(|t| t.borrow_mut().take());
            let bit = if kind == "settings-quit" { 2 } else { 1 };
            QUIT_CONSENT.with(|c| c.set(c.get() | bit));
            quit_stage(&w);
            return;
        }
        if kind == "settings-home" { w.invoke_discard_settings(); }
        // A running export is Core's job and keeps running; only the on-screen edits are dropped.
        DIRTY.with(|d| d.borrow_mut().reset());
        if let Some(nav) = NAV_TARGET.with(|t| t.borrow_mut().take()) {
            if matches!(nav, Nav::Dashboard | Nav::Library) { w.set_editor_duration_ms(0); }
            perform_nav(&w, nav);
        }
    });
    let weak = window.as_weak();
    let replace_actions = trim_actions.clone();
    let replace_weak = window.as_weak();
    window.on_export_trim(move || {
        if let Some(window) = weak.upgrade() {
            if work_blocked_by_quit(&window) { return; }
            submit_export(&window, &trim_actions, false, false);
        }
    });
    window.on_export_replace(move |explicit_confirm| {
        if let Some(window) = replace_weak.upgrade() {
            if work_blocked_by_quit(&window) { return; }
            submit_export(&window, &replace_actions, true, explicit_confirm);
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
            if key == "output_root" { window.set_storage_error("".into()); window.set_error_text("".into()); window.set_notice_message("".into()); }
            let value = if key == "output_root" { escape_setting(value.trim()) } else { value.to_string() };
            if is_pref_key(&key) {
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
    window.on_audio_settings_active_changed(move || {
        if let Some(window) = weak.upgrade() {
            let input = AUDIO.with(|a| a.borrow().input.clone());
            mic_meter::sync(&window, &input);
            if window.get_page() == "settings" && window.get_settings_category() == 3 { window.invoke_refresh_audio_devices(); }
        }
    });
    window.on_refresh_audio_devices(|| {
        #[cfg(windows)]
        if let Some(actions) = staging::current_actions() { let _ = actions.try_send(Command::RefreshAudioDevices); }
    });
    let weak = window.as_weak();
    window.on_discard_settings(move || {
        if let Some(window) = weak.upgrade() {
            PREFS.with(|p| p.borrow_mut().draft.clear());
            refresh_prefs(&window);
            staging::discard(&window);
            let input = AUDIO.with(|a| a.borrow().input.clone());
            mic_meter::sync(&window, &input);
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
    window.on_update_editor_cut({ let weak = weak.clone(); move || {
        if let Some(w) = weak.upgrade() { refresh_editor_cut(&w); }
    } });
    window.on_audio_merge_changed({ let weak = weak.clone(); move || {
        if let Some(w) = weak.upgrade() { refresh_editor_audio(&w); }
    } });
    window.on_audio_row_action(move |index, action| {
        let Some(w) = weak.upgrade() else { return };
        if w.get_editor_busy() { return; }
        EDITOR_AUDIO.with(|state| {
            let mut selection = state.borrow_mut();
            if action == "open" { selection.toggle_open(index as usize); }
            else { selection.toggle(index as usize); }
        });
        refresh_editor_audio(&w);
    });
    let weak = window.as_weak();
    window.on_audio_separate_toggled(move |id, on| {
        let Some(window) = weak.upgrade() else { return };
        let current = PREFS.with(|p| pref_value(&p.borrow(), "audio_separate", "game,chat,music,mic"));
        let next = audio_plan::toggle(shadowless_client::Separation::parse(&current).unwrap_or_default(), &id, on).format();
        window.invoke_stage_setting("audio_separate".into(), next.into());
    });
    let weak = window.as_weak();
    window.on_audio_exclusion_changed(move |app, exclude| {
        let Some(window) = weak.upgrade() else { return };
        let (choices, disabled) = PREFS.with(|p| {
            let p = p.borrow();
            audio_exclusions::set_excluded(&pref_value(&p, "audio_app_choices", ""), &pref_value(&p, "app_audio_disabled", ""), &app, exclude)
        });
        window.invoke_stage_setting("audio_app_choices".into(), choices.into());
        window.invoke_stage_setting("app_audio_disabled".into(), disabled.into());
    });
    let refresh_actions = setting_actions.clone();
    window.on_refresh_shortcuts(move || {
        let _ = refresh_actions.try_send(Command::RefreshShortcuts);
    });
    system_ui::wire(&window);
    let weak = window.as_weak();
    let audio_actions = setting_actions.clone();
    window.on_change_audio(move |kind, label| {
        if let Some(window) = weak.upgrade() {
            if !window.get_action_pending() && window.get_connection() == "Connected" {
                apply_audio_choice(&window, &audio_actions, &kind, &label);
            }
        }
    });
    window.on_rebind_changed(worker::want_shortcut_capture);
    let weak = window.as_weak();
    window.on_capture_shortcut(move |id, text, ctrl, alt, shift, meta| {
        let Some(window) = weak.upgrade() else { return false };
        if std::env::var_os("SHADOWLESS_DEBUG_KEYS").is_some() { eprintln!("key capture: text={:?} ctrl={ctrl} alt={alt} shift={shift} meta={meta}", text.as_str()); }
        stage_shortcut(&window, &id, keys::setting(&text, ctrl, alt, shift, meta))
    });
    let weak = window.as_weak();
    // Recording levels from the dashboard: not gated on action_pending (each write is idempotent), so a
    // mute is never dropped while the UI already shows it; Core's settings echo is what the tiles display.
    window.on_audio_level({
        let weak = weak.clone();
        let actions = setting_actions.clone();
        move |key, value| {
            if let Some(window) = weak.upgrade() {
                if window.get_connection() == "Connected" {
                    send_command(&window, &actions, Command::Setting(key.to_string(), value.to_string()));
                }
            }
        }
    });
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

fn stop_rebinding(window: &MainWindow) {
    let rebind = window.global::<Rebind>();
    rebind.set_id("".into());
    rebind.set_error("".into());
}

/// Display order for the Settings -> Hotkeys section, grouped by usage flow.
fn shortcut_display_rank(id: &str) -> usize {
    match id {
        "toggle-overlay" => 0,
        "toggle-capture" => 1,
        "save-replay" => 2,
        "pause-recording" => 3,
        "marker" => 4,
        "toggle-mic" => 5,
        _ => 6,
    }
}

fn stage_shortcut(window: &MainWindow, id: &str, value: Result<String, &str>) -> bool {
    use shadowless_core_proto::{SHORTCUT_DEFAULTS, SHORTCUT_IDS, SHORTCUT_KEYS};
    let rebind = window.global::<Rebind>();
    let reject = |message: &str| {
        rebind.set_error(window.global::<Tr>().invoke_message(message.into(), "".into(), "".into()));
        false
    };
    let value = match value {
        Ok(value) => value,
        Err(message) => return reject(message),
    };
    let Some(slot) = SHORTCUT_IDS.iter().position(|known| *known == id) else { return false };
    let trigger = if value == "default" { SHORTCUT_DEFAULTS[slot] } else { &value };
    let model = window.get_shortcut_rows();
    let Some(rows) = model.as_any().downcast_ref::<VecModel<ShortcutRow>>() else { return false };
    if rows.iter().any(|row| row.id != id && row.trigger == trigger) {
        return reject(keys::CONFLICT);
    }
    let Some(i) = rows.iter().position(|row| row.id == id) else { return false };
    let mut row = rows.row_data(i).unwrap();
    if row.trigger != trigger || value == "default" {
        row.trigger = trigger.into();
        row.state = "pending".into();
        rows.set_row_data(i, row);
        staging::stage(window, staging::Staged::Setting(SHORTCUT_KEYS[slot].into(), shadowless_client::escape_setting(&value)));
    }
    true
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

/// Pure helper (unit-tested): prepare `ExportOptions` for Save-a-copy vs Replace original.
/// Replace original uses Fast stream-copy (`quick_copy = false`) and ONLY sets
/// `confirm_destructive_audio` when explicitly confirmed by the user (never silently).
pub(crate) fn prepare_export_options(
    mut options: shadowless_client::ExportOptions,
    overwrite: bool,
    explicit_confirm: bool,
) -> shadowless_client::ExportOptions {
    options.overwrite = overwrite;
    if overwrite {
        options.quick_copy = false;
        options.confirm_destructive_audio = explicit_confirm;
    } else {
        options.confirm_destructive_audio = false;
    }
    options
}

/// Post-export navigation decision for the Quick Editor.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PostExportNav {
    /// Stay in the Quick Editor (error, cancel, already left the editor, or empty clip name).
    Stay,
    /// Close Quick Editor and open `clip` in the main player (`paused == true` for Replace original).
    OpenPlayer { clip: String, paused: bool },
}

/// Pure helper (unit-tested): decide where to go after an export outcome arrives.
fn post_export_nav(outcome: Result<&str, ()>, was_replace: bool, page: &str) -> PostExportNav {
    if page != "editor" {
        return PostExportNav::Stay;
    }
    match outcome {
        Ok(name) if !name.is_empty() => PostExportNav::OpenPlayer {
            clip: name.to_owned(),
            paused: was_replace,
        },
        _ => PostExportNav::Stay,
    }
}

#[cfg(test)]
mod post_export_nav_tests {
    use super::{editor_dirty, post_export_nav, PostExportNav};

    #[test]
    fn save_copy_success_navigates_to_player_playing() {
        assert_eq!(
            post_export_nav(Ok("Replay_copy.mp4"), false, "editor"),
            PostExportNav::OpenPlayer { clip: "Replay_copy.mp4".into(), paused: false }
        );
    }

    #[test]
    fn replace_original_success_navigates_to_player_paused() {
        assert_eq!(
            post_export_nav(Ok("Replay_orig.mp4"), true, "editor"),
            PostExportNav::OpenPlayer { clip: "Replay_orig.mp4".into(), paused: true }
        );
    }

    #[test]
    fn cancel_or_failure_stays_in_editor_with_edits_preserved() {
        let base = editor_dirty::Snapshot::untouched(60_000.0, 2);
        let mut edited = base.clone();
        edited.start = editor_dirty::Snapshot::bucket(5_000.0);
        edited.rows[0] = false;
        let mut tracker = editor_dirty::Tracker::default();

        // Confirm dialog cancelled before submit: no job started, stays in editor, edits dirty.
        assert!(tracker.is_dirty(&edited, &base));

        // In-flight cancel or export failure: stays in editor, edits remain dirty.
        tracker.export_started(1, edited.clone());
        assert_eq!(post_export_nav(Err(()), false, "editor"), PostExportNav::Stay);
        assert_eq!(post_export_nav(Err(()), true, "editor"), PostExportNav::Stay);
        tracker.export_failed(1);
        assert!(tracker.is_dirty(&edited, &base));
    }

    #[test]
    fn non_editor_page_or_empty_name_does_not_navigate() {
        assert_eq!(post_export_nav(Ok("Replay.mp4"), false, "library"), PostExportNav::Stay);
        assert_eq!(post_export_nav(Ok("Replay.mp4"), true, "dashboard"), PostExportNav::Stay);
        assert_eq!(post_export_nav(Ok(""), false, "editor"), PostExportNav::Stay);
        assert_eq!(post_export_nav(Ok(""), true, "editor"), PostExportNav::Stay);
    }
}

/// Tracks the submitted interval and audio choices until Core confirms publication.
fn submit_export(window: &MainWindow, actions: &SyncSender<Command>, overwrite: bool, explicit_confirm: bool) {
    if window.get_editor_busy() || window.get_action_pending()
        || window.get_connection() != "Connected" || window.get_page() != "editor"
    {
        return;
    }
    let start = window.get_editor_effective_start_ms();
    let end = window.get_editor_end_ms();
    if start < 0.0 || end - window.get_editor_start_ms() < 500.0 { return; }
    let job = JOB_SEQ.with(|j| { j.set(j.get() + 1); j.get() });
    let snapshot = editor_snapshot(window);
    let (audio, stream_indices) = EDITOR_AUDIO.with(|state| {
        let state = state.borrow();
        (state.export(window.get_editor_merge()), state.stream_indices().to_vec())
    });
    let options = prepare_export_options(audio.options, overwrite, explicit_confirm);
    #[cfg(feature = "mpv")]
    let (tracks, mut options) = player::apply_shared_mixer_to_export(audio.tracks, options, &stream_indices);
    #[cfg(feature = "mpv")]
    player::add_composition_to_export(tracks.as_deref(), &mut options, stream_indices.len(), window.get_editor_merge());
    #[cfg(not(feature = "mpv"))]
    let (tracks, options) = (audio.tracks, options);
    let _ = &stream_indices;
    let command = Command::Trim {
        job, name: window.get_editor_name().to_string(), start_ms: start as u64,
        end_ms: end as u64, tracks, options,
    };
    // Before the command leaves: its outcome must always find the entry to remove.
    if cfg!(windows) && overwrite { media_jobs::replace_started(job, window.get_editor_name().as_str()); }
    match actions.try_send(command) {
        Ok(()) => {
            window.set_editor_busy(true);
            window.set_editor_progress(0);
            window.set_editor_status("".into());
            window.set_action_pending(true);
            ACTIVE_JOB.with(|a| a.set(Some(job)));
            ACTIVE_JOB_OVERWRITE.with(|o| o.set(overwrite));
            DIRTY.with(|d| d.borrow_mut().export_started(job, snapshot));
        }
        Err(err) => {
            media_jobs::replace_ended(job);
            window.set_error_text(localize(window, &format!("Could not send command to Core: {err}")));
        }
    }
}

fn refresh_editor_cut(window: &MainWindow) {
    let requested = window.get_editor_start_ms();
    let effective = if window.get_editor_keyframe_cut() && requested > 0.0 {
        EDITOR_KEYFRAMES.with(|keys| {
            let keys = keys.borrow();
            let at = keys.partition_point(|&key| key <= requested as u64);
            at.checked_sub(1).map_or(-1.0, |at| keys[at] as f32)
        })
    } else {
        requested
    };
    window.set_editor_effective_start_ms(effective);
}

fn refresh_editor_audio(window: &MainWindow) {
    EDITOR_AUDIO.with(|state| {
        use editor_audio::Kind;
        let state = state.borrow();
        let merge = window.get_editor_merge();
        window.set_editor_output_count(state.export(merge).output_count as i32);
        window.set_editor_replace_loss(state.replace_audio_loss(merge, window.get_editor_added_audio()).join(", ").into());
        let track_rows = window.get_editor_tracks();
        if let Some(model) = track_rows.as_any().downcast_ref::<VecModel<TrackRow>>() {
            for (i, mut row) in track_rows.iter().enumerate() {
                let on = state.includes(i);
                if on != row.on {
                    window.set_editor_monitor_error(false);
                    row.on = on;
                    model.set_row_data(i, row);
                }
            }
        }
        let rows: Vec<_> = state.rows.iter().enumerate().map(|(i, row)| {
            let mut shown = EditorAudioRow {
                label: row.label.as_str().into(), detail: row.detail.as_str().into(), shared: row.shared,
                visible: true, ..Default::default()
            };
            match row.kind {
                Kind::Group { open, .. } => {
                    let (selected, total) = state.group_counts(i);
                    shown.open = open;
                    shown.track = -1;
                    shown.on = selected > 0 && selected == total;
                    shown.partial = selected > 0 && selected < total;
                    shown.selected_count = selected as i32;
                    shown.total_count = total as i32;
                }
                Kind::Track { ordinal, group } => {
                    shown.track = ordinal as i32;
                    shown.on = state.includes(ordinal);
                    shown.indented = group.is_some();
                    shown.visible = group.is_none_or(|g| matches!(state.rows[g].kind, Kind::Group { open: true, .. }));
                }
            }
            shown
        }).collect();
        let shown = |header: bool| rows.iter().filter(|row| row.visible && (row.track < 0) == header).count() as i32;
        window.set_editor_audio_lines(shown(false));
        window.set_editor_audio_headers(shown(true));
        let displayed = window.get_editor_audio_rows();
        if let Some(model) = displayed.as_any().downcast_ref::<VecModel<EditorAudioRow>>()
            .filter(|model| model.row_count() == rows.len())
        {
            for (i, row) in rows.into_iter().enumerate() {
                if model.row_data(i).as_ref() != Some(&row) {
                    model.set_row_data(i, row);
                }
            }
        } else {
            window.set_editor_audio_rows(ModelRc::new(VecModel::from(rows)));
        }
    });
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
    static EDITOR_AUDIO: RefCell<editor_audio::Selection> = RefCell::new(Default::default());
    static EDITOR_KEYFRAMES: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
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
    let view = window.get_lib_view();
    let open = LIB_OPEN_GAME.with(|g| g.borrow().clone());
    let matched: Vec<Clip> = ALL_CLIPS.with(|all| {
        all.borrow().iter()
            .filter(|c| text.is_empty() || c.name.to_lowercase().contains(&text) || c.game.to_lowercase().contains(&text))
            .filter(|c| match &open { Some(g) => c.game.as_str() == g.as_str(), None => view == 1 || selected_game.as_ref().is_none_or(|g| c.game.as_str() == g.as_str()) })
            .filter(|c| match mode { 1 => c.mode == "Recording", 2 => c.mode == "Instant Replay", _ => true })
            .cloned().collect()
    });
    // Sort by time / name / size from the cached stats (no media probing, no directory scan); the Date view is always chronological.
    let mut sort = library_view::Sort::from_index(window.get_lib_sort());
    if view == 2 && !matches!(sort, library_view::Sort::Oldest) { sort = library_view::Sort::Newest; }
    let mut entries: Vec<library_view::Entry> = CLIP_STATS.with(|s| {
        let s = s.borrow();
        matched.iter().map(|c| { let (secs, bytes) = s.get(c.name.as_str()).copied().unwrap_or((0, 0)); library_view::Entry { name: c.name.to_string(), game: c.game.to_string(), secs, bytes } }).collect()
    });
    library_view::sort(&mut entries, sort);
    let mut by_name: std::collections::HashMap<String, Clip> = matched.into_iter().map(|c| (c.name.to_string(), c)).collect();
    let rows: Vec<Clip> = entries.iter().filter_map(|e| by_name.remove(&e.name)).collect();
    let lib_rows: Vec<LibRow> = if view == 1 && open.is_none() {
        library_view::games(&entries).into_iter().map(|g| LibRow {
            kind: 1, key: g.game.as_str().into(),
            title: if g.game.is_empty() { localize(window, "Desktop / Unsorted") } else { g.game.as_str().into() },
            subtitle: format!("{} · {}", library_view::human_count(g.count), human_bytes(g.bytes)).into(),
            band: "".into(), idx: -1, clip: rows.first().cloned().unwrap_or_default(),
        }).collect()
    } else {
        let now = std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let bands = if view == 2 { library_view::bands(&entries, now, |l| match l {
            library_view::DateLabel::Today => localize(window, "Today").to_string(),
            library_view::DateLabel::Yesterday => localize(window, "Yesterday").to_string(),
            library_view::DateLabel::Date(y, m, d) => chrono::NaiveDate::from_ymd_opt(*y, *m, *d).map_or_else(String::new, |date| date.format("%A, %-d %B %Y").to_string()),
        }) } else { vec![None; entries.len()] };
        rows.iter().enumerate().map(|(i, c)| LibRow { kind: 0, key: "".into(), title: "".into(), subtitle: "".into(), band: bands[i].clone().unwrap_or_default().into(), idx: i as i32, clip: c.clone() }).collect()
    };
    window.set_lib_game_open(open.is_some());
    window.set_lib_open_game_title(open.as_ref().map_or_else(Default::default, |g| if g.is_empty() { localize(window, "Desktop / Unsorted") } else { g.as_str().into() }));
    window.set_lib_rows(ModelRc::new(VecModel::from(lib_rows)));
    window.set_clips(ModelRc::new(VecModel::from(rows)));
    window.set_selected_count(0);
    if window.get_page() == "library" { window.invoke_gallery_visible(0, 7); }
    let recent: Vec<Clip> = ALL_CLIPS.with(|all| all.borrow().iter().take(RECENT_COUNT).cloned().collect());
    window.set_recent_clips(ModelRc::new(VecModel::from(recent)));
    // Dashboard recents: the newest few posters (cached by clip identity, so this is a no-op once they exist).
    if window.get_page() == "dashboard" { window.invoke_gallery_visible(0, 3); }
}

const RECENT_COUNT: usize = 6;
thread_local! {
    /// Library facts per clip name (modified secs, bytes) from Core's listing: sorting and grouping never touch the disk or the media.
    static CLIP_STATS: std::cell::RefCell<std::collections::HashMap<String, (u64, u64)>> = std::cell::RefCell::new(std::collections::HashMap::new());
    static LIB_OPEN_GAME: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}
thread_local! { static CLIPS_ROOT: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) }; }
/// The EFFECTIVE library folder as Core last reported it (changes when Settings > Storage is applied). Operational paths only; `display_path` is for labels.
pub(crate) fn clips_root() -> Option<PathBuf> { CLIPS_ROOT.with(|r| r.borrow().clone()) }
pub(crate) fn missing_clip_message() -> &'static str { "This clip's file was not found in the library folder. It may have been moved or deleted, or the library folder changed." }

/// Markers belong to full Recordings; a clip inside a game folder is named `Game/Recording_x.mp4`, so judge the file part.
#[cfg(test)]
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

#[cfg(any(feature = "layer", windows))]
thread_local! { static PARKED: RefCell<Option<editor_session::Parked>> = const { RefCell::new(None) }; }

/// Remembers the open editing session while the overlay is hidden. False when no clip is being edited.
#[cfg(any(feature = "layer", windows))]
fn park_session(window: &MainWindow) -> bool {
    let name = window.get_editor_name().to_string();
    if window.get_page() != "editor" || name.is_empty() { PARKED.with(|p| *p.borrow_mut() = None); return false; }
    let identity = ALL_CLIPS.with(|all| all.borrow().iter().find(|c| c.name == name).map(clip_identity)).unwrap_or_default();
    PARKED.with(|p| *p.borrow_mut() = Some(editor_session::Parked { name, identity, playhead_ms: window.get_editor_playhead_ms().max(0.0) as u64 }));
    #[cfg(feature = "mpv")]
    player::park_composition(window.get_editor_name().as_str());
    true
}

/// The overlay is about to show again: bring a parked session back (true) or tell the caller to start at the dashboard.
/// The player is reloaded lazily, paused at the saved playhead; an export running in Core is only displayed, never restarted.
/// Windows keeps the whole window state while hidden: nothing is parked, so nothing comes back.
#[cfg(any(feature = "layer", windows))]
fn resume_parked(window: &MainWindow) -> bool {
    resume_session(window)
}

#[cfg(any(feature = "layer", windows))]
fn resume_session(window: &MainWindow) -> bool {
    let Some(parked) = PARKED.with(|p| p.borrow_mut().take()) else { return false };
    if window.get_page() != "editor" {
        #[cfg(feature = "mpv")]
        player::forget_parked_composition();
        return false;
    }
    let current = ALL_CLIPS.with(|all| all.borrow().iter().find(|c| c.name == parked.name).map(clip_identity));
    match editor_session::decide(&parked, current.as_deref()) {
        editor_session::Resume::Keep { playhead_ms } => {
            #[cfg(feature = "mpv")]
            player::RESUME_AT.with(|r| r.set(Some(playhead_ms as f64 / 1000.0)));
            // The released player reported its initial 0 while hidden; the saved position is the truth.
            window.invoke_open_clip(parked.name.as_str().into());
            window.set_editor_playhead_ms(playhead_ms as f32);   // after the open, which starts at 0
            window.set_paused(true);
            true
        }
        editor_session::Resume::Reload => {
            // The file under this name changed: stale edits must not apply to it.
            #[cfg(feature = "mpv")]
            player::forget_parked_composition();
            window.invoke_open_editor(parked.name.as_str().into());
            true
        }
        editor_session::Resume::Drop => {
            #[cfg(feature = "mpv")]
            player::forget_parked_composition();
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
    // If the file's identity settled while the thumb was in flight, re-request once with the settled identity.
    let Some(current_id) = identity else { return };
    if current_id != tag {
        if let Some(actions) = staging::current_actions() {
            let generation = worker::GALLERY_LATEST.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            let _ = actions.try_send(Command::GalleryThumbs { names: vec![(name.to_owned(), current_id)], generation });
        }
        return;
    }
    let identity = current_id;
    GALLERY_META.with(|m| { m.borrow_mut().insert(name.to_owned(), (identity, meta.clone())); });
    let apply = |c: &mut Clip| {
        c.duration = meta.duration.as_str().into();
        if let Some(image) = &meta.thumb { c.thumb = image.clone(); c.has_thumb = true; }
    };
    ALL_CLIPS.with(|all| { if let Some(c) = all.borrow_mut().iter_mut().find(|c| c.name == name) { apply(c); } });
    if let Some(model) = window.get_recent_clips().as_any().downcast_ref::<VecModel<Clip>>() {
        for i in 0..model.row_count() {
            if let Some(mut c) = model.row_data(i) {
                if c.name == name { apply(&mut c); model.set_row_data(i, c); break; }
            }
        }
    }
    if let Some(model) = window.get_lib_rows().as_any().downcast_ref::<VecModel<LibRow>>() {
        for i in 0..model.row_count() {
            if let Some(mut r) = model.row_data(i) {
                if r.kind == 0 && r.clip.name == name { apply(&mut r.clip); model.set_row_data(i, r); break; }
            }
        }
    }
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
    let (first, last) = (usize::try_from(first).unwrap_or(0), usize::try_from(last).unwrap_or(0));
    let candidates: Vec<Clip> = match window.get_page().as_str() {
        "dashboard" => { let m = window.get_recent_clips(); (first..=last.saturating_add(1)).filter_map(|i| m.row_data(i)).collect() }
        // Library rows mix headings/game cards with clips: only the visible clip rows (plus one) want a poster.
        "library" => { let m = window.get_lib_rows(); (first..=last.saturating_add(1)).filter_map(|i| m.row_data(i)).filter(|r| r.kind == 0).map(|r| r.clip).collect() }
        _ => { let m = window.get_clips(); (first..=last.saturating_add(1)).filter_map(|i| m.row_data(i)).collect() }
    };
    candidates.into_iter().filter(|c| {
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

/// "2026-12-09 14:30" in the machine's local time zone (UTC where the platform offers no local conversion).
fn local_stamp(time: std::time::SystemTime) -> String {
    let secs = match time.duration_since(UNIX_EPOCH) { Ok(d) => d.as_secs() as i64, Err(e) => -(e.duration().as_secs() as i64) };
    DateTime::<Utc>::from_timestamp(secs, 0)
        .map(|dt| dt.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "Unknown".into())
}

fn clip_row(file: ClipFile) -> Clip {
    let name = std::ffi::OsString::from(&file.name);
    let modified = local_stamp(file.modified);
    let mut row = Clip {
        name: name.to_string_lossy().as_ref().into(),
        size: human_bytes(file.bytes).into(),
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

    #[test]
    fn per_app_routing_states_are_explained() {
        let reduced = audio_status_text(Some(&s(|s| s.fallback =
            vec!["ReducedCapabilityStaticAudio".into(), "DynamicAudioContractMissing".into()])));
        assert!(reduced.contains("Per-app audio is unavailable") && reduced.contains("not recorded on separate tracks"), "{reduced}");
        let all = audio_status_text(Some(&s(|s| s.fallback = vec!["DynamicAudioUsesAllOutputs".into()])));
        assert!(all.contains("every output device"), "{all}");
    }
}

/// Opens the file manager on `path` (selected when the platform can), else on its directory. Never blocks the UI.
fn show_in_folder(path: &std::path::Path) {
    // A directory opens itself; a file opens its directory with the file selected where the platform can.
    let dir = if path.is_dir() { path.to_path_buf() } else { path.parent().unwrap_or(path).to_path_buf() };
    std::thread::spawn(move_path_closure(path.to_path_buf(), dir));
}

fn move_path_closure(path: std::path::PathBuf, dir: std::path::PathBuf) -> impl FnOnce() + Send + 'static {
    move || {
        #[cfg(target_os = "windows")]
        if let Err(error) = shadowless_core_proto::file_manager::show_in_folder(&path) {
            eprintln!("shadowless-app: could not open {}: {error}", dir.display());
        }
        #[cfg(not(target_os = "windows"))]
        use std::process::{Command, Stdio};
        #[cfg(not(target_os = "windows"))]
        let quiet = |c: &mut Command| c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
        #[cfg(not(target_os = "windows"))]
        {
            let uri = file_uri(&path);
            let selected = path.is_file() && quiet(Command::new("dbus-send").args(["--session", "--print-reply", "--dest=org.freedesktop.FileManager1", "--type=method_call", "/org/freedesktop/FileManager1", "org.freedesktop.FileManager1.ShowItems"]).arg(format!("array:string:{uri}")).arg("string:"));
            if !selected { let _ = quiet(Command::new("xdg-open").arg(&dir)); }
        }
    }
}

/// `file://` URI with the bytes that are not path-safe percent-encoded (spaces, non-ASCII, '#', '%'...).
#[cfg(not(target_os = "windows"))]
fn file_uri(path: &std::path::Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut out = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) { out.push(b as char); } else { out.push_str(&format!("%{b:02X}")); }
    }
    out
}

#[cfg(all(test, not(target_os = "windows")))]
mod show_in_folder_tests {
    #[test]
    fn uri_encodes_spaces_and_non_ascii() {
        assert_eq!(super::file_uri(std::path::Path::new("/a b/ñ#1.mp4")), "file:///a%20b/%C3%B1%231.mp4");
    }
}

/// Where a confirmed discard goes next.
#[derive(Clone)]
#[allow(dead_code)]
enum Nav { Dashboard, Library, Settings, Clip(String), Quit }

/// Shutdown progress. `Confirming` = dialogs open, `Waiting` = quit committed but a job still runs, `Quitting` = Core told to exit.
#[derive(Clone, Copy, PartialEq, Eq)]
enum QuitState { Idle, Confirming, Waiting, Quitting }
#[derive(Clone, Copy, PartialEq, Eq)]
enum AfterShow { Settings, Quit }

thread_local! {
    static NAV_TARGET: RefCell<Option<Nav>> = const { RefCell::new(None) };
    static DIRTY: RefCell<editor_dirty::Tracker> = RefCell::new(editor_dirty::Tracker::default());
    static FORCE_OPEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static QUIT: std::cell::Cell<QuitState> = const { std::cell::Cell::new(QuitState::Idle) };
    static AFTER_SHOW: std::cell::Cell<Option<AfterShow>> = const { std::cell::Cell::new(None) };
    static TRAY: RefCell<Option<tray::Tray>> = const { RefCell::new(None) };
    /// Sequence for export job ids (UI side) and the one job whose outcome the editor is waiting for.
    static JOB_SEQ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static ACTIVE_JOB: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    static ACTIVE_JOB_OVERWRITE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Discards the user already agreed to for the quit in progress (bit 1 editor, bit 2 Settings); applied only on commit.
    static QUIT_CONSENT: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
    static QUIT_ATTEMPT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn editor_snapshot(w: &MainWindow) -> editor_dirty::Snapshot {
    use editor_dirty::Snapshot;
    EDITOR_AUDIO.with(|state| {
        let state = state.borrow();
        let audio = state.export(w.get_editor_merge());
        Snapshot {
            start: Snapshot::bucket(w.get_editor_start_ms()), end: Snapshot::bucket(w.get_editor_end_ms()),
            rows: state.dirty_rows(),
            merge: audio.options.merge_audio,
            #[cfg(feature = "mpv")]
            added: player::added_audio(),
            #[cfg(not(feature = "mpv"))]
            added: Vec::new(),
            #[cfg(feature = "mpv")]
            mix: player::changed_mix(),
            #[cfg(not(feature = "mpv"))]
            mix: None,
        }
    })
}

fn editor_dirty_for_quit(w: &MainWindow) -> bool {
    if w.get_page() != "editor" || w.get_editor_name().is_empty() || w.get_editor_duration_ms() <= 0 { return false; }
    let current = editor_snapshot(w);
    let untouched = editor_dirty::Snapshot::untouched(w.get_editor_duration_ms() as f32, current.rows.len());
    DIRTY.with(|d| d.borrow().is_dirty_for_quit(&current, &untouched))
}

fn editor_dirty(w: &MainWindow) -> bool {
    if w.get_page() != "editor" || w.get_editor_name().is_empty() || w.get_editor_duration_ms() <= 0 { return false; }
    let current = editor_snapshot(w);
    let untouched = editor_dirty::Snapshot::untouched(w.get_editor_duration_ms() as f32, current.rows.len());
    DIRTY.with(|d| d.borrow().is_dirty(&current, &untouched))
}

fn settings_dirty(w: &MainWindow) -> bool {
    // `committing`: Done is sending the batch; the staged list is empty meanwhile but nothing is applied until Core answered.
    w.get_page() == "settings" && (w.get_pending_count() > 0 || w.get_committing() || PREFS.with(|p| !p.borrow().draft.is_empty()))
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ScreenRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[cfg(any(windows, test))]
fn compute_overlay_rect(monitor: ScreenRect, _work: ScreenRect) -> (i32, i32, u32, u32) {
    // Normalize degenerate monitor rectangles defensively.
    let m_w = (i64::from(monitor.right) - i64::from(monitor.left)).max(1);
    let m_h = (i64::from(monitor.bottom) - i64::from(monitor.top)).max(1);
    let x = monitor.left;
    let y = monitor.top;
    let w = m_w.clamp(1, i64::from(u32::MAX)) as u32;
    let mut h = m_h.clamp(1, i64::from(u32::MAX)) as u32;

    // Cover the entire monitor (including the taskbar on any edge), staying 1 px shorter
    // so Windows DWM keeps per-pixel alpha composition instead of promoting to opaque fullscreen flip.
    if m_h >= 2 {
        h = h.saturating_sub(1).max(1);
    }

    (x, y, w, h)
}

/// Debug builds only: `SHADOWLESS_DEV_MONITOR=\\.\DISPLAYn` keeps the overlay on that monitor and never takes focus.
#[cfg(windows)]
fn dev_monitor() -> Option<String> {
    std::env::var("SHADOWLESS_DEV_MONITOR").ok().filter(|name| cfg!(debug_assertions) && !name.is_empty())
}

#[cfg(windows)]
fn dev_monitor_rect(name: &str) -> (i32, i32, u32, u32) {
    use windows_sys::Win32::Graphics::Gdi::{EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS};
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    let mut mode: DEVMODEW = unsafe { std::mem::zeroed() };
    mode.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
    if unsafe { EnumDisplaySettingsW(wide.as_ptr(), ENUM_CURRENT_SETTINGS, &mut mode) } == 0 || mode.dmPelsWidth == 0 {
        // Never fall back to the monitor somebody is working on.
        eprintln!("shadowless-app: SHADOWLESS_DEV_MONITOR {name} is not active");
        std::process::exit(2);
    }
    let at = unsafe { mode.Anonymous1.Anonymous2.dmPosition };
    let full = ScreenRect { left: at.x, top: at.y, right: at.x + mode.dmPelsWidth as i32, bottom: at.y + mode.dmPelsHeight as i32 };
    compute_overlay_rect(full, full)
}

#[cfg(windows)]
fn windows_overlay_rect() -> (i32, i32, u32, u32) {
    if let Some(name) = dev_monitor() { return dev_monitor_rect(&name); }
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN,
    };
    unsafe {
        let mut pt = POINT { x: 0, y: 0 };
        let _ = GetCursorPos(&mut pt);
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if !monitor.is_null() && GetMonitorInfoW(monitor, &mut info) != 0 {
            let m = info.rcMonitor;
            let w = info.rcWork;
            compute_overlay_rect(
                ScreenRect { left: m.left, top: m.top, right: m.right, bottom: m.bottom },
                ScreenRect { left: w.left, top: w.top, right: w.right, bottom: w.bottom },
            )
        } else {
            let full = ScreenRect {
                left: 0,
                top: 0,
                right: GetSystemMetrics(SM_CXSCREEN).max(1),
                bottom: GetSystemMetrics(SM_CYSCREEN).max(1),
            };
            compute_overlay_rect(full, full)
        }
    }
}

#[cfg(windows)]
fn position_windows_overlay(window: &MainWindow) {
    let (x, y, w, h) = windows_overlay_rect();
    window.window().set_position(slint::PhysicalPosition::new(x, y));
    window.window().set_size(slint::PhysicalSize::new(w, h));
}

#[cfg(windows)]
fn windows_overlay_hwnd(window: &MainWindow) -> windows_sys::Win32::Foundation::HWND {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, GetWindowThreadProcessId};
    if let Ok(handle) = window.window().window_handle().window_handle() {
        if let RawWindowHandle::Win32(win32) = handle.as_raw() {
            return win32.hwnd.get() as windows_sys::Win32::Foundation::HWND;
        }
    }
    // Fallback only if winit has not yet exposed a handle.
    let title: Vec<u16> = "Shadowless\0".encode_utf16().collect();
    unsafe {
        let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
        if !hwnd.is_null() {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid == std::process::id() {
                return hwnd;
            }
        }
    }
    std::ptr::null_mut()
}

#[derive(Clone, Copy, PartialEq)]
#[cfg(windows)]
enum Cloak { Off, UntilStyled, UntilFrame }

#[cfg(windows)]
thread_local! {
    static CLOAK: std::cell::Cell<Cloak> = const { std::cell::Cell::new(Cloak::Off) };
    /// Without reports nothing would say when to uncloak, so the window is not cloaked.
    static FRAMES_REPORTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(windows)]
fn set_cloaked(window: &MainWindow, on: bool) {
    use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_CLOAK, DWMWA_TRANSITIONS_FORCEDISABLED};
    let hwnd = windows_overlay_hwnd(window);
    if hwnd.is_null() { return; }
    let set = |attribute: i32, value: i32| unsafe { DwmSetWindowAttribute(hwnd, attribute as u32, (&raw const value).cast(), 4) };
    if on { set(DWMWA_TRANSITIONS_FORCEDISABLED, 1); }
    set(DWMWA_CLOAK, on.into());
}

/// Hides the window from the screen, although Windows treats it as shown, until a frame of the finished overlay is ready.
#[cfg(windows)]
fn cloak(window: &MainWindow) {
    set_cloaked(window, true);
    CLOAK.with(|c| c.set(Cloak::UntilStyled));
    // Whatever happens to the frames, the overlay must not stay invisible.
    let weak = window.as_weak();
    slint::Timer::single_shot(Duration::from_millis(500), move || if let Some(w) = weak.upgrade() { uncloak(&w); });
}

#[cfg(windows)]
fn uncloak(window: &MainWindow) {
    if CLOAK.with(|c| c.replace(Cloak::Off)) != Cloak::Off { set_cloaked(window, false); }
}

/// Gives the shown window its final style and place; the next frame is the first one to be seen.
#[cfg(windows)]
fn finish_windows_show(window: &MainWindow) {
    // Not created yet (the first time): `on_windows_frame` comes back here once it is.
    if !window.window().is_visible() || windows_overlay_hwnd(window).is_null() { return; }
    apply_windows_overlay_style(window, true);
    if CLOAK.with(std::cell::Cell::get) == Cloak::UntilStyled { CLOAK.with(|c| c.set(Cloak::UntilFrame)); }
    window.window().request_redraw();
}

#[cfg(windows)]
fn show_windows_overlay(window: &MainWindow) {
    position_windows_overlay(window);
    let frames = || FRAMES_REPORTED.with(std::cell::Cell::get);
    if frames() && !window.window().is_visible() && !windows_overlay_hwnd(window).is_null() { cloak(window); }
    let _ = window.show();
    finish_windows_show(window);
    if !frames() {
        // The window is created after this returns.
        let weak = window.as_weak();
        slint::Timer::single_shot(Duration::from_millis(50), move || if let Some(w) = weak.upgrade() { if !frames() { finish_windows_show(&w); } });
    }
}

/// From the rendering notifier. Slint draws the first frame of a new window before it shows it, so that is the moment to cloak it.
#[cfg(windows)]
pub(crate) fn on_windows_frame(window: &MainWindow, state: &slint::RenderingState) {
    FRAMES_REPORTED.with(|f| f.set(true));
    let weak = window.as_weak();
    match state {
        slint::RenderingState::RenderingSetup => {
            cloak(window);
            slint::Timer::single_shot(Duration::ZERO, move || if let Some(w) = weak.upgrade() { finish_windows_show(&w); });
        }
        // The frame is presented right after this call.
        slint::RenderingState::AfterRendering if CLOAK.with(std::cell::Cell::get) == Cloak::UntilFrame => {
            slint::Timer::single_shot(Duration::ZERO, move || if let Some(w) = weak.upgrade() { uncloak(&w); });
        }
        _ => {}
    }
}

#[cfg(windows)]
fn apply_windows_overlay_style(window: &MainWindow, take_focus: bool) {
    use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, GetForegroundWindow, GetWindowLongPtrW, GetWindowThreadProcessId,
        SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, GWL_STYLE,
        HWND_TOPMOST, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_SHOWWINDOW, WS_BORDER,
        WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW, WS_POPUP,
    };
    let dev = dev_monitor().is_some();
    let take_focus = take_focus && !dev;
    let (x, y, w, h) = windows_overlay_rect();
    let hwnd = windows_overlay_hwnd(window);
    if hwnd.is_null() {
        return;
    }
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        let next_style = (style & !((WS_OVERLAPPEDWINDOW | WS_BORDER) as isize))
            | ((WS_POPUP | WS_CLIPSIBLINGS | WS_CLIPCHILDREN) as isize);
        if next_style != style {
            SetWindowLongPtrW(hwnd, GWL_STYLE, next_style);
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let mut next_ex =
            (ex | (WS_EX_TOOLWINDOW | WS_EX_TOPMOST) as isize) & !(WS_EX_APPWINDOW as isize);
        if dev { next_ex |= WS_EX_NOACTIVATE as isize; }
        if next_ex != ex {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next_ex);
        }
        let mut flags = SWP_FRAMECHANGED | SWP_SHOWWINDOW;
        if !take_focus {
            flags |= SWP_NOACTIVATE;
        }
        SetWindowPos(hwnd, HWND_TOPMOST, x, y, w as i32, h as i32, flags);
        if take_focus {
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            let fg = GetForegroundWindow();
            if fg != hwnd {
                let fg_tid = if fg.is_null() {
                    0
                } else {
                    GetWindowThreadProcessId(fg, std::ptr::null_mut())
                };
                let cur_tid = GetCurrentThreadId();
                let attached = fg_tid != 0
                    && fg_tid != cur_tid
                    && AttachThreadInput(fg_tid, cur_tid, 1) != 0;
                let _ = BringWindowToTop(hwnd);
                let _ = SetForegroundWindow(hwnd);
                let _ = SetFocus(hwnd);
                if attached {
                    let _ = AttachThreadInput(fg_tid, cur_tid, 0);
                }
            }
        }
    }
}

#[cfg(windows)]
thread_local! { static PREV_FOREGROUND: std::cell::Cell<isize> = const { std::cell::Cell::new(0) }; }

#[cfg(windows)]
fn capture_windows_foreground() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != std::process::id() {
            PREV_FOREGROUND.with(|p| p.set(hwnd as isize));
        }
    }
}

#[cfg(windows)]
fn restore_windows_foreground() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{IsWindow, IsWindowVisible, SetForegroundWindow};
    let raw = PREV_FOREGROUND.with(|p| p.replace(0));
    if raw == 0 {
        return;
    }
    let hwnd = raw as windows_sys::Win32::Foundation::HWND;
    unsafe {
        if IsWindow(hwnd) != 0 && IsWindowVisible(hwnd) != 0 {
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

#[cfg(windows)]
pub(crate) fn hide_windows_for_dialog(w: &MainWindow) {
    // Clear saved game foreground so hiding for a system dialog never yanks focus away from the picker.
    PREV_FOREGROUND.with(|p| p.set(0));
    let _ = w.hide();
}

#[cfg(windows)]
pub(crate) fn restore_windows_after_dialog(w: &MainWindow) {
    show_windows_overlay(w);
    let input = AUDIO.with(|a| a.borrow().input.clone());
    mic_meter::set_overlay_visible(w, true, &input);
}

#[cfg(windows)]
pub(crate) fn hide_windows_for_external_app(w: &MainWindow) {
    PREV_FOREGROUND.with(|p| p.set(0));
    w.invoke_hide_overlay();
}

/// The overlay is topmost, so it must leave when the user switches to another app (Alt+Tab, Start menu).
#[cfg(windows)]
fn hide_on_focus_loss(window: &MainWindow) {
    use slint::winit_030::{winit::event::WindowEvent, EventResult, WinitWindowAccessor};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    let weak = window.as_weak();
    window.window().on_winit_window_event(move |_, event| {
        if matches!(event, WindowEvent::Focused(false)) {
            let weak = weak.clone();
            // The new foreground window is only known once the switch has finished.
            slint::Timer::single_shot(Duration::from_millis(50), move || {
                let Some(w) = weak.upgrade() else { return };
                let mut pid = 0u32;
                unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut pid) };
                if pid == std::process::id() || !w.window().is_visible() { return; }
                // The user chose another window: do not pull focus back to the game.
                PREV_FOREGROUND.with(|p| p.set(0));
                // An unanswered quit question would block the tray's Quit and Settings while nobody can see it.
                if QUIT.with(std::cell::Cell::get) == QuitState::Confirming {
                    discard_cancel(&w);
                    quit_reset(&w);
                }
                hide_windows_overlay_now(&w);
            });
        }
        EventResult::Propagate
    });
}

#[cfg(windows)]
fn hide_windows_overlay(w: &MainWindow) {
    if refuse_hide(w) { return; }
    hide_windows_overlay_now(w);
}

/// Hides even with unapplied Settings changes: they stay staged and are there when the overlay opens again.
#[cfg(windows)]
fn hide_windows_overlay_now(w: &MainWindow) {
    stop_rebinding(w);
    #[cfg(feature = "mpv")]
    {
        let parked = park_session(w);
        if !parked { CLIP_GENERATION.with(|g| g.set(g.get() + 1)); }
        player::OVERLAY_HIDDEN.with(|h| h.set(true));
        w.invoke_leave_player();
        player::OVERLAY_HIDDEN.with(|h| h.set(false));
        w.invoke_gallery_cancel();
        if parked { w.set_paused(true); }
        else if !settings_dirty(w) && w.get_page() != "editor" {
            w.set_page("dashboard".into());
        }
    }
    let _ = w.hide();
    mic_meter::set_overlay_visible(w, false, "");
    restore_windows_foreground();
    worker::want_overlay(false);
    if let Some(actions) = staging::current_actions() {
        let _ = actions.try_send(worker::Command::OverlayClosed);
    }
    arm_idle_unload(w);
}

/// Nothing would be lost by closing the hidden UI process.
#[cfg(any(feature = "layer", windows))]
fn idle_unload_allowed(w: &MainWindow) -> bool {
    #[cfg(feature = "layer")]
    if dialogs::suppressed() { return false; }
    // The tray shows an error, and the dashboard explains it, until the user has seen it.
    #[cfg(windows)]
    if worker::overlay_wanted() || !w.get_error_text().is_empty() { return false; }
    !w.window().is_visible() && !settings_dirty(w) && !editor_dirty_for_quit(w) && !w.get_editor_busy() && !w.get_action_pending()
        && ACTIVE_JOB.with(std::cell::Cell::get).is_none() && QUIT.with(std::cell::Cell::get) == QuitState::Idle
        && AFTER_SHOW.with(std::cell::Cell::get).is_none()
}

/// Closes the UI process after 120 s hidden, so Slint, the GPU context and libmpv take no memory. Core starts it again when
/// it is asked to show. Checked again every period while something (an export, unsaved changes) keeps it open.
#[cfg(any(feature = "layer", windows))]
fn arm_idle_unload(w: &MainWindow) {
    let secs = std::env::var("SHADOWLESS_IDLE_UNLOAD_SECS").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(120);
    if secs == 0 { return; }
    let weak = w.as_weak();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, Duration::from_secs(secs), move || {
        let Some(w) = weak.upgrade() else { return };
        if !idle_unload_allowed(&w) { return; }
        #[cfg(windows)]
        if let Some(actions) = staging::current_actions() {
            let tray::Labels { open, folder, settings, quit, .. } = tray_labels(&w);
            let _ = actions.try_send(worker::Command::AppIdle { open, folder, settings, quit });
        }
        #[cfg(not(windows))]
        {
            eprintln!("shadowless-app: idle hidden for {secs}s; unloading to free RAM");
            let _ = slint::quit_event_loop();
        }
    });
    IDLE_UNLOAD_TIMER.with(|slot| *slot.borrow_mut() = Some(timer));
}

#[cfg(any(feature = "layer", windows))]
fn apply_overlay_visibility(window: &MainWindow, on: bool) {
    // Core echoes a hide that already happened; refusing it (unapplied Settings) would open the overlay again.
    #[cfg(windows)]
    if !on && !window.window().is_visible() { return; }
    if on {
        IDLE_UNLOAD_TIMER.with(|slot| { *slot.borrow_mut() = None; });
        resume_parked(window);
        #[cfg(windows)]
        {
            capture_windows_foreground();
            show_windows_overlay(window);
        }
        #[cfg(not(windows))]
        let _ = window.show();
        let input = AUDIO.with(|a| a.borrow().input.clone());
        mic_meter::set_overlay_visible(window, true, &input);
        match AFTER_SHOW.with(std::cell::Cell::take) {
            Some(AfterShow::Settings) => { leave_guarded(window, Nav::Settings, "editor-settings"); }
            Some(AfterShow::Quit) => quit_stage(window),
            None => {}
        }
        if window.get_page() == "dashboard" { window.invoke_gallery_visible(0, 3); }
        if let Some(actions) = staging::current_actions() {
            let _ = actions.try_send(worker::Command::RefreshLibrary);
        }
    } else if !refuse_hide(window) {
        #[cfg(windows)]
        hide_windows_overlay(window);
        #[cfg(not(windows))]
        {
            mic_meter::set_overlay_visible(window, false, "");
            let _ = window.hide();
        }
    }
}

/// A user hide is refused while Settings has unapplied changes.
fn refuse_hide(w: &MainWindow) -> bool {
    if !settings_dirty(w) { return false; }
    staging::notify(w, "Apply or discard your Settings changes before hiding the overlay.");
    worker::want_overlay(true);
    if let Some(actions) = staging::current_actions() { let _ = actions.try_send(worker::Command::OverlayOpen); }
    true
}

fn go_dashboard(w: &MainWindow) {
    if w.get_page() == "player" { w.invoke_leave_player(); }
    w.set_page("dashboard".into());
}

fn perform_nav(w: &MainWindow, nav: Nav) {
    match nav {
        Nav::Dashboard => {
            go_dashboard(w);
            if let Some(actions) = staging::current_actions() {
                let _ = actions.try_send(worker::Command::RefreshLibrary);
            }
        }
        Nav::Library => {
            w.set_page("library".into());
            if let Some(actions) = staging::current_actions() {
                let _ = actions.try_send(worker::Command::RefreshLibrary);
            }
        }
        Nav::Settings => w.set_page("settings".into()),
        Nav::Quit => quit_jobs(w),
        Nav::Clip(name) => { FORCE_OPEN.with(|f| f.set(true)); w.invoke_open_editor(name.as_str().into()); FORCE_OPEN.with(|f| f.set(false)); }
    }
}

fn open_overlay(w: &MainWindow) {
    #[cfg(any(feature = "layer", windows))]
    if RESIDENT.with(|r| r.get()) {
        worker::want_overlay(true);
        if let Some(actions) = staging::current_actions() { let _ = actions.try_send(worker::Command::OverlayOpen); }
        return;
    }
    #[cfg(feature = "layer")]
    if dialogs::suppressed() { return; }
    let _ = w.show();
    let input = AUDIO.with(|a| a.borrow().input.clone());
    mic_meter::set_overlay_visible(w, true, &input);
}

fn tray_labels(w: &MainWindow) -> tray::Labels {
    let label = |s: &str| w.global::<Tr>().invoke_message(s.into(), s.into(), "".into()).to_string();
    tray::Labels { open: label("Open overlay"), folder: label("Open clips folder"), settings: label("Settings"), quit: label("Quit Shadowless"), title: "Shadowless".into() }
}

fn tray_action(w: &MainWindow, action: tray::TrayAction) {
    match action {
        tray::TrayAction::Open => {
            if !w.get_error_text().is_empty() {
                w.set_page("dashboard".into());
            }
            open_overlay(w);
        }
        tray::TrayAction::OpenFolder => w.invoke_open_folder(),
        // Settings never silently drops unsaved editor work: the same confirmation as any other navigation.
        tray::TrayAction::Settings => {
            // While a shutdown is being settled the quit owns the navigation target; Settings waits for the user's decision.
            if QUIT.with(std::cell::Cell::get) != QuitState::Idle { return; }
            if w.window().is_visible() { leave_guarded(w, Nav::Settings, "editor-settings"); }
            else { AFTER_SHOW.with(|a| a.set(Some(AfterShow::Settings))); open_overlay(w); }
        }
        tray::TrayAction::Quit => request_quit(w),
    }
}

fn discard_cancel(w: &MainWindow) {
    w.set_discard_kind("".into());
    if matches!(NAV_TARGET.with(|t| t.borrow_mut().take()), Some(Nav::Quit)) { quit_reset(w); }
}

/// Back to "no shutdown in progress": consents given for this attempt are forgotten, nothing was changed.
fn quit_reset(w: &MainWindow) {
    QUIT.with(|q| q.set(QuitState::Idle));
    QUIT_CONSENT.with(|c| c.set(0));
    w.set_quit_kind("".into());
    w.set_quit_waiting(false);
}

fn work_blocked_by_quit(w: &MainWindow) -> bool {
    let blocked = QUIT.with(std::cell::Cell::get) == QuitState::Waiting || QUIT.with(std::cell::Cell::get) == QuitState::Quitting;
    if blocked { staging::notify(w, "Shadowless is closing; no new work is started."); }
    blocked
}

/// Quit Shadowless (tray, or any in-app request). Idempotent: a repeated request never starts a second shutdown and never
/// replaces the stage a pending one is in (a dialog stays what it is, a pending quit keeps waiting).
fn request_quit(w: &MainWindow) {
    if QUIT.with(std::cell::Cell::get) != QuitState::Idle { return; }
    let needs_ui = editor_dirty_for_quit(w) || settings_dirty(w) || w.get_recording() || w.get_editor_busy();
    if needs_ui && !w.window().is_visible() {
        // The confirmations live in the overlay: show it (session restored) and continue from there.
        AFTER_SHOW.with(|a| a.set(Some(AfterShow::Quit)));
        open_overlay(w);
        return;
    }
    quit_stage(w);
}

/// Consent to discard is asked per kind of unsaved work and only RECORDED here: nothing is thrown away until the
/// shutdown is actually committed (quitting discards in-memory edits by itself), so cancelling any later step
/// (Keep recording, Cancel) leaves staged Settings and editor edits exactly as they were.
fn quit_stage(w: &MainWindow) {
    QUIT.with(|q| q.set(QuitState::Confirming));
    let consent = QUIT_CONSENT.with(std::cell::Cell::get);
    let kind = if editor_dirty_for_quit(w) && consent & 1 == 0 { "editor-quit" } else if settings_dirty(w) && consent & 2 == 0 { "settings-quit" } else { "" };
    if !kind.is_empty() {
        NAV_TARGET.with(|t| *t.borrow_mut() = Some(Nav::Quit));
        w.set_discard_kind(kind.into());
        return;
    }
    quit_jobs(w);
}

/// Work Core owns, from the actual state: a recording is finalised by Core's own stop; exports may be waited for or cancelled
/// (a Replace transaction can only be waited for: it must reach a safe point).
fn quit_jobs(w: &MainWindow) {
    if w.get_recording() { QUIT.with(|q| q.set(QuitState::Confirming)); w.set_quit_kind("recording".into()); return; }
    if w.get_editor_busy() {
        QUIT.with(|q| q.set(QuitState::Confirming));
        w.set_quit_kind("export".into());
        return;
    }
    if w.get_action_pending() { QUIT.with(|q| q.set(QuitState::Waiting)); w.set_quit_waiting(true); return; }   // a save/clip publication finishes first
    perform_quit(w, false);
}

fn quit_choice(w: &MainWindow, choice: &str) {
    let kind = w.get_quit_kind();
    w.set_quit_kind("".into());
    match choice {
        "wait" => {
            QUIT.with(|q| q.set(QuitState::Waiting));
            w.set_quit_waiting(true);
            // The job may have ended while the dialog was open: look at the real state now instead of waiting for an
            // event that already happened.
            quit_progress(w);
        }
        "force" => { w.set_quit_waiting(false); perform_quit(w, kind == "export"); }
        _ => quit_reset(w),   // keep / cancel-wait
    }
}

/// A job ended successfully: finish a pending quit once Core is really idle (re-checked, never assumed). Also settles a
/// confirmation that was showing for a job that has meanwhile finished.
fn quit_progress(w: &MainWindow) {
    match QUIT.with(std::cell::Cell::get) {
        QuitState::Waiting if !w.get_editor_busy() && !w.get_action_pending() => {
            w.set_quit_waiting(false);
            QUIT.with(|q| q.set(QuitState::Confirming));
            quit_jobs(w);
        }
        QuitState::Confirming if matches!(w.get_quit_kind().as_str(), "export" | "replace") && !w.get_editor_busy() => {
            w.set_quit_kind("".into());
            quit_jobs(w);
        }
        _ => {}
    }
}

/// The export a pending quit was waiting for failed or was cancelled. The user's intent was "quit when finished", and it
/// did not finish: stay open, show the outcome, and let them decide again.
fn quit_job_failed(w: &MainWindow) {
    let waiting = QUIT.with(std::cell::Cell::get) == QuitState::Waiting;
    let stale_dialog = QUIT.with(std::cell::Cell::get) == QuitState::Confirming && matches!(w.get_quit_kind().as_str(), "export" | "replace");
    if waiting || stale_dialog {
        quit_reset(w);
        staging::notify(w, "The export did not finish, so Shadowless stays open.");
    }
}

fn perform_quit(w: &MainWindow, force: bool) {
    // `force` = the user chose to cancel a running export. Otherwise Core itself refuses while a job it tracks is running.
    let Some(actions) = staging::current_actions() else { let _ = slint::quit_event_loop(); return; };   // no Core connection
    let attempt = QUIT_ATTEMPT.with(|a| { a.set(a.get() + 1); a.get() });
    if let Err(error) = actions.try_send(worker::Command::Quit { force, attempt }) {
        // Queue full: nothing was sent, nothing was torn down. Only a vanished worker means there is nothing left to stop.
        if matches!(error, std::sync::mpsc::TrySendError::Disconnected(_)) { let _ = slint::quit_event_loop(); return; }
        quit_reset(w);
        staging::notify(w, "Shadowless is busy. Try quitting again.");
        return;
    }
    QUIT.with(|q| q.set(QuitState::Quitting));
    w.set_quit_waiting(false);
    // The tray stays until Core confirms: a refused or failed shutdown must leave a usable app.
    #[cfg(feature = "layer")]
    player::OVERLAY_HIDDEN.with(|h| h.set(true));
    mic_meter::set_overlay_visible(w, false, "");
    w.invoke_leave_player();
    // No force-kill: if Core does not answer, say so and stay open. The timer belongs to THIS attempt only.
    let weak = w.as_weak();
    slint::Timer::single_shot(Duration::from_secs(20), move || if let Some(w) = weak.upgrade() {
        if QUIT_ATTEMPT.with(std::cell::Cell::get) == attempt && QUIT.with(std::cell::Cell::get) == QuitState::Quitting {
            quit_reset(&w);
            staging::notify(&w, "Core did not confirm the shutdown. Shadowless stays open; nothing was force-killed.");
        }
    });
}

/// Asks before leaving with unsaved work; navigates immediately when there is nothing to lose. True = a dialog is showing.
fn leave_guarded(w: &MainWindow, nav: Nav, editor_kind: &str) -> bool {
    let kind = if editor_dirty(w) { editor_kind } else if settings_dirty(w) && matches!(nav, Nav::Dashboard) { "settings-home" } else { "" };
    if kind.is_empty() { perform_nav(w, nav); return false; }
    NAV_TARGET.with(|t| *t.borrow_mut() = Some(nav));
    w.set_discard_kind(kind.into());
    true
}

/// Shared contextual close/Escape resolution for both the top-right × button and Escape key.
/// Returns `true` when an overlay/dialog/fullscreen/subview was closed or navigated back,
/// and `false` only when already on the root Dashboard (caller hides the overlay).
fn contextual_close(w: &MainWindow) -> bool {
    if !w.get_audio_exclusions_fingerprint().is_empty() { w.invoke_audio_exclusions_cancelled(); return true; }
    if !w.get_quit_kind().is_empty() { quit_choice(w, "keep"); return true; }
    if !w.get_discard_kind().is_empty() { discard_cancel(w); return true; }
    if w.get_recovery_open() { w.set_recovery_open(false); return true; }
    let popups = w.global::<Popups>();
    if popups.get_any() {
        popups.set_any(false);
        popups.set_close_gen(popups.get_close_gen().wrapping_add(1));
        return true;
    }
    if !w.get_confirm_clip().is_empty() {
        w.set_confirm_clip("".into());
        return true;
    }
    let page = w.get_page();
    if page == "player" && w.get_player_fullscreen() {
        w.set_player_fullscreen(false);
        return true;
    }
    if page == "editor" && w.get_editor_fullscreen() {
        w.set_editor_fullscreen(false);
        return true;
    }
    match page.as_str() {
        "dashboard" => false,
        "player" => {
            w.set_player_fullscreen(false);
            w.invoke_leave_player();
            let target = if w.get_prev_page() == "library" { Nav::Library } else { Nav::Dashboard };
            perform_nav(w, target);
            true
        }
        "editor" => {
            let from_library = w.get_prev_page() == "library";
            let target = if from_library { Nav::Library } else { Nav::Dashboard };
            leave_guarded(w, target, if from_library { "editor-back" } else { "editor-home" });
            true
        }
        "settings" => {
            leave_guarded(w, Nav::Dashboard, "settings-home");
            true
        }
        _ => {
            perform_nav(w, Nav::Dashboard);
            true
        }
    }
}

/// The one place Escape is resolved (centralised so every view follows the same priority):
/// 1 discard dialog / popup / dropdown / modal, 2 explicit full screen, 3 unsaved editor edits, 4 staged Settings,
/// 5 any secondary view -> previous view / Dashboard, 6 hide the overlay (Dashboard only).
#[cfg(feature = "layer")]
fn escape_action(w: &MainWindow) -> layer_host::EscapeAction {
    use layer_host::EscapeAction::{Forward, Handled, Hide};
    if !w.global::<Rebind>().get_id().is_empty() { return Forward; }
    if contextual_close(w) { Handled } else { Hide }
}

/// Native folder dialog. Prefers GTK's zenity (uses the XDG file-chooser portal on a portal-enabled desktop), then KDE's kdialog,
/// then yad. `Ok(None)` = cancelled; `Err` = no dialog tool installed (the path can still be typed).
fn pick_folder(start: &str, pick: dialogs::Pick) -> Result<Option<String>, String> {
    use std::process::{Command, Stdio};
    let start = if start.is_empty() { String::new() } else { format!("{}/", start.trim_end_matches('/')) };
    // Development/test hook (like SHADOWLESS_DEBUG_PAGE): a stand-in dialog command, so the hide/stage/restore lifecycle can be
    // driven in a headless compositor where GTK dialogs cannot map.
    if let Ok(fake) = std::env::var("SHADOWLESS_PICKER_CMD") {
        return match Command::new(&fake).stdin(Stdio::null()).stderr(Stdio::null()).output() {
            Ok(out) if out.status.success() => { let p = String::from_utf8_lossy(&out.stdout).trim().to_string(); Ok((!p.is_empty()).then_some(p)) }
            Ok(_) => Ok(None),
            Err(e) => Err(format!("File chooser failed: {e}")),
        };
    }
    #[cfg(windows)]
    {
        return if pick != dialogs::Pick::Folder {
            capture_overlays::pick_windows_file(pick)
        } else {
            capture_overlays::pick_windows_folder(&start)
        };
    }
    #[cfg(not(windows))]
    {
    let media = pick != dialogs::Pick::Folder;
    #[cfg(target_os = "linux")]
    if media {
        if let Ok(picked) = dialogs::pick_media_portal(pick) {
            return Ok(picked);
        }
    }
    let attempts: [(&str, Vec<String>); 3] = if media {
        let (title, kind, extensions) = (pick.title(), pick.kind(), pick.extensions());
        [
            ("zenity", vec!["--file-selection".into(), format!("--title={title}"), format!("--file-filter={kind} | {extensions}")]),
            ("kdialog", vec!["--getopenfilename".into(), ".".into(), format!("{kind} ({extensions})"), "--title".into(), title.into()]),
            ("yad", vec!["--file".into(), format!("--title={title}"), format!("--file-filter={kind} | {extensions}")]),
        ]
    } else { [
        ("zenity", vec!["--file-selection".into(), "--directory".into(), "--title=Shadowless: choose the replay folder".into(), format!("--filename={start}")]),
        ("kdialog", vec!["--getexistingdirectory".into(), start.clone(), "--title".into(), "Shadowless: choose the replay folder".into()]),
        ("yad", vec!["--file".into(), "--directory".into(), "--title=Shadowless: choose the replay folder".into(), format!("--filename={start}")]),
    ] };
    for (tool, args) in attempts {
        match Command::new(tool).args(&args).stdin(Stdio::null()).stderr(Stdio::null()).output() {
            Ok(out) if out.status.success() => {
                let path = String::from_utf8_lossy(&out.stdout).trim_end_matches(['\n', '\r']).to_string();
                return Ok((!path.is_empty()).then_some(path));
            }
            Ok(_) => return Ok(None),   // the dialog ran and was cancelled
            Err(_) => continue,          // tool not installed
        }
    }
    Err(if media {
        "Could not open the system file chooser."
    } else {
        "No folder dialog is installed (zenity, kdialog or yad): type the path instead."
    }.into())
    }
}

/// The absolute path, as Settings > Storage shows it (no `~`: under a different HOME it would look like the user's own
/// folder). Long paths keep their tail; the full value stays in the tooltip and the Open folder action.
fn display_path(path: &str) -> String {
    let n = path.chars().count();
    if n <= 46 { path.to_owned() } else { format!("…{}", path.chars().skip(n - 44).collect::<String>()) }
}

#[cfg(test)]
mod editor_ui_shots {
    use super::*;
    use i_slint_backend_testing::{TestingBackend, TestingBackendOptions};
    use slint::{ModelRc, PhysicalSize, VecModel};
    use std::path::PathBuf;

    fn capture_shot(window: &MainWindow, w: u32, h: u32, name: &str) {
        window.window().set_size(PhysicalSize::new(w, h));
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(50));
        let snap = window.window().take_snapshot().expect("take_snapshot");
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../shots");
        std::fs::create_dir_all(&dir).expect("create shots dir");
        let path = dir.join(name);
        image::save_buffer(
            &path,
            snap.as_bytes(),
            snap.width(),
            snap.height(),
            image::ColorType::Rgba8,
        )
        .expect("save screenshot png");
        assert_eq!((snap.width(), snap.height()), (w, h), "shot {name} dimensions");
    }

    /// Settings as Windows shows them while a capture runs: nothing here may look editable and do nothing.
    #[test]
    #[cfg(windows)]
    fn settings_locked_during_a_capture_shots() {
        let _ = slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
            threading: false,
            renderer_name: Some("software".into()),
            ..Default::default()
        })));
        let window = MainWindow::new().expect("MainWindow::new");
        crate::refresh_prefs(&window);
        window.set_connection("Connected".into());
        window.set_setting_codec("hevc".into());
        window.set_setting_fps("60".into());
        window.set_win_available(true);
        window.set_replay(true);
        window.set_page("dashboard".into());
        capture_shot(&window, 1280, 900, "dashboard-windows.png");
        // The volume popup of a chip, with its device list.
        window.set_setting_mic(true);
        let names = |list: &[&str]| ModelRc::new(VecModel::from(list.iter().map(|n| slint::SharedString::from(*n)).collect::<Vec<_>>()));
        window.set_audio_output_labels(names(&["Windows default", "Speakers (Headset)", "HDMI (Monitor)"]));
        window.set_audio_output_current("Speakers (Headset)".into());
        let click = slint::LogicalPosition::new(340.0, 556.0);
        window.window().dispatch_event(slint::platform::WindowEvent::PointerPressed { position: click, button: slint::platform::PointerEventButton::Left });
        window.window().dispatch_event(slint::platform::WindowEvent::PointerReleased { position: click, button: slint::platform::PointerEventButton::Left });
        capture_shot(&window, 1280, 900, "dashboard-windows-volume.png");
        window.window().dispatch_event(slint::platform::WindowEvent::KeyPressed { text: slint::platform::Key::Escape.into() });
        window.set_page("settings".into());
        window.set_advanced_app_audio(false);
        window.set_settings_category(0);
        capture_shot(&window, 1280, 900, "settings-appearance-windows.png");
        window.set_settings_category(3);
        capture_shot(&window, 1280, 900, "settings-audio-windows.png");
        window.set_settings_category(2);
        capture_shot(&window, 1280, 900, "settings-video-locked.png");
        window.set_replay(false);
        capture_shot(&window, 1280, 900, "settings-video-idle.png");
        window.set_setting_codec("h264".into());
        capture_shot(&window, 1280, 900, "settings-video-h264.png");
    }

    /// The Windows engine records one track or two, so the choice must work here, except while it captures.
    #[cfg(windows)]
    #[test]
    fn the_recording_mode_can_be_chosen() {
        let _ = slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
            threading: false,
            renderer_name: Some("software".into()),
            ..Default::default()
        })));
        let window = MainWindow::new().expect("MainWindow::new");
        crate::refresh_prefs(&window);
        window.set_connection("Connected".into());
        window.set_advanced_app_audio(false);
        window.set_page("settings".into());
        window.set_settings_category(3);
        let staged = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = staged.clone();
        window.on_stage_setting(move |key, value| seen.borrow_mut().push(format!("{key}={value}")));
        let click = || {
            capture_shot(&window, 1280, 900, "settings-recording-mode.png");
            let (position, button) = (slint::LogicalPosition::new(541.0, 574.0), slint::platform::PointerEventButton::Left);
            window.window().dispatch_event(slint::platform::WindowEvent::PointerPressed { position, button });
            window.window().dispatch_event(slint::platform::WindowEvent::PointerReleased { position, button });
        };
        window.set_replay(true);
        click();
        assert!(staged.borrow().is_empty(), "changed while capturing");
        window.set_replay(false);
        click();
        assert_eq!(*staged.borrow(), ["audio_mode=single"]);
    }

    /// The help card stays while the cursor is anywhere on the icon, and leaves with it.
    #[cfg(windows)]
    #[test]
    fn the_help_card_does_not_take_the_hover() {
        let _ = slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
            threading: false,
            renderer_name: Some("software".into()),
            ..Default::default()
        })));
        let window = MainWindow::new().expect("MainWindow::new");
        window.set_connection("Connected".into());
        window.set_page("settings".into());
        window.set_settings_category(3);
        capture_shot(&window, 1280, 900, "settings-help-closed.png");
        let hover = |x: f32, y: f32| {
            window.window().dispatch_event(slint::platform::WindowEvent::PointerMoved { position: slint::LogicalPosition::new(x, y) });
            i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(50));
            window.global::<HelpTip>().get_shown()
        };
        // "Boost": the icon is 16 px wide, centred at (389, 422).
        for step in 0..25 {
            assert!(hover(377.0 + step as f32, 422.0), "closed {step} px along the icon");
        }
        for _ in 0..20 { assert!(hover(389.0, 422.0), "closed while resting on the icon"); }
        capture_shot(&window, 1280, 900, "settings-help-open.png");
        assert!(!hover(460.0, 422.0), "on the card, away from the icon");
        // An icon that is removed while hovered never says that the cursor left.
        window.global::<HelpTip>().set_shown(true);
        for _ in 0..20 { hover(460.0, 422.0); }
        assert!(!window.global::<HelpTip>().get_shown(), "the card outlived its icon");
    }

    #[test]
    fn quick_editor_responsive_and_overlay_shots() {
        let _ = slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
            threading: false,
            renderer_name: Some("software".into()),
            ..Default::default()
        })));
        let window = MainWindow::new().expect("MainWindow::new");
        window.set_page("editor".into());
        window.set_connection("Connected".into());
        window.set_editor_name("Valorant · Clutch 4K (2026-12-14).mp4".into());
        window.set_editor_duration_ms(30_000);
        window.set_editor_start_ms(3_000.0);
        window.set_editor_end_ms(21_000.0);
        window.set_editor_playhead_ms(8_000.0);
        window.set_editor_effective_start_ms(3_000.0);
        window.set_video_aspect(16.0 / 9.0);
        window.set_preview_state("ready".into());
        window.set_editor_merge(false);
        window.set_editor_output_count(3);
        window.set_editor_audio_rows(ModelRc::new(VecModel::from(vec![
            EditorAudioRow { label: "Game".into(), track: 0, on: true, visible: true, ..Default::default() },
            EditorAudioRow { label: "Chat".into(), track: 1, on: true, visible: true, ..Default::default() },
            EditorAudioRow { label: "Microphone".into(), track: 2, on: true, visible: true, ..Default::default() },
        ])));
        window.set_shared_mixer_rows(ModelRc::new(VecModel::from(vec![
            SharedMixerRow { id: "game".into(), label: "Game".into(), detail: "".into(), is_group: true, indented: false, expandable: false, expanded: false, volume: 1.0, muted: false, effectively_muted: false, stream_ordinal: 0 },
            SharedMixerRow { id: "chat".into(), label: "Chat".into(), detail: "Discord".into(), is_group: true, indented: false, expandable: true, expanded: false, volume: 0.85, muted: false, effectively_muted: false, stream_ordinal: 1 },
            SharedMixerRow { id: "mic".into(), label: "Microphone".into(), detail: "".into(), is_group: true, indented: false, expandable: false, expanded: false, volume: 1.15, muted: false, effectively_muted: false, stream_ordinal: 2 },
        ])));

        // 1. 1920x1080 default (Trim + Separate tracks)
        window.set_editor_export_menu_open(false);
        window.set_editor_replace_confirm_open(false);
        capture_shot(&window, 1920, 1080, "editor-1920x1080.png");

        // 2. 1920x1080 expanded Export split-button menu
        window.set_editor_export_menu_open(true);
        capture_shot(&window, 1920, 1080, "editor-1920x1080-export-menu.png");

        // 3. 1920x1080 Single mixed track + Replace confirmation with destructive audio-loss warning
        window.set_editor_export_menu_open(false);
        window.set_editor_merge(true);
        window.set_editor_output_count(1);
        window.set_editor_replace_loss("separate tracks (merged into 1)".into());
        window.set_editor_replace_confirm_open(true);
        capture_shot(&window, 1920, 1080, "editor-1920x1080-replace-confirm-mixed.png");

        // 4. 1280x720 default (Trim + Separate tracks)
        window.set_editor_replace_confirm_open(false);
        window.set_editor_merge(false);
        window.set_editor_output_count(3);
        window.set_editor_replace_loss("".into());
        capture_shot(&window, 1280, 720, "editor-1280x720.png");

        // 5. 1024x600 Single mixed track + Replace confirmation
        window.set_editor_merge(true);
        window.set_editor_output_count(1);
        window.set_editor_replace_loss("separate tracks (merged into 1)".into());
        window.set_editor_replace_confirm_open(true);
        capture_shot(&window, 1024, 600, "editor-1024x600-replace-mixed.png");
    }

    #[test]
    fn overlay_rect_property_invariants_across_edges_dpi_and_degenerate_work_areas() {
        // Deterministic xorshift64 generator (zero extra crate dependencies).
        let mut state: u64 = 0x5EED_0410_2026_1225;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };

        let check = |monitor: ScreenRect, work: ScreenRect| {
            let got = compute_overlay_rect(monitor, work);
            let (x, y, w, h) = got;
            assert!(w >= 1 && h >= 1, "non-positive size for m={monitor:?} w={work:?} -> {got:?}");

            let m_w = (i64::from(monitor.right) - i64::from(monitor.left)).max(1);
            let m_h = (i64::from(monitor.bottom) - i64::from(monitor.top)).max(1);
            let m_right = (i64::from(monitor.left) + m_w).min(i64::from(i32::MAX));
            let m_bottom = (i64::from(monitor.top) + m_h).min(i64::from(i32::MAX));

            // Always covers the full monitor regardless of taskbar edge (rcWork), minus 1 px DWM alpha guard.
            assert_eq!(x, monitor.left, "x != m.left: {got:?} m={monitor:?}");
            assert_eq!(y, monitor.top, "y != m.top: {got:?} m={monitor:?}");
            assert_eq!(i64::from(w), m_w.clamp(1, i64::from(u32::MAX)), "w != m_w: {got:?} m={monitor:?}");
            let expected_h = if m_h >= 2 { (m_h - 1).clamp(1, i64::from(u32::MAX)) } else { 1 };
            assert_eq!(i64::from(h), expected_h, "h != expected DWM-guarded m_h: {got:?} m={monitor:?}");

            // Containment inside normalized monitor bounds.
            assert!(i64::from(x) + i64::from(w) <= m_right, "right > m.right: {got:?} m={monitor:?}");
            assert!(i64::from(y) + i64::from(h) <= m_bottom, "bottom > m.bottom: {got:?} m={monitor:?}");

            // Fullscreen DWM alpha guard: never cover 100% of a monitor with height >= 2.
            if m_h >= 2 {
                let covers_all = x == monitor.left
                    && y == monitor.top
                    && i64::from(x) + i64::from(w) == m_right
                    && i64::from(y) + i64::from(h) == m_bottom;
                assert!(!covers_all, "covers full monitor without DWM guard: {got:?} m={monitor:?}");
            }

            // Idempotence: feeding the computed rect back as work yields the exact same rectangle.
            let out_rect = ScreenRect {
                left: x,
                top: y,
                right: (i64::from(x) + i64::from(w)) as i32,
                bottom: (i64::from(y) + i64::from(h)) as i32,
            };
            assert_eq!(
                compute_overlay_rect(monitor, out_rect),
                (x, y, w, h),
                "not idempotent for m={monitor:?} w={work:?}"
            );
        };

        let resolutions = [
            (640, 480),
            (1024, 600),
            (1280, 720),
            (1366, 768),
            (1920, 1080),
            (2560, 1440),
            (3440, 1440),
            (3840, 2160),
            (7680, 4320),
        ];
        let dpi_scales = [100u32, 125, 150, 175, 200, 250];
        let offsets = [(0, 0), (-1920, 0), (1920, -240), (-2560, -1440)];

        // Exhaustive grid: 4 edges + auto-hide across resolutions, DPI scales, and monitor origins.
        for &(base_w, base_h) in &resolutions {
            for &dpi in &dpi_scales {
                let bar = ((48 * dpi) / 100) as i32;
                for &(ox, oy) in &offsets {
                    let m = ScreenRect { left: ox, top: oy, right: ox + base_w, bottom: oy + base_h };
                    // Auto-hide / full monitor
                    check(m, m);
                    // Top taskbar
                    check(m, ScreenRect { top: oy + bar, ..m });
                    // Bottom taskbar
                    check(m, ScreenRect { bottom: oy + base_h - bar, ..m });
                    // Left taskbar
                    check(m, ScreenRect { left: ox + bar, ..m });
                    // Right taskbar
                    check(m, ScreenRect { right: ox + base_w - bar, ..m });
                }
            }
        }

        // Degenerate / adversarial cases.
        let tiny = ScreenRect { left: 0, top: 0, right: 1, bottom: 1 };
        check(tiny, tiny);
        let one_by_two = ScreenRect { left: 0, top: 0, right: 1, bottom: 2 };
        check(one_by_two, one_by_two);
        let std_m = ScreenRect { left: 0, top: 0, right: 1920, bottom: 1080 };
        check(std_m, ScreenRect { left: 1920, top: 0, right: 0, bottom: 1080 }); // inverted X
        check(std_m, ScreenRect { left: 0, top: 1080, right: 1920, bottom: 0 }); // inverted Y
        check(std_m, ScreenRect { left: 3000, top: 3000, right: 4000, bottom: 4000 }); // disjoint
        check(std_m, ScreenRect { left: -500, top: -500, right: 5000, bottom: 5000 }); // oversized
        check(ScreenRect { left: 100, top: 100, right: 100, bottom: 100 }, std_m); // zero-area monitor

        // 2,000 randomized multi-monitor cases.
        for _ in 0..2000 {
            let ox = (next() % 10_000) as i32 - 5_000;
            let oy = (next() % 10_000) as i32 - 5_000;
            let mw = (next() % 7_680) as i32 + 1;
            let mh = (next() % 4_320) as i32 + 1;
            let m = ScreenRect { left: ox, top: oy, right: ox + mw, bottom: oy + mh };
            let wl = ox + (next() % 400) as i32 - 100;
            let wt = oy + (next() % 400) as i32 - 100;
            let wr = ox + mw - (next() % 400) as i32 + 100;
            let wb = oy + mh - (next() % 400) as i32 + 100;
            check(m, ScreenRect { left: wl, top: wt, right: wr, bottom: wb });
        }
    }
}
