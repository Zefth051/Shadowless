//! Native pickers share a lease with the capture portal. The Wayland visibility feed is independent
//! of the worker that waits for capture commands to finish.
use crate::MainWindow;
use slint::ComponentHandle;
use std::cell::Cell;
use std::path::PathBuf;

thread_local! {
    static PICKING: Cell<bool> = const { Cell::new(false) };
    #[cfg(feature = "layer")]
    static ENDPOINT: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// What a picker offers. The Linux tools take `*.ext` patterns, as Windows does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pick {
    Folder,
    Image,
    Audio,
}

impl Pick {
    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Folder => "Shadowless: choose the replay folder",
            Self::Image => "Shadowless: choose an overlay image or GIF",
            Self::Audio => "Shadowless: choose an audio file",
        }
    }

    pub(crate) fn kind(self) -> &'static str {
        if self == Self::Audio { "Audio" } else { "Images" }
    }

    pub(crate) fn extensions(self) -> &'static str {
        if self == Self::Audio {
            "*.mp3 *.wav *.flac *.ogg *.opus *.m4a *.aac *.wma *.aiff *.mp4 *.mkv *.webm *.mov"
        } else {
            "*.png *.jpg *.jpeg *.bmp *.webp *.gif"
        }
    }
}

pub(crate) fn pick(
    window: &MainWindow,
    start: String,
    complete: impl FnOnce(&MainWindow, Result<Option<String>, String>) + Send + 'static,
) {
    choose(window, move || crate::pick_folder(&start, Pick::Folder), complete);
}

pub(crate) fn pick_media(
    window: &MainWindow,
    complete: impl FnOnce(&MainWindow, Result<Option<String>, String>) + Send + 'static,
) {
    choose(window, || crate::pick_folder("", Pick::Image), complete);
}

/// Reuse the existing native file dialog for Quick Editor imported audio (no new dialog dependency).
#[allow(dead_code)]
pub(crate) fn pick_audio(
    window: &MainWindow,
    complete: impl FnOnce(&MainWindow, Result<Option<String>, String>) + Send + 'static,
) {
    choose(window, || crate::pick_folder("", Pick::Audio), complete);
}

fn choose(
    window: &MainWindow,
    chooser: impl FnOnce() -> Result<Option<String>, String> + Send + 'static,
    complete: impl FnOnce(&MainWindow, Result<Option<String>, String>) + Send + 'static,
) {
    if window.get_action_pending() || PICKING.with(|busy| busy.replace(true)) {
        return;
    }
    #[cfg(windows)]
    crate::hide_windows_for_dialog(window);
    let weak = window.as_weak();
    #[cfg(feature = "layer")]
    let endpoint = ENDPOINT.with(|path| path.borrow().clone());
    #[cfg(not(feature = "layer"))]
    let endpoint: Option<PathBuf> = None;
    std::thread::spawn(move || {
        let picked = match endpoint {
            Some(endpoint) => (|| {
                let mut core =
                    shadowless_client::Client::connect(&endpoint).map_err(|e| e.to_string())?;
                let reply = core.request("dialog begin").map_err(|e| e.to_string())?;
                if reply != "ok" {
                    return Err(crate::worker::plain_core_error(
                        reply.trim_start_matches("err "),
                    ));
                }
                let picked = chooser();
                // Core also releases the lease if this connection drops.
                let _ = core.request("dialog end");
                picked
            })(),
            None => chooser(),
        };
        let _ = slint::invoke_from_event_loop(move || {
            PICKING.with(|busy| busy.set(false));
            if let Some(window) = weak.upgrade() {
                #[cfg(windows)]
                crate::restore_windows_after_dialog(&window);
                complete(&window, picked);
            }
        });
    });
}

#[cfg(target_os = "linux")]
pub(crate) fn pick_media_portal(pick: Pick) -> Result<Option<String>, Box<dyn std::error::Error>> {
    use std::{collections::HashMap, sync::atomic::{AtomicU32, Ordering}};
    use zbus::{
        blocking::{Connection, MessageIterator, Proxy},
        zvariant::{OwnedObjectPath, OwnedValue, Value},
        MatchRule,
    };

    static NEXT: AtomicU32 = AtomicU32::new(0);
    let connection = Connection::session()?;
    let sender = connection.unique_name().ok_or("No session bus name")?
        .as_str().trim_start_matches(':').replace('.', "_");
    let token = format!("shadowless_media_{}", NEXT.fetch_add(1, Ordering::Relaxed));
    let path = format!("/org/freedesktop/portal/desktop/request/{sender}/{token}");
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.portal.Request")?
        .member("Response")?
        .path(path.as_str())?.build();
    let mut responses = MessageIterator::for_match_rule(rule, &connection, Some(1))?;
    let chooser = Proxy::new(&connection, "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop", "org.freedesktop.portal.FileChooser")?;
    let types: &[&str] = if pick == Pick::Audio {
        &["audio/*", "video/mp4", "video/x-matroska", "video/webm", "video/quicktime"]
    } else {
        &["image/png", "image/jpeg", "image/bmp", "image/webp", "image/gif"]
    };
    let filters = vec![(pick.kind(), types.iter().map(|kind| (1u32, *kind)).collect::<Vec<_>>())];
    let options = HashMap::from([
        ("handle_token", Value::from(token.as_str())),
        ("filters", Value::from(filters)),
    ]);
    let handle: OwnedObjectPath = chooser.call("OpenFile", &("", pick.title(), options))?;
    if handle.as_str() != path { return Err("Unexpected file chooser request handle".into()); }
    let signal = responses.next().ok_or("File chooser closed")??;
    let (status, mut results): (u32, HashMap<String, OwnedValue>) = signal.body().deserialize()?;
    match status {
        0 => {
            let paths = Vec::<String>::try_from(results.remove("uris").ok_or("No selected files")?)?;
            let path = paths.first().ok_or("No selected file")?;
            let path = url::Url::parse(path)?.to_file_path().map_err(|()| "Choose a local file")?;
            Ok(Some(path.into_os_string().into_string().map_err(|_| "Invalid path encoding")?))
        }
        1 => Ok(None),
        _ => Err("The system file chooser could not select media".into()),
    }
}

#[cfg(any(feature = "layer", test))]
#[derive(Clone, Copy, Default)]
struct Visibility {
    requested: bool,
    dialog: u64,
}

#[cfg(any(feature = "layer", test))]
impl Visibility {
    fn visible(&self) -> bool {
        self.requested && self.dialog == 0
    }
}

#[cfg(feature = "layer")]
thread_local! {
    static VISIBILITY: Cell<Visibility> = const { Cell::new(Visibility { requested: false, dialog: 0 }) };
}

#[cfg(feature = "layer")]
pub(crate) fn suppressed() -> bool {
    VISIBILITY.with(|visibility| visibility.get().dialog != 0)
}

#[cfg(feature = "layer")]
pub(crate) struct Watch {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(feature = "layer")]
impl Drop for Watch {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(feature = "layer")]
pub(crate) fn watch(
    endpoint: PathBuf,
    window: &MainWindow,
    hooks: std::rc::Rc<crate::layer_host::Hooks>,
    resident: bool,
) -> std::io::Result<Watch> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use std::time::Duration;

    thread_local! {
        static HOOKS: std::cell::RefCell<Option<std::rc::Rc<crate::layer_host::Hooks>>> = const { std::cell::RefCell::new(None) };
    }

    HOOKS.with(|slot| *slot.borrow_mut() = Some(hooks));
    ENDPOINT.with(|path| *path.borrow_mut() = Some(endpoint.clone()));
    let endpoint = shadowless_core_proto::overlay_socket_path(&endpoint);
    let weak = window.as_weak();
    let stop = Arc::new(AtomicBool::new(false));
    let running = stop.clone();
    std::thread::Builder::new()
        .name("shadowless-visibility".into())
        .spawn(move || {
            while !running.load(Ordering::Relaxed) {
                let listen = || -> std::io::Result<()> {
                    let mut socket = UnixStream::connect(&endpoint)?;
                    socket.set_read_timeout(Some(Duration::from_millis(200)))?;
                    socket.set_write_timeout(Some(Duration::from_millis(200)))?;
                    socket.write_all(b"dialog-listener\n")?;
                    let writer = Arc::new(socket.try_clone()?);
                    let mut reader = BufReader::new(socket);
                    let mut line = String::new();
                    while !running.load(Ordering::Relaxed) {
                        match reader.read_line(&mut line) {
                            Ok(0) => break,
                            Ok(_) => {}
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                                ) =>
                            {
                                continue
                            }
                            Err(err) => return Err(err),
                        }
                        let frame = serde_json::from_str::<serde_json::Value>(&line);
                        line.clear();
                        let Ok(frame) = frame else { continue };
                        match frame["ev"].as_str() {
                            Some("interactive") if resident => {
                                let on = frame["on"].as_bool().unwrap_or(false);
                                let _ = slint::invoke_from_event_loop(move || {
                                    VISIBILITY.with(|visibility| {
                                        let mut state = visibility.get();
                                        state.requested = on;
                                        visibility.set(state);
                                    });
                                });
                            }
                            Some("dialog") => {
                                let Some(serial) =
                                    frame["serial"].as_str().and_then(|s| s.parse::<u64>().ok())
                                else {
                                    continue;
                                };
                                let writer = writer.clone();
                                let weak = weak.clone();
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(window) = weak.upgrade() {
                                        VISIBILITY.with(|visibility| {
                                            let mut state = visibility.get();
                                            let was_suppressed = state.dialog != 0;
                                            if !resident && !was_suppressed {
                                                state.requested = window.window().is_visible();
                                            }
                                            state.dialog = serial;
                                            visibility.set(state);
                                            if serial != 0 {
                                                let _ = window.hide();
                                                HOOKS.with(|slot| {
                                                    if let Some(hooks) = slot.borrow().as_ref() {
                                                        *hooks.unmapped.borrow_mut() =
                                                            Some(Box::new(move || {
                                                                let _ = writeln!(
                                                                    &*writer,
                                                                    "dialog-ready {serial}"
                                                                );
                                                            }));
                                                    }
                                                });
                                            } else if was_suppressed && state.visible() {
                                                crate::apply_overlay_visibility(&window, true);
                                            }
                                        });
                                    }
                                });
                            }
                            _ => {}
                        }
                    }
                    Ok(())
                };
                let _ = listen();
                if !running.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        })?;
    Ok(Watch { stop })
}

#[cfg(test)]
mod tests {
    use super::Visibility;

    #[test]
    fn dialog_masks_visibility_without_losing_shortcut_intent() {
        let mut state = Visibility {
            requested: true,
            dialog: 0,
        };
        assert!(state.visible());
        state.dialog = 1;
        assert!(!state.visible());
        state.requested = false; // Alt+Z while the chooser is open
        state.dialog = 0;
        assert!(!state.visible());
        state.dialog = 2;
        state.requested = true;
        assert!(!state.visible());
        state.dialog = 0;
        assert!(state.visible());
    }
}
