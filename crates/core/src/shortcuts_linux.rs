//! Global shortcuts on Linux: XDG GlobalShortcuts portal session (unprivileged).
//! Hyprland's portal does not assign keys itself, so the triggers are also installed as native
//! `global` binds (checked against `hyprctl -j binds` first, never overwriting a foreign bind).
//! When the portal is missing the status says so and the Core CLI (`req <socket> <command>`)
//! remains the compositor-bind fallback.
use crate::shortcuts::{effective, Slot, Status, Trigger, COUNT, IDS};
use std::collections::HashMap;
use std::process::Command;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zbus::blocking::{Connection, MessageIterator};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::MatchRule;

const SERVICE: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const IFACE: &str = "org.freedesktop.portal.GlobalShortcuts";
const DESCRIPTIONS: [&str; COUNT] =
    ["Show or hide the Shadowless overlay", "Save the replay", "Start or stop capture", "Pause or resume recording", "Add a recording marker"];
const LUA_TABLE: &str = "__shadowless_dev_bindings";

pub struct Shortcuts {
    /// Activations received from the portal / executed by Core (tells where an event is lost).
    counters: Arc<(std::sync::atomic::AtomicU64, std::sync::atomic::AtomicU64)>,
    changes: Option<Sender<[String; COUNT]>>,
    worker: Option<std::thread::JoinHandle<()>>,
    status: Arc<Mutex<Status>>,
}

impl Shortcuts {
    /// Starts the worker. `activate` is called from a worker thread with an action id.
    pub fn start(app_id: &str, stored: &[Option<String>; COUNT], activate: impl Fn(&str) + Send + Sync + 'static) -> Self {
        let status = Arc::new(Mutex::new(Status::new("none", "starting", Slot::Pending)));
        let (changes, rx) = mpsc::channel();
        let (shared, app_id) = (status.clone(), app_id.to_owned());
        let triggers = effective(stored);
        let counters: Arc<(std::sync::atomic::AtomicU64, std::sync::atomic::AtomicU64)> = Default::default();
        let received = counters.clone();
        let activate = move |id: &str| {
            received.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            eprintln!("Shadowless: portal delivered shortcut {id}");
            activate(id);
        };
        let worker = std::thread::Builder::new()
            .name("shortcuts".into())
            .spawn(move || run(&app_id, triggers, rx, &shared, Arc::new(activate)))
            .ok();
        Self { counters, changes: Some(changes), worker, status }
    }

    /// Applies new effective triggers (rebinds the session).
    pub fn set(&self, stored: &[Option<String>; COUNT]) {
        if let Some(changes) = &self.changes {
            let _ = changes.send(effective(stored));
        }
    }

    /// Called by Core after it ran an action.
    pub fn executed(&self) {
        self.counters.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// `(received from the portal, executed by Core)`.
    pub fn activations(&self) -> (u64, u64) {
        use std::sync::atomic::Ordering::Relaxed;
        (self.counters.0.load(Relaxed), self.counters.1.load(Relaxed))
    }

    pub fn status(&self) -> Status {
        self.status.lock().map(|s| s.clone()).unwrap_or_else(|e| e.into_inner().clone())
    }
}

impl Drop for Shortcuts {
    /// Removes the compositor binds before Core exits (the worker does it when its channel closes).
    fn drop(&mut self) {
        self.changes = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

type Activate = Arc<dyn Fn(&str) + Send + Sync>;

fn publish(status: &Mutex<Status>, value: Status) {
    *status.lock().unwrap_or_else(|e| e.into_inner()) = value;
}

fn run(app_id: &str, mut triggers: [String; COUNT], rx: Receiver<[String; COUNT]>, status: &Mutex<Status>, activate: Activate) {
    let hyprland = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some();
    let mut hypr = Hypr::default();
    loop {
        let session = match connect(app_id, &triggers, status, &activate, hyprland, &mut hypr) {
            Ok(session) => Some(session),
            Err(reason) => {
                publish(status, Status::new("none", &reason, Slot::Unassigned));
                None
            }
        };
        // Wait for a change; a lost portal is retried every 15 s (e.g. after a portal restart).
        loop {
            match rx.recv_timeout(Duration::from_secs(15)) {
                Ok(next) => {
                    triggers = next;
                    break;
                }
                Err(RecvTimeoutError::Timeout) if session.is_none() => break,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    hypr.remove();
                    return;
                }
            }
        }
        if let Some(session) = session {
            session.close();
        }
        hypr.remove();
    }
}

struct Session {
    conn: Connection,
    handle: OwnedObjectPath,
}

impl Session {
    fn close(&self) {
        let _ = self.conn.call_method(Some(SERVICE), self.handle.as_str(), Some("org.freedesktop.portal.Session"), "Close", &());
    }
}

fn connect(
    app_id: &str,
    triggers: &[String; COUNT],
    status: &Mutex<Status>,
    activate: &Activate,
    hyprland: bool,
    hypr: &mut Hypr,
) -> Result<Session, String> {
    let conn = Connection::session().map_err(|e| format!("no session bus: {e}"))?;
    // A host application registers its identity; sandboxed ones get it from the sandbox.
    let _ = conn.call_method(
        Some(SERVICE),
        PATH,
        Some("org.freedesktop.host.portal.Registry"),
        "Register",
        &(app_id, HashMap::<&str, Value>::new()),
    );
    let version = conn
        .call_method(Some(SERVICE), PATH, Some("org.freedesktop.DBus.Properties"), "Get", &(IFACE, "version"))
        .map_err(|_| "the desktop portal has no GlobalShortcuts interface; bind the Core CLI in the compositor".to_owned())?;
    drop(version);

    let sender = conn.unique_name().map(|n| n.as_str().trim_start_matches(':').replace('.', "_")).unwrap_or_default();
    let token = format!("shadowless_{}", std::process::id());
    let create = request(&conn, &sender, &token, "CreateSession", || {
        let options = HashMap::from([("handle_token", Value::from(token.as_str())), ("session_handle_token", Value::from(token.as_str()))]);
        conn.call_method(Some(SERVICE), PATH, Some(IFACE), "CreateSession", &(options,))
    })?;
    let handle: String = create
        .get("session_handle")
        .and_then(|v| <&str>::try_from(&**v).ok().map(str::to_owned))
        .ok_or("the portal returned no session")?;
    let handle = OwnedObjectPath::try_from(handle).map_err(|e| e.to_string())?;

    // Subscribe before binding so no activation is missed.
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.portal.GlobalShortcuts")
        .and_then(|b| b.member("Activated"))
        .map_err(|e| e.to_string())?
        .build();
    let signals = MessageIterator::for_match_rule(rule, &conn, None).map_err(|e| e.to_string())?;
    let (session_path, notify) = (handle.to_string(), activate.clone());
    let _ = std::thread::Builder::new().name("shortcut-signals".into()).spawn(move || {
        for message in signals.flatten() {
            if let Ok((session, id, _ts, _opts)) = message.body().deserialize::<(OwnedObjectPath, String, u64, HashMap<String, OwnedValue>)>() {
                if session.as_str() == session_path {
                    notify(&id);
                }
            }
        }
    });

    let bind_token = format!("{token}_bind");
    let shortcuts: Vec<(&str, HashMap<&str, Value>)> = IDS
        .iter()
        .zip(DESCRIPTIONS)
        .zip(triggers)
        .filter(|(_, trigger)| !trigger.is_empty())
        .map(|((id, description), trigger)| {
            let mut props = HashMap::from([("description", Value::from(description))]);
            if let Ok(t) = Trigger::parse(trigger) {
                props.insert("preferred_trigger", Value::from(t.portal()));
            }
            (*id, props)
        })
        .collect();
    let results = request(&conn, &sender, &bind_token, "BindShortcuts", || {
        let options = HashMap::from([("handle_token", Value::from(bind_token.as_str()))]);
        conn.call_method(Some(SERVICE), PATH, Some(IFACE), "BindShortcuts", &(&handle, &shortcuts, "", options))
    })?;

    let described: Vec<(String, HashMap<String, OwnedValue>)> = results
        .get("shortcuts")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| Vec::<(String, HashMap<String, OwnedValue>)>::try_from(v).ok())
        .unwrap_or_default();
    let assigned = |id: &str| {
        described.iter().any(|(i, p)| {
            i == id && p.get("trigger_description").and_then(|v| <&str>::try_from(&**v).ok()).is_some_and(|s| !s.is_empty())
        })
    };
    let mut slots: [Slot; COUNT] = std::array::from_fn(|i| if assigned(IDS[i]) { Slot::Active } else { Slot::Unassigned });
    let mut backend = "portal";
    if hyprland {
        // xdph never assigns keys: install native global binds (conflicts are reported, not overwritten).
        backend = "portal+hyprland";
        slots = hypr.install(app_id, triggers);
    }
    publish(status, Status { backend, note: String::new(), slots });
    Ok(Session { conn, handle })
}

/// Calls a portal method that answers through `Request::Response`; returns its results.
fn request(
    conn: &Connection,
    sender: &str,
    token: &str,
    method: &str,
    call: impl FnOnce() -> zbus::Result<zbus::Message>,
) -> Result<HashMap<String, OwnedValue>, String> {
    let path = format!("/org/freedesktop/portal/desktop/request/{sender}/{token}");
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.portal.Request")
        .and_then(|b| b.member("Response"))
        .and_then(|b| b.path(path.as_str()))
        .map_err(|e| e.to_string())?
        .build();
    let mut responses = MessageIterator::for_match_rule(rule, conn, None).map_err(|e| e.to_string())?;
    call().map_err(|e| format!("{method}: {e}"))?;
    // The iterator has no timeout: wait on a helper thread so a silent portal cannot hang the worker.
    let (tx, rx) = mpsc::channel();
    let _ = std::thread::spawn(move || {
        let reply = responses.next().and_then(Result::ok).and_then(|m| m.body().deserialize::<(u32, HashMap<String, OwnedValue>)>().ok());
        let _ = tx.send(reply);
    });
    match rx.recv_timeout(Duration::from_secs(30)) {
        Ok(Some((0, results))) => Ok(results),
        Ok(Some(_)) => Err(format!("{method} was cancelled or rejected")),
        _ => Err(format!("{method} timed out")),
    }
}

/// Native Hyprland `global` binds owned by this Core.
#[derive(Default)]
struct Hypr {
    owned: Vec<Trigger>,
    ids: Vec<&'static str>,
    lua: bool,
}

fn hyprctl(args: &[&str]) -> Option<String> {
    let out = Command::new("hyprctl").args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

impl Hypr {
    fn install(&mut self, app_id: &str, triggers: &[String; COUNT]) -> [Slot; COUNT] {
        let binds: Vec<serde_json::Value> =
            hyprctl(&["-j", "binds"]).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let mut slots: [Slot; COUNT] = std::array::from_fn(|_| Slot::Unassigned);
        // Binds left by a Core that died without cleaning up carry our description: drop them first.
        let (stale, binds): (Vec<_>, Vec<_>) = binds
            .into_iter()
            .partition(|b| b["description"].as_str().is_some_and(|d| d.starts_with("Shadowless dev:")));
        for b in &stale {
            let mask = b["modmask"].as_u64().unwrap_or(0);
            let mut parts = Vec::new();
            for (bit, name) in [(4, "CTRL"), (8, "ALT"), (1, "SHIFT"), (64, "SUPER")] {
                if mask & bit != 0 {
                    parts.push(name.to_owned());
                }
            }
            parts.push(b["key"].as_str().unwrap_or_default().to_owned());
            hyprctl(&["eval", &format!("hl.unbind(\"{}\")", parts.join(" + "))]);
        }
        for (i, text) in triggers.iter().enumerate() {
            let Ok(t) = Trigger::parse(text) else { continue };
            let (mask, key) = (u64::from(t.hypr_mask()), t.key.to_lowercase());
            let taken = binds.iter().any(|b| {
                b["modmask"].as_u64() == Some(mask) && b["key"].as_str().is_some_and(|k| k.eq_ignore_ascii_case(&key))
            });
            if taken {
                slots[i] = Slot::Conflict;
                continue;
            }
            if self.bind(app_id, IDS[i], &t) {
                slots[i] = Slot::Active;
                self.owned.push(t);
                self.ids.push(IDS[i]);
            }
        }
        slots
    }

    fn bind(&mut self, app_id: &str, id: &str, t: &Trigger) -> bool {
        let modifiers = {
            let mut m = Vec::new();
            for (on, n) in [(t.ctrl, "CTRL"), (t.alt, "ALT"), (t.shift, "SHIFT"), (t.logo, "SUPER")] {
                if on {
                    m.push(n);
                }
            }
            m
        };
        let hypr_key = if t.key == "Space" { "space".to_owned() } else { t.key.clone() };
        if !self.lua {
            let spec = format!("{},{},global,{app_id}:{id}", modifiers.join(" "), hypr_key);
            match hyprctl(&["keyword", "bindp", &spec]) {
                Some(reply) if reply.trim() == "ok" => return true,
                Some(reply) if !(reply.contains("non-legacy") || reply.contains("unknown request")) => return false,
                _ => self.lua = true, // Lua-configured Hyprland: legacy keywords are refused
            }
        }
        let mut parts = modifiers.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        parts.push(hypr_key);
        let code = format!(
            "{LUA_TABLE} = {LUA_TABLE} or {{}}; {LUA_TABLE}[\"{id}\"] = hl.bind(\"{}\", hl.dsp.global(\"{app_id}:{id}\"), {{dont_inhibit=true, submap_universal=true, description=\"Shadowless dev: {id}\"}})",
            parts.join(" + ")
        );
        hyprctl(&["eval", &code]).is_some_and(|r| r.trim() == "ok")
    }

    fn remove(&mut self) {
        for (t, id) in self.owned.drain(..).zip(self.ids.drain(..)) {
            if self.lua {
                let r = format!("{LUA_TABLE}[\"{id}\"]");
                hyprctl(&["eval", &format!("if {LUA_TABLE} and {r} then {r}:remove(); {r}=nil end")]);
            } else {
                let mut m = Vec::new();
                for (on, n) in [(t.ctrl, "CTRL"), (t.alt, "ALT"), (t.shift, "SHIFT"), (t.logo, "SUPER")] {
                    if on {
                        m.push(n);
                    }
                }
                hyprctl(&["keyword", "unbind", &format!("{},{}", m.join(" "), t.key)]);
            }
        }
    }
}

impl Drop for Hypr {
    fn drop(&mut self) {
        self.remove();
    }
}
