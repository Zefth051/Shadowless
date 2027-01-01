//! Pending settings, the original Cancel/Done semantics (SettingsWindow.xaml.cs `UnsavedChanges`):
//! edits on the settings page are only staged; Done sends them to Core one at a time, Cancel drops them.
//! Core accepts one command at a time (`sync_channel(1)`), so the commit queue is drained from `pump`, which is
//! also called whenever an action finishes.
use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::mpsc::SyncSender;

use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::worker::Command;
use crate::{Action, MainWindow};

#[derive(Clone, Debug, PartialEq)]
pub enum Staged {
    /// `change-setting` key/value, exactly as the immediate-apply page sent them before.
    Setting(String, String),
    /// `change-audio` kind/label (device or application track choice).
    Audio(String, String),
}

impl Staged {
    fn slot(&self) -> (u8, &str) {
        match self {
            Staged::Setting(key, _) => (0, key),
            Staged::Audio(kind, _) => (1, kind),
        }
    }
}

thread_local! {
    static PENDING: RefCell<Vec<Staged>> = const { RefCell::new(Vec::new()) };
    static QUEUE: RefCell<VecDeque<Staged>> = const { RefCell::new(VecDeque::new()) };
    static ACTIONS: RefCell<Option<SyncSender<Command>>> = const { RefCell::new(None) };
    /// The change Core is working on right now; if Core rejects it, it goes back to `PENDING` instead of being lost.
    static IN_FLIGHT: RefCell<Option<Staged>> = const { RefCell::new(None) };
    /// Rejections collected while a commit batch drains (Core reports one error per command, and a later success clears it).
    static FAILED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static BATCH: RefCell<bool> = const { RefCell::new(false) };
}

/// The sender of the CURRENT session (replaced on every reconnect).
pub fn current_actions() -> Option<SyncSender<Command>> {
    ACTIONS.with(|a| a.borrow().clone())
}

pub fn set_actions(actions: SyncSender<Command>) {
    ACTIONS.with(|a| *a.borrow_mut() = Some(actions));
}

/// A later edit of the same field replaces the earlier one.
pub fn stage(window: &MainWindow, change: Staged) {
    PENDING.with(|p| {
        let mut p = p.borrow_mut();
        match p.iter_mut().find(|s| s.slot() == change.slot()) {
            Some(existing) => *existing = change,
            None => p.push(change),
        }
        window.set_pending_count(i32::try_from(p.len()).unwrap_or(i32::MAX));
    });
}

/// Puts a change that was not applied back as pending, unless the user already edited that field again meanwhile.
fn restage(window: &MainWindow, change: Staged) {
    PENDING.with(|p| {
        let mut p = p.borrow_mut();
        if !p.iter().any(|s| s.slot() == change.slot()) {
            p.push(change);
        }
        window.set_pending_count(i32::try_from(p.len()).unwrap_or(i32::MAX));
    });
}

pub fn discard(window: &MainWindow) {
    PENDING.with(|p| p.borrow_mut().clear());
    QUEUE.with(|q| q.borrow_mut().clear());
    BATCH.with(|b| *b.borrow_mut() = false);
    window.set_committing(false);
    window.set_pending_count(0);
    window.set_storage_error("".into());
    // Restore the preview immediately, then refresh registration status from Core.
    let saved = window.get_saved_shortcut_rows().iter().collect::<Vec<_>>();
    window.set_shortcut_rows(ModelRc::new(VecModel::from(saved)));
    if let Some(actions) = ACTIONS.with(|a| a.borrow().clone()) {
        let _ = actions.try_send(Command::RefreshShortcuts);
    }
}

/// A capture keeps the settings it started with: stop it before the other changes, start it after them.
fn commit_order(change: &Staged) -> u8 {
    match change {
        Staged::Setting(key, value) if key == "replay_enabled" => if value == "on" { 2 } else { 0 },
        _ => 1,
    }
}

/// Done. Nothing staged: leave the page. Otherwise send the batch; the page is left only when every change was
/// applied, so a rejected change stays visible and pending (the page keeps its drafts) instead of being lost.
pub fn commit(window: &MainWindow) {
    if BATCH.with(|b| *b.borrow()) {
        return;
    }
    if PENDING.with(|p| p.borrow().is_empty()) {
        window.set_page("dashboard".into());
        return;
    }
    if window.get_connection() != "Connected" {
        // Keep everything pending; the user can retry when Core is back.
        notify(window, "Core is not connected. Your changes are still pending.");
        return;
    }
    let mut staged: Vec<Staged> = PENDING.with(|p| std::mem::take(&mut *p.borrow_mut()));
    staged.sort_by_key(commit_order);
    window.set_pending_count(0);
    QUEUE.with(|q| q.borrow_mut().extend(staged));
    BATCH.with(|b| *b.borrow_mut() = true);
    FAILED.with(|f| f.borrow_mut().clear());
    window.set_storage_error("".into());
    window.set_committing(true);
    pump(window);
}

/// Sends the next queued change if Core is idle. Also called whenever a command finished (`ActionFinished`).
pub fn pump(window: &MainWindow) {
    let batch = BATCH.with(|b| *b.borrow());
    // The result of the change that was in flight: a rejection puts it back as pending.
    if let Some(done) = IN_FLIGHT.with(|i| i.borrow_mut().take()) {
        let error = window.get_error_text();
        if !error.is_empty() {
            if matches!(&done, Staged::Setting(key, _) if key == "output_root") {
                // The rejected folder stays in the field (still pending) with the reason next to it; the old destination stays in effect.
                let reason = error.strip_prefix("Could not change setting: ").unwrap_or(&error);
                window.set_storage_error(reason.into());
            }
            FAILED.with(|f| f.borrow_mut().push(error.to_string()));
            restage(window, done);
        }
    }
    if !batch {
        return;
    }
    if window.get_action_pending() {
        return;
    }
    if window.get_connection() != "Connected" {
        abort(window, "Connection to Core lost. Remaining changes are still pending.");
        return;
    }
    let Some(next) = QUEUE.with(|q| q.borrow_mut().pop_front()) else {
        finish(window);
        return;
    };
    let Some(actions) = ACTIONS.with(|a| a.borrow().clone()) else {
        restage(window, next);
        abort(window, "Could not send command to Core: no channel.");
        return;
    };
    IN_FLIGHT.with(|i| *i.borrow_mut() = Some(next.clone()));
    match next.clone() {
        // The Instant Replay switch is a capture action, not a stored setting.
        Staged::Setting(key, value) if key == "replay_enabled" => {
            let action = if value == "on" { Action::StartReplay } else { Action::Stop };
            crate::send_command(window, &actions, Command::Action(action));
        }
        Staged::Setting(key, value) => crate::send_command(window, &actions, Command::Setting(key, value)),
        Staged::Audio(kind, label) => crate::apply_audio_choice(window, &actions, &kind, &label),
    }
    // `send_command` marks Core busy only when the command was queued. If it was not, no `ActionFinished` will come:
    // stop here, keep this and the remaining changes pending and say why, instead of waiting forever.
    if !window.get_action_pending() {
        IN_FLIGHT.with(|i| i.borrow_mut().take());
        restage(window, next);
        let reason = window.get_error_text().to_string();
        abort(window, if reason.is_empty() { "Could not send command to Core." } else { &reason });
    }
}

/// Stops the batch: everything not applied returns to pending.
fn abort(window: &MainWindow, reason: &str) {
    let rest: Vec<Staged> = QUEUE.with(|q| q.borrow_mut().drain(..).collect());
    for change in rest {
        restage(window, change);
    }
    FAILED.with(|f| f.borrow_mut().push(reason.to_owned()));
    finish(window);
}

/// Batch drained. All applied: leave the page. Otherwise stay, with the rejected changes pending and one banner.
fn finish(window: &MainWindow) {
    BATCH.with(|b| *b.borrow_mut() = false);
    window.set_committing(false);
    let failed: Vec<String> = FAILED.with(|f| std::mem::take(&mut *f.borrow_mut()));
    if failed.is_empty() {
        window.set_page("dashboard".into());
        return;
    }
    notify(window, &failed.join("\n"));
}

pub(crate) fn notify(window: &MainWindow, message: &str) {
    window.set_error_text(message.into());
    window.set_notice_message(message.into());
    let weak = window.as_weak();
    slint::Timer::single_shot(std::time::Duration::from_secs(8), move || {
        if let Some(window) = weak.upgrade() {
            window.set_notice_message("".into());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instant_replay_stops_before_and_starts_after_the_other_changes() {
        let set = |key: &str, value: &str| Staged::Setting(key.into(), value.into());
        let mut on = vec![set("replay_enabled", "on"), set("fps", "30"), set("codec", "hevc")];
        on.sort_by_key(commit_order);
        assert_eq!(on, [set("fps", "30"), set("codec", "hevc"), set("replay_enabled", "on")]);
        let mut off = vec![set("fps", "30"), set("replay_enabled", "off")];
        off.sort_by_key(commit_order);
        assert_eq!(off, [set("replay_enabled", "off"), set("fps", "30")]);
    }

    #[test]
    fn same_field_is_replaced_not_duplicated() {
        let mut p = vec![Staged::Setting("codec".into(), "h264".into())];
        let change = Staged::Setting("codec".into(), "av1".into());
        match p.iter_mut().find(|s| s.slot() == change.slot()) {
            Some(existing) => *existing = change,
            None => p.push(change),
        }
        assert_eq!(p, vec![Staged::Setting("codec".into(), "av1".into())]);
        assert_ne!(Staged::Setting("output".into(), "x".into()).slot(), Staged::Audio("output".into(), "x".into()).slot());
    }
}
