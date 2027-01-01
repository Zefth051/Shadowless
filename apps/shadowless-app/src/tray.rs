//! System tray / notification-area entry (restores the legacy tray for the unified app).
//!
//! * Linux: a StatusNotifierItem (+ dbusmenu) served over the session bus with `zbus`, which Core already uses (no new
//!   crate). It works with any SNI host (KDE, DMS, waybar, GNOME with the AppIndicator extension...). Without a host the
//!   app simply runs without a tray; the item is registered again when a host (re)appears, driven by D-Bus signals
//!   (no polling, one blocked thread).
//! * Windows: a classic notification-area icon on a hidden message-only window (`Shell_NotifyIconW`).
//!
//! The tray only reports actions; the application decides what they do (see `main.rs`). Dropping the handle removes it.
#![allow(dead_code)]

use crate::tray_icons::{render_argb32, TrayVisual};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayAction { Open, OpenFolder, Settings, Quit }

pub type Handler = std::sync::Arc<dyn Fn(TrayAction) + Send + Sync>;

/// Item labels, in menu order (ids 1..=4; 0 is the root).
pub struct Labels { pub open: String, pub folder: String, pub settings: String, pub quit: String, pub title: String }

#[cfg(target_os = "linux")]
pub use linux::Tray;
#[cfg(windows)]
pub use windows::Tray;
#[cfg(not(any(target_os = "linux", windows)))]
pub struct Tray;
#[cfg(not(any(target_os = "linux", windows)))]
impl Tray {
    pub fn start(_: Handler, _: Labels) -> Option<Tray> { None }
    pub fn set_state(&self, _: TrayVisual, _: &str) {}
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{render_argb32, Handler, Labels, TrayAction, TrayVisual};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use zbus::zvariant::{OwnedValue, Value};
    use zbus::{blocking::Connection, interface};

    type Pixmap = (i32, i32, Vec<u8>);

    struct DynamicIcon {
        visual: TrayVisual,
        pix24: Vec<u8>,
        pix32: Vec<u8>,
        pix48: Vec<u8>,
        tooltip: String,
    }

    impl DynamicIcon {
        fn new(title: String) -> Self {
            Self {
                visual: TrayVisual::Idle,
                pix24: render_argb32(24, TrayVisual::Idle),
                pix32: render_argb32(32, TrayVisual::Idle),
                pix48: render_argb32(48, TrayVisual::Idle),
                tooltip: title,
            }
        }
        fn update(&mut self, visual: TrayVisual, tooltip: Option<&str>) -> (bool, bool) {
            let mut icon_changed = false;
            let mut tip_changed = false;
            if self.visual != visual {
                self.visual = visual;
                self.pix24 = render_argb32(24, visual);
                self.pix32 = render_argb32(32, visual);
                self.pix48 = render_argb32(48, visual);
                icon_changed = true;
            }
            if let Some(tip) = tooltip {
                if self.tooltip != tip {
                    self.tooltip = tip.to_owned();
                    tip_changed = true;
                }
            }
            (icon_changed, tip_changed)
        }
    }

    struct Item {
        handler: Handler,
        title: String,
        dynamic: Arc<Mutex<DynamicIcon>>,
    }

    #[interface(name = "org.kde.StatusNotifierItem")]
    impl Item {
        #[zbus(property)] fn category(&self) -> &str { "ApplicationStatus" }
        #[zbus(property)] fn id(&self) -> &str { "shadowless" }
        #[zbus(property)] fn title(&self) -> &str { &self.title }
        #[zbus(property)] fn status(&self) -> &str { "Active" }
        #[zbus(property)] fn window_id(&self) -> u32 { 0 }
        #[zbus(property)] fn icon_name(&self) -> &str { "" }
        #[zbus(property)] fn icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
            let g = self.dynamic.lock().unwrap_or_else(|e| e.into_inner());
            vec![(24, 24, g.pix24.clone()), (32, 32, g.pix32.clone()), (48, 48, g.pix48.clone())]
        }
        #[zbus(property)] fn item_is_menu(&self) -> bool { false }
        #[zbus(property)] fn menu(&self) -> zbus::zvariant::ObjectPath<'static> { zbus::zvariant::ObjectPath::from_static_str_unchecked("/MenuBar") }
        #[zbus(property)] fn tool_tip(&self) -> (String, Vec<Pixmap>, String, String) {
            let tip = self.dynamic.lock().unwrap_or_else(|e| e.into_inner()).tooltip.clone();
            (String::new(), vec![], self.title.clone(), tip)
        }
        #[zbus(signal)] async fn new_icon(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;
        #[zbus(signal)] async fn new_tool_tip(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;
        fn activate(&self, _x: i32, _y: i32) { (self.handler)(TrayAction::Open); }
        fn secondary_activate(&self, _x: i32, _y: i32) { (self.handler)(TrayAction::Open); }
        fn context_menu(&self, _x: i32, _y: i32) {}
        fn scroll(&self, _delta: i32, _orientation: &str) {}
    }

    struct Menu { handler: Handler, labels: Labels }

    type Layout = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);

    impl Menu {
        fn props(&self, id: i32) -> HashMap<String, OwnedValue> {
            let mut p: HashMap<String, OwnedValue> = HashMap::new();
            let s = |v: &str| OwnedValue::try_from(Value::from(v)).unwrap();
            match id {
                1 => { p.insert("label".into(), s(&self.labels.open)); }
                2 => { p.insert("label".into(), s(&self.labels.folder)); }
                3 => { p.insert("label".into(), s(&self.labels.settings)); }
                4 => { p.insert("type".into(), s("separator")); }
                5 => { p.insert("label".into(), s(&self.labels.quit)); }
                _ => { p.insert("children-display".into(), s("submenu")); }
            }
            p
        }
        fn child(&self, id: i32) -> OwnedValue {
            let node: Layout = (id, self.props(id), vec![]);
            OwnedValue::try_from(Value::new(node)).unwrap()
        }
    }

    #[interface(name = "com.canonical.dbusmenu")]
    impl Menu {
        #[zbus(property)] fn version(&self) -> u32 { 3 }
        #[zbus(property)] fn text_direction(&self) -> &str { "ltr" }
        #[zbus(property)] fn status(&self) -> &str { "normal" }
        #[zbus(property)] fn icon_theme_path(&self) -> Vec<String> { vec![] }
        fn get_layout(&self, parent: i32, _depth: i32, _props: Vec<String>) -> (u32, Layout) {
            let kids = if parent == 0 { (1..=5).map(|i| self.child(i)).collect() } else { vec![] };
            (1, (parent, self.props(parent), kids))
        }
        fn get_group_properties(&self, ids: Vec<i32>, _props: Vec<String>) -> Vec<(i32, HashMap<String, OwnedValue>)> {
            let ids = if ids.is_empty() { (0..=5).collect() } else { ids };
            ids.into_iter().map(|i| (i, self.props(i))).collect()
        }
        fn get_property(&self, id: i32, name: &str) -> OwnedValue {
            self.props(id).remove(name).unwrap_or_else(|| OwnedValue::try_from(Value::from("")).unwrap())
        }
        fn event(&self, id: i32, event: &str, _data: Value<'_>, _ts: u32) {
            if event != "clicked" { return; }
            match id { 1 => (self.handler)(TrayAction::Open), 2 => (self.handler)(TrayAction::OpenFolder), 3 => (self.handler)(TrayAction::Settings), 5 => (self.handler)(TrayAction::Quit), _ => {} }
        }
        fn event_group(&self, events: Vec<(i32, String, Value<'_>, u32)>) -> Vec<i32> {
            for (id, kind, data, ts) in events { self.event(id, &kind, data, ts); }
            vec![]
        }
        fn about_to_show(&self, _id: i32) -> bool { false }
        fn about_to_show_group(&self, _ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) { (vec![], vec![]) }
    }

    /// Keeps the D-Bus connection (and so the tray item) alive. Dropping it closes the connection explicitly: the bus
    /// releases the item's name at once, even on a quiet bus, instead of whenever the watcher thread next wakes.
    pub struct Tray {
        conn: Option<Connection>,
        stop: Arc<std::sync::atomic::AtomicBool>,
        dynamic: Arc<Mutex<DynamicIcon>>,
    }

    impl Drop for Tray {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(conn) = self.conn.take() { let _ = conn.close(); }
        }
    }

    fn emit_sni_refresh(conn: &Connection, icon_changed: bool, tip_changed: bool) {
        if let Ok(iface) = conn.object_server().interface::<_, Item>("/StatusNotifierItem") {
            let emitter = iface.signal_emitter();
            if icon_changed {
                let _ = zbus::block_on(Item::new_icon(emitter));
            }
            if tip_changed {
                let _ = zbus::block_on(Item::new_tool_tip(emitter));
            }
        }
    }

    fn register(conn: &Connection, name: &str) -> bool {
        conn.call_method(Some("org.kde.StatusNotifierWatcher"), "/StatusNotifierWatcher", Some("org.kde.StatusNotifierWatcher"), "RegisterStatusNotifierItem", &(name,)).is_ok()
    }

    impl Tray {
        /// `None` when there is no session bus. A missing tray host is not an error: the item registers when one appears.
        pub fn start(handler: Handler, labels: Labels) -> Option<Tray> {
            Self::start_on(zbus::blocking::connection::Builder::session().ok()?, handler, labels)
        }

        pub fn set_state(&self, visual: TrayVisual, tooltip: &str) {
            let (icon_changed, tip_changed) = self
                .dynamic
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .update(visual, Some(tooltip));
            if icon_changed || tip_changed {
                if let Some(conn) = &self.conn {
                    emit_sni_refresh(conn, icon_changed, tip_changed);
                }
            }
        }

        pub(super) fn start_on(builder: zbus::blocking::connection::Builder<'_>, handler: Handler, labels: Labels) -> Option<Tray> {
            let name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
            let title = labels.title.clone();
            let dynamic = Arc::new(Mutex::new(DynamicIcon::new(title.clone())));
            let conn = builder
                .name(name.as_str()).ok()?
                .serve_at("/StatusNotifierItem", Item { handler: handler.clone(), title, dynamic: dynamic.clone() }).ok()?
                .serve_at("/MenuBar", Menu { handler, labels }).ok()?
                .build().ok()?;
            // Subscribe BEFORE the first registration attempt: a host that appears in between is seen by the
            // subscription (its registration is repeated), one that was already there is found by the attempt.
            let dbus = zbus::blocking::fdo::DBusProxy::new(&conn).ok()?;
            let changes = dbus.receive_name_owner_changed().ok()?;
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (c2, stop2, name2) = (conn.clone(), stop.clone(), name.clone());
            // One parked thread: registers now if a host is already there and again whenever a host (re)appears. It ends
            // when the connection is closed (the signal stream finishes) or the tray is dropped.
            let _ = std::thread::Builder::new().name("tray-watch".into()).spawn(move || {
                let _ = register(&c2, &name2);
                for change in changes {
                    if stop2.load(std::sync::atomic::Ordering::SeqCst) { break; }
                    let Ok(args) = change.args() else { continue };
                    if args.name().as_str() == "org.kde.StatusNotifierWatcher" && args.new_owner().is_some() { let _ = register(&c2, &name2); }
                }
            });
            Some(Tray { conn: Some(conn), stop, dynamic })
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        /// A private session bus (skipped where dbus-daemon is missing); killed when dropped.
        struct Bus { child: std::process::Child, address: String }
        impl Bus {
            fn start() -> Option<Bus> {
                use std::io::{BufRead, BufReader};
                let mut child = std::process::Command::new("dbus-daemon")
                    .args(["--session", "--nofork", "--print-address=1"])
                    .stdout(std::process::Stdio::piped()).spawn().ok()?;
                let mut address = String::new();
                BufReader::new(child.stdout.take()?).read_line(&mut address).ok()?;
                Some(Bus { child, address: address.trim().to_owned() })
            }
            fn connect(&self) -> Connection {
                zbus::blocking::connection::Builder::address(self.address.as_str()).unwrap().build().unwrap()
            }
            fn tray(&self) -> Option<Tray> {
                let builder = zbus::blocking::connection::Builder::address(self.address.as_str()).unwrap();
                Tray::start_on(builder, Arc::new(|_| {}), Labels { open: "Open".into(), folder: "Folder".into(), settings: "Settings".into(), quit: "Quit".into(), title: "Shadowless".into() })
            }
            fn has_owner(&self, observer: &Connection, name: &str) -> bool {
                zbus::blocking::fdo::DBusProxy::new(observer).unwrap().name_has_owner(name.try_into().unwrap()).unwrap()
            }
        }
        impl Drop for Bus { fn drop(&mut self) { let _ = self.child.kill(); let _ = self.child.wait(); } }

        /// A fake StatusNotifierWatcher recording the item names registered with it.
        struct Watcher(Arc<Mutex<Vec<String>>>);
        #[interface(name = "org.kde.StatusNotifierWatcher")]
        impl Watcher {
            fn register_status_notifier_item(&self, service: &str) { self.0.lock().unwrap().push(service.to_owned()); }
        }

        fn until(what: &str, mut done: impl FnMut() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !done() {
                assert!(Instant::now() < deadline, "timed out: {what}");
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        #[test]
        fn dropping_the_tray_releases_its_bus_name_immediately_on_a_quiet_bus() {
            let Some(bus) = Bus::start() else { eprintln!("dbus-daemon missing: skipped"); return };
            let observer = bus.connect();
            let name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
            let tray = bus.tray().expect("tray starts without a host");
            assert!(bus.has_owner(&observer, &name));
            drop(tray);
            // No other bus traffic is generated here: the release must not depend on a later signal.
            until("the tray name to be released", || !bus.has_owner(&observer, &name));
            // And a second start works (nothing of the first survived).
            let again = bus.tray().expect("second start");
            assert!(bus.has_owner(&observer, &name));
            drop(again);
        }

        #[test]
        fn the_item_registers_with_a_host_that_was_already_there_and_with_one_that_appears_later() {
            let Some(bus) = Bus::start() else { eprintln!("dbus-daemon missing: skipped"); return };
            let name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
            // Host first.
            let early: Arc<Mutex<Vec<String>>> = Arc::default();
            let host = zbus::blocking::connection::Builder::address(bus.address.as_str()).unwrap()
                .name("org.kde.StatusNotifierWatcher").unwrap()
                .serve_at("/StatusNotifierWatcher", Watcher(early.clone())).unwrap()
                .build().unwrap();
            let tray = bus.tray().unwrap();
            until("registration with a present host", || early.lock().unwrap().contains(&name));
            drop(tray);
            // Host disappears, tray starts without one, host appears afterwards.
            host.close().unwrap();
            let late: Arc<Mutex<Vec<String>>> = Arc::default();
            let tray = bus.tray().unwrap();
            let _host = zbus::blocking::connection::Builder::address(bus.address.as_str()).unwrap()
                .name("org.kde.StatusNotifierWatcher").unwrap()
                .serve_at("/StatusNotifierWatcher", Watcher(late.clone())).unwrap()
                .build().unwrap();
            until("registration after the host appeared", || late.lock().unwrap().contains(&name));
            drop(tray);
        }
    }
}

#[cfg(windows)]
mod windows {
    //! Lifecycle (all on one dedicated thread that owns the window, its message loop and the icon):
    //! start  = the thread creates the window with its own state pointer, adds the icon, then reports the result through a
    //!          channel; `Tray::start` returns only after that report, so a handle always means "icon is there".
    //! drop   = `WM_TRAY_QUIT` is posted to that window (a handle only exists after start, so the window exists):
    //!          the window procedure deletes the icon FIRST, then destroys the window; `WM_DESTROY` ends the loop; the
    //!          state release (`WM_NCDESTROY`) destroys the HICON, the thread then signals completion, which `drop` waits for (bounded).
    //! state  = owned per window (`GWLP_USERDATA`, freed on `WM_NCDESTROY`), so a second start after a drop works and no
    //!          callback can outlive its window.
    use super::{Handler, Labels, TrayAction, TrayVisual};
    use crate::tray_icons::render_png_32;
    use std::ptr::{null, null_mut};
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
    use windows_sys::Win32::UI::Shell::{Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW};
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    const WM_TRAY: u32 = WM_APP + 1;
    const WM_TRAY_QUIT: u32 = WM_APP + 2;
    const WM_TRAY_UPDATE: u32 = WM_APP + 3;
    const PNG: &[u8] = include_bytes!("../assets/tray-48.png");
    const ICON_ID: u32 = 1;

    struct PendingUpdate {
        visual: TrayVisual,
        tip: String,
    }

    struct State {
        handler: Handler,
        labels: Labels,
        tip: String,
        icon: HICON,
        visual: TrayVisual,
        pending: Arc<Mutex<Option<PendingUpdate>>>,
        taskbar_created: u32,
    }

    fn wide(s: &str) -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() }

    unsafe fn make_hicon(visual: TrayVisual) -> Option<HICON> {
        let png = render_png_32(visual)?;
        let icon = CreateIconFromResourceEx(png.as_ptr(), png.len() as u32, 1, 0x0003_0000, 32, 32, LR_DEFAULTCOLOR);
        (!icon.is_null()).then_some(icon)
    }

    fn notify_data(hwnd: HWND) -> NOTIFYICONDATAW {
        let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = ICON_ID;
        data
    }

    unsafe fn add_icon(hwnd: HWND, state: &State) -> bool {
        let mut data = notify_data(hwnd);
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        data.uCallbackMessage = WM_TRAY;
        data.hIcon = state.icon;
        for (i, c) in state.tip.encode_utf16().take(127).enumerate() { data.szTip[i] = c; }
        Shell_NotifyIconW(NIM_ADD, &data) != 0
    }

    unsafe fn modify_icon(hwnd: HWND, state: &State) {
        let mut data = notify_data(hwnd);
        data.uFlags = NIF_ICON | NIF_TIP;
        data.hIcon = state.icon;
        for (i, c) in state.tip.encode_utf16().take(127).enumerate() { data.szTip[i] = c; }
        Shell_NotifyIconW(NIM_MODIFY, &data);
    }

    unsafe fn state<'a>(hwnd: HWND) -> Option<&'a mut State> {
        (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State).as_mut()
    }

    unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match msg {
            WM_NCCREATE => {
                let create = lp as *const CREATESTRUCTW;
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, (*create).lpCreateParams as isize);
            }
            WM_NCDESTROY => {
                // The last message of the window: the state is released with it, no callback can run after this.
                let state = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut State;
                if !state.is_null() {
                    let state = Box::from_raw(state);
                    DestroyIcon(state.icon);
                }
            }
            WM_TRAY_UPDATE => {
                let Some(s) = state(hwnd) else { return 0 };
                let update = s.pending.lock().unwrap_or_else(|e| e.into_inner()).take();
                if let Some(upd) = update {
                    let mut changed = false;
                    if s.tip != upd.tip {
                        s.tip = upd.tip;
                        changed = true;
                    }
                    if s.visual != upd.visual {
                        if let Some(next_icon) = make_hicon(upd.visual) {
                            let old = s.icon;
                            s.icon = next_icon;
                            s.visual = upd.visual;
                            modify_icon(hwnd, s);
                            DestroyIcon(old);
                            return 0;
                        }
                    }
                    if changed {
                        modify_icon(hwnd, s);
                    }
                }
                return 0;
            }
            WM_TRAY_QUIT => {
                // Icon first, window second: the shell never sees an icon whose window is already gone.
                Shell_NotifyIconW(NIM_DELETE, &notify_data(hwnd));
                DestroyWindow(hwnd);
                return 0;
            }
            WM_DESTROY => { PostQuitMessage(0); return 0; }
            WM_TRAY => {
                let Some(s) = state(hwnd) else { return 0 };
                let event = (lp & 0xFFFF) as u32;
                if event == WM_LBUTTONUP { (s.handler)(TrayAction::Open); }
                if event == WM_RBUTTONUP {
                    allow_dark_menus();   // each time: the Windows theme can change while the icon is there
                    let menu = CreatePopupMenu();
                    for (id, text) in [(1usize, &s.labels.open), (2, &s.labels.folder), (3, &s.labels.settings)] { AppendMenuW(menu, MF_STRING, id, wide(text).as_ptr()); }
                    AppendMenuW(menu, MF_SEPARATOR, 0, null());
                    AppendMenuW(menu, MF_STRING, 5, wide(&s.labels.quit).as_ptr());
                    let mut pt = POINT { x: 0, y: 0 };
                    GetCursorPos(&mut pt);
                    SetForegroundWindow(hwnd);   // required so the menu closes when the user clicks elsewhere
                    let picked = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, null());
                    DestroyMenu(menu);
                    // The menu loop can dispatch the window's own destruction: the state may be gone by now.
                    if let Some(s) = state(hwnd) {
                        match picked { 1 => (s.handler)(TrayAction::Open), 2 => (s.handler)(TrayAction::OpenFolder), 3 => (s.handler)(TrayAction::Settings), 5 => (s.handler)(TrayAction::Quit), _ => {} }
                    }
                }
                return 0;
            }
            _ => {
                // Explorer restarted (the notification area was recreated): the icon has to be added again.
                if let Some(s) = state(hwnd) { if msg == s.taskbar_created && msg != 0 { add_icon(hwnd, s); return 0; } }
            }
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    }

    /// Dropping the handle removes the icon and ends the tray thread.
    pub struct Tray {
        hwnd: isize,
        pending: Arc<Mutex<Option<PendingUpdate>>>,
        done: mpsc::Receiver<()>,
    }

    impl Drop for Tray {
        fn drop(&mut self) {
            unsafe { PostMessageW(self.hwnd as HWND, WM_TRAY_QUIT, 0, 0); }
            // Bounded: the thread only runs a message loop, but never block the application's exit on it.
            let _ = self.done.recv_timeout(Duration::from_secs(3));
        }
    }

    impl Tray {
        /// One hidden message-only window + one icon, owned by a dedicated thread with its own message loop.
        /// `None` if the window or the icon could not be created.
        pub fn start(handler: Handler, labels: Labels) -> Option<Tray> {
            let (started_tx, started_rx) = mpsc::channel::<Option<isize>>();
            let (done_tx, done_rx) = mpsc::channel::<()>();
            let pending = Arc::new(Mutex::new(None));
            let pending_thread = pending.clone();
            std::thread::Builder::new().name("tray".into()).spawn(move || unsafe {
                let hwnd = create(handler, labels, pending_thread);
                let _ = started_tx.send(hwnd.map(|h| h as isize));
                if hwnd.is_some() {
                    let mut msg: MSG = std::mem::zeroed();
                    while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 { TranslateMessage(&msg); DispatchMessageW(&msg); }
                }
                let _ = done_tx.send(());
            }).ok()?;
            let hwnd = started_rx.recv_timeout(Duration::from_secs(5)).ok()??;
            Some(Tray { hwnd, pending, done: done_rx })
        }

        pub fn set_state(&self, visual: TrayVisual, tooltip: &str) {
            *self.pending.lock().unwrap_or_else(|e| e.into_inner()) = Some(PendingUpdate {
                visual,
                tip: tooltip.to_owned(),
            });
            unsafe { PostMessageW(self.hwnd as HWND, WM_TRAY_UPDATE, 0, 0); }
        }
    }

    /// Lets the menu follow the Windows dark theme. Win32 has no public call for it: Explorer and others use these two
    /// exports of uxtheme, known only by number. Without them the menu stays light. Returns the mode set before.
    unsafe fn allow_dark_menus() -> Option<i32> {
        const SET_PREFERRED_APP_MODE: usize = 135;
        const FLUSH_MENU_THEMES: usize = 136;
        const ALLOW_DARK: i32 = 1;
        let uxtheme = LoadLibraryExW(wide("uxtheme.dll").as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if uxtheme.is_null() { return None; }
        let set = GetProcAddress(uxtheme, SET_PREFERRED_APP_MODE as *const u8)?;
        let flush = GetProcAddress(uxtheme, FLUSH_MENU_THEMES as *const u8)?;
        let before = std::mem::transmute::<unsafe extern "system" fn() -> isize, unsafe extern "system" fn(i32) -> i32>(set)(ALLOW_DARK);
        std::mem::transmute::<unsafe extern "system" fn() -> isize, unsafe extern "system" fn()>(flush)();
        Some(before)
    }

    #[cfg(test)]
    #[test]
    fn windows_accepts_the_dark_menu_mode() {
        unsafe {
            assert!(allow_dark_menus().is_some());
            assert_eq!(allow_dark_menus(), Some(1), "the first call was not stored");
        }
    }

    /// Runs on the tray thread: class, state, window, icon. Everything created here is released on failure.
    unsafe fn create(handler: Handler, labels: Labels, pending: Arc<Mutex<Option<PendingUpdate>>>) -> Option<HWND> {
        let instance = GetModuleHandleW(null());
        let class = wide("ShadowlessTrayWindow");
        let wc = WNDCLASSW { style: 0, lpfnWndProc: Some(proc), cbClsExtra: 0, cbWndExtra: 0, hInstance: instance, hIcon: null_mut(), hCursor: null_mut(), hbrBackground: null_mut(), lpszMenuName: null(), lpszClassName: class.as_ptr() };
        RegisterClassW(&wc);   // already registered by an earlier start: fine
        let icon = make_hicon(TrayVisual::Idle).unwrap_or_else(|| {
            CreateIconFromResourceEx(PNG.as_ptr(), PNG.len() as u32, 1, 0x0003_0000, 32, 32, LR_DEFAULTCOLOR)
        });
        if icon.is_null() { return None; }
        let tip = labels.title.clone();
        let taskbar_created = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
        let state = Box::into_raw(Box::new(State { handler, labels, tip, icon, visual: TrayVisual::Idle, pending, taskbar_created }));
        let hwnd = CreateWindowExW(0, class.as_ptr(), null(), 0, 0, 0, 0, 0, HWND_MESSAGE, null_mut(), instance, state as *const _);
        if hwnd.is_null() {
            // WM_NCCREATE may not have run: free what we still own.
            drop(Box::from_raw(state));
            DestroyIcon(icon);
            return None;
        }
        if !add_icon(hwnd, &*state) {
            DestroyWindow(hwnd);   // WM_NCDESTROY frees the state
            DestroyIcon(icon);
            return None;
        }
        Some(hwnd)
    }
}
