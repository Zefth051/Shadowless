//! Global shortcuts on Windows through `RegisterHotKey` (no hooks, no elevation). Registering a
//! combination another program already owns fails with `ERROR_HOTKEY_ALREADY_REGISTERED`,
//! which is reported as a conflict instead of being overridden.
use crate::shortcuts::{effective, Slot, Status, Trigger, COUNT, IDS};
use std::ptr::null_mut;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, MsgWaitForMultipleObjects, PeekMessageW, ASFW_ANY, MSG, PM_REMOVE,
    QS_ALLINPUT, WM_HOTKEY,
};

const ERROR_HOTKEY_ALREADY_REGISTERED: u32 = 1409;

pub struct Shortcuts {
    changes: Option<Sender<[String; COUNT]>>,
    worker: Option<std::thread::JoinHandle<()>>,
    status: Arc<Mutex<Status>>,
}

impl Shortcuts {
    /// Starts the worker. `activate` runs on the worker thread with an action id.
    pub fn start(_app_id: &str, stored: &[Option<String>; COUNT], activate: impl Fn(&str) + Send + Sync + 'static) -> Self {
        let status = Arc::new(Mutex::new(Status::new("windows", "starting", Slot::Pending)));
        let (changes, rx) = mpsc::channel();
        let shared = status.clone();
        let triggers = effective(stored);
        let worker = std::thread::Builder::new()
            .name("shortcuts".into())
            .spawn(move || run(triggers, rx, &shared, &activate))
            .ok();
        Self { changes: Some(changes), worker, status }
    }

    pub fn set(&self, stored: &[Option<String>; COUNT]) {
        if let Some(changes) = &self.changes {
            let _ = changes.send(effective(stored));
        }
    }

    /// Called by Core after it ran an action (Windows keeps no counters yet).
    pub fn executed(&self) {}

    pub fn activations(&self) -> (u64, u64) {
        (0, 0)
    }

    pub fn status(&self) -> Status {
        self.status.lock().map(|s| s.clone()).unwrap_or_else(|e| e.into_inner().clone())
    }
}

impl Drop for Shortcuts {
    fn drop(&mut self) {
        self.changes = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Hotkeys belong to the thread that registered them, so this thread registers, pumps
/// `WM_HOTKEY` and unregisters.
fn run(mut triggers: [String; COUNT], rx: Receiver<[String; COUNT]>, status: &Mutex<Status>, activate: &dyn Fn(&str)) {
    let mut registered = bind(&triggers, status);
    loop {
        match rx.try_recv() {
            Ok(next) => {
                unbind(&mut registered);
                triggers = next;
                registered = bind(&triggers, status);
            }
            Err(TryRecvError::Disconnected) => {
                unbind(&mut registered);
                return;
            }
            Err(TryRecvError::Empty) => {}
        }
        // Wake at least every 100 ms to look for setting changes; messages wake it earlier.
        unsafe {
            MsgWaitForMultipleObjects(0, std::ptr::null(), 0, 100, QS_ALLINPUT);
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_HOTKEY {
                    if let Some(id) = IDS.get((msg.wParam as usize).wrapping_sub(1)) {
                        if *id == "toggle-overlay" {
                            // Delegate foreground activation rights from Core to shadowless-app.
                            if AllowSetForegroundWindow(ASFW_ANY) == 0 {
                                shadowless_diagnostics::notice!("shortcuts: could not pass on the foreground right: error {}", GetLastError());
                            }
                        }
                        activate(id);
                    }
                }
            }
        }
    }
}

fn bind(triggers: &[String; COUNT], status: &Mutex<Status>) -> Vec<i32> {
    let mut registered = Vec::new();
    let mut slots: [Slot; COUNT] = std::array::from_fn(|_| Slot::Unassigned);
    for (i, text) in triggers.iter().enumerate() {
        let Ok(t) = Trigger::parse(text) else { continue };
        let id = i as i32 + 1;
        // SAFETY: plain Win32 call; a null window registers the hotkey for this thread's queue.
        let (modifiers, vk) = t.windows_registration();
        let ok = unsafe { RegisterHotKey(null_mut(), id, modifiers, vk) } != 0;
        if ok {
            registered.push(id);
            slots[i] = Slot::Active;
        } else if unsafe { GetLastError() } == ERROR_HOTKEY_ALREADY_REGISTERED {
            slots[i] = Slot::Conflict;
        }
    }
    *status.lock().unwrap_or_else(|e| e.into_inner()) = Status { backend: "windows", note: String::new(), slots };
    registered
}

fn unbind(registered: &mut Vec<i32>) {
    for id in registered.drain(..) {
        // SAFETY: unregisters a hotkey this thread registered.
        unsafe { UnregisterHotKey(null_mut(), id) };
    }
}
