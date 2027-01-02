use std::error::Error;
use std::io;
use std::mem::zeroed;
use std::os::windows::io::AsRawHandle;
use std::ptr::null_mut;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{RECT, WAIT_FAILED};
use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
use windows_sys::Win32::System::Threading::INFINITE;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::composition::Composition;
use crate::order::Order;
use crate::pipe::{self, Feed};
use crate::state::{jbool, jstr, State};
use crate::tray::{Labels, Tray, TrayAction};
use crate::tray_icons::TrayVisual;
use crate::view::SoftwarePlatform;
use crate::window::{self, Monitor, Surface, COMPOSITOR_RESTARTED, DISPLAY_CHANGED, ORDER_CHANGED};

const FRAME: Duration = Duration::from_millis(16);
/// The ring turns all the time, and each picture is work for the compositor: 20 to 30 per second are enough.
const RING_FRAME: Duration = Duration::from_millis(33);
/// Shortest time between two checks of the window order, however many windows move.
const ORDER: Duration = Duration::from_millis(250);
const RESET_PAUSE: Duration = Duration::from_millis(250);
/// Resets of the graphics driver in a row before giving up: Core starts the overlay again.
const MAX_RESETS: u32 = 10;

pub fn run() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let selftest = args.iter().any(|a| a == "--selftest");
    let path = args
        .first()
        .filter(|a| !a.to_string_lossy().starts_with("--"));
    if !selftest && path.is_none() {
        return Err("usage: overlay-win <overlay pipe> [--no-menu] [--exit-with-core]".into());
    }
    let platform = SoftwarePlatform::default();
    slint::platform::set_platform(Box::new(platform.clone()))?;
    window::register()?;
    if selftest {
        return self_test(&platform);
    }

    let exit_with_core = args.iter().any(|a| a == "--exit-with-core");
    eprintln!("overlay-win: starting exit_with_core={exit_with_core}");
    let path: std::path::PathBuf = path.unwrap().into();
    let (wake, feed) = pipe::spawn(path.clone(), exit_with_core)?;
    let mut tray: Option<Tray> = None;
    let mut state = State::default();
    let mut monitors: Vec<Monitor> = Vec::new();
    let mut composition = None;
    let mut resets = 0;
    let mut deadline = None;
    let mut last_frame: Option<Instant> = None;
    let mut next_order = Instant::now();
    let mut order_checks = 0;
    let mut order_event = "";
    let mut order = Order::default();
    let mut rebuild = false;

    while pump_messages() {
        let mut changed = false;
        for message in feed.try_iter() {
            changed = true;
            match message {
                Feed::Disconnected(result) if exit_with_core => return Ok(result?),
                Feed::Disconnected(_) => state = State::default(),
                Feed::Line(line) => {
                    let event = jstr(&line, "ev").unwrap_or_default();
                    if event == "quit" {
                        return Ok(());
                    }
                    if event == "tray" {
                        let on = jbool(&line, "on") == Some(true);
                        if on != tray.is_some() {
                            tray = if on { start_tray(&path, &line) } else { None };
                        }
                        continue;
                    }
                    if let Some(sound) = state.apply_event(&event, &line, Instant::now()) {
                        // SND_MEMORY | SND_ASYNC requires the WAV to outlive playback.
                        unsafe {
                            PlaySoundW(
                                sound.wav().as_ptr().cast(),
                                null_mut(),
                                SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
                            );
                        }
                    }
                }
            }
        }

        if let Some(tray) = tray.as_ref().filter(|_| changed) {
            let (visual, tip) = tray_state(&state);
            tray.set_state(visual, tip);
        }

        let now = Instant::now();
        changed |= deadline.is_some_and(|time| time <= now);
        deadline = state.tick(now);
        if COMPOSITOR_RESTARTED.with(|restarted| restarted.replace(false)) {
            composition = None;
            rebuild = true;
        }
        if DISPLAY_CHANGED.with(|dirty| dirty.replace(false)) {
            // New windows fade in again, so they are only made when the displays really changed.
            // No monitors: nothing to show, or every display was off until now.
            rebuild |= monitors.is_empty() || {
                let now = Monitor::enumerate()?;
                monitors.len() != now.len() || !monitors.iter().zip(&now).all(|(old, now)| old.matches(now))
            };
        }
        if std::mem::take(&mut rebuild) {
            monitors.clear();
            changed = true;
        }
        slint::platform::update_timers_and_animations();
        if changed {
            if !state.indicator_visible() && state.toasts.is_empty() {
                monitors.clear();
                composition = None;
            } else {
                if monitors.is_empty() {
                    monitors = Monitor::enumerate()?;
                }
                let composition = match &composition {
                    Some(composition) => composition,
                    None => composition.insert(Composition::new()?),
                };
                for monitor in &mut monitors {
                    monitor.sync(&platform, composition, &state)?;
                }
            }
        }

        let smooth = monitors.iter().flat_map(|m| m.surfaces.iter().flatten()).any(Surface::smooth);
        let frame = if smooth { FRAME } else { RING_FRAME };
        let skipped = last_frame.is_some_and(|last| now < last + frame);
        if !skipped {
            let drawn = surfaces_mut(&mut monitors).try_for_each(Surface::render);
            let lost = composition.as_ref().is_some_and(|composition| composition.lost());
            match drawn {
                Ok(()) if !lost => resets = 0,
                result => {
                    resets += 1;
                    eprintln!("overlay-win: drawing again after a graphics reset: lost={lost} {result:?}");
                    if resets > MAX_RESETS {
                        return Err("the graphics device keeps failing".into());
                    }
                    std::thread::sleep(RESET_PAUSE);
                    monitors.clear();
                    composition = None;
                    // The next pass creates everything again.
                    rebuild = true;
                    continue;
                }
            }
            last_frame = Some(Instant::now());
        }
        if let Some(event) = ORDER_CHANGED.take() {
            order_event = event;
            // Once now and once later: a game can come to the front first and fill the screen after that.
            order_checks = 2;
        }
        if order_checks > 0 && now >= next_order {
            order.start_check();
            monitors.iter().for_each(|monitor| monitor.raise(&mut order, order_event));
            order_checks -= 1;
            next_order = now + ORDER;
        }

        let mut wait = INFINITE;
        let now = Instant::now();
        let mut limit = |duration: Duration| {
            wait = wait.min((duration.as_millis() + 1).min(u128::from(INFINITE - 1)) as u32);
        };
        // Moving a window can report a new DPI in this same pass: do not sleep over it.
        if DISPLAY_CHANGED.get() || COMPOSITOR_RESTARTED.get() {
            limit(Duration::ZERO);
        }
        let mut visible = monitors
            .iter()
            .flat_map(|m| m.surfaces.iter().flatten())
            .peekable();
        if visible.peek().is_some() {
            if order_checks > 0 {
                limit(next_order.saturating_duration_since(now));
            }
            if skipped || visible.any(Surface::animate) {
                limit(last_frame.map_or(Duration::ZERO, |last| (last + frame).saturating_duration_since(now)));
            }
        }
        if let Some(deadline) = deadline {
            limit(deadline.saturating_duration_since(now));
        }
        if let Some(duration) = slint::platform::duration_until_next_timer_update() {
            limit(duration);
        }
        let handle = wake.as_raw_handle();
        let result = unsafe {
            MsgWaitForMultipleObjectsEx(1, &handle, wait, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
        };
        if result == WAIT_FAILED {
            return Err(io::Error::last_os_error().into());
        }
    }
    Ok(())
}

/// The app's tray icon while the app is closed: Core opens it again for every choice.
fn start_tray(path: &std::path::Path, line: &str) -> Option<Tray> {
    let label = |key: &str| jstr(line, key).unwrap_or_default();
    let labels = Labels {
        open: label("open"),
        folder: label("folder"),
        settings: label("settings"),
        quit: label("quit"),
        title: "Shadowless".into(),
    };
    let path = path.to_owned();
    let handler = move |action| {
        let action = match action {
            TrayAction::Open => "open",
            TrayAction::OpenFolder => "folder",
            TrayAction::Settings => "settings",
            TrayAction::Quit => "quit",
        };
        // The click gave this process the right to take the foreground: pass it on to the app that is about to open.
        unsafe { AllowSetForegroundWindow(ASFW_ANY) };
        let path = path.clone();
        std::thread::spawn(move || {
            let line = format!(r#"{{"ev":"tray","action":"{action}"}}"#);
            if let Err(error) = pipe::send(path.as_os_str(), &line) {
                eprintln!("overlay-win: tray: {error}");
            }
        });
    };
    let tray = Tray::start(std::sync::Arc::new(handler), labels);
    if tray.is_none() {
        eprintln!("overlay-win: the tray icon could not be created");
    }
    tray
}

/// Same icons and texts as the app, without the animation.
fn tray_state(state: &State) -> (TrayVisual, &'static str) {
    let (r, g, b) = state.accent_rgb();
    let accent = [r, g, b];
    let (replay, paused) = (state.replay, state.paused);
    if state.recording {
        let tip = if paused { "Shadowless — Recording paused" } else { "Shadowless — Recording" };
        (TrayVisual::Recording { accent, replay, paused, frame: 0 }, tip)
    } else if replay {
        (TrayVisual::Replay { accent, frame: 0 }, "Shadowless — Instant Replay active")
    } else {
        (TrayVisual::Idle, "Shadowless")
    }
}

fn surfaces_mut(monitors: &mut [Monitor]) -> impl Iterator<Item = &mut Surface> {
    monitors
        .iter_mut()
        .flat_map(|monitor| monitor.surfaces.iter_mut().flatten())
}

fn pump_messages() -> bool {
    unsafe {
        let mut msg: MSG = zeroed();
        while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
            if msg.message == WM_QUIT {
                return false;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    true
}

fn self_test(platform: &SoftwarePlatform) -> Result<(), Box<dyn Error>> {
    let mut state = State::default();
    let now = Instant::now();
    state.apply_event("replay", r#"{"ev":"replay","on":true}"#, now);
    let mut monitors = Monitor::enumerate()?;
    let monitor = monitors.first_mut().ok_or("self-test requires a display")?;
    monitor.sync(platform, &Composition::new()?, &state)?;
    let surface = monitor.surfaces[0]
        .as_mut()
        .ok_or("indicator was not created")?;
    let deadline = now + Duration::from_millis(500);
    while pump_messages() {
        slint::platform::update_timers_and_animations();
        surface.render()?;
        if surface.has_pixels() || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(FRAME);
    }
    let (visible, style_ok, width, height) = unsafe {
        let style = GetWindowLongW(surface.hwnd, GWL_EXSTYLE) as u32;
        let mut rect: RECT = zeroed();
        if GetWindowRect(surface.hwnd, &mut rect) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        (
            IsWindowVisible(surface.hwnd) != 0,
            style & window::STYLE == window::STYLE,
            rect.right - rect.left,
            rect.bottom - rect.top,
        )
    };
    let painted = surface.shown && surface.has_pixels();
    let ok = painted
        && style_ok
        && visible
        && width == surface.size.width as i32
        && height == surface.size.height as i32;
    let status = if ok { "pass" } else { "fail" };
    println!(
        r#"{{"selftest":"{status}","composition":{painted},"ex_style_ok":{style_ok},"visible_flag":{visible},"size":[{width},{height}],"note":"window-API readback only; not a visibility test"}}"#,
    );
    if ok {
        Ok(())
    } else {
        Err("window self-test failed".into())
    }
}
