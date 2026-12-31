//! Turns a captured key press into the shortcut text Core validates (`Ctrl+Shift+F10`).
use slint::platform::Key;
use shadowless_core_proto::ShortcutTrigger;

pub const UNSUPPORTED: &str = "That key cannot be used as a shortcut.";
pub const CONFLICT: &str = "That shortcut is already used by Shadowless.";

pub fn setting(text: &str, ctrl: bool, alt: bool, shift: bool, meta: bool) -> Result<String, &'static str> {
    if text == "\u{8}" { return Ok("default".into()); }
    let combo = combo(text, ctrl, alt, shift, meta).ok_or(UNSUPPORTED)?;
    ShortcutTrigger::parse(&combo).map(|key| key.canonical()).map_err(|_| {
        "Letters, digits and Space need Ctrl, Alt or Super."
    })
}

pub fn combo(text: &str, ctrl: bool, alt: bool, shift: bool, meta: bool) -> Option<String> {
    let mut chars = text.chars();
    let c = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    let first_f = char::from(Key::F1);
    let key = match c {
        ' ' => "Space".to_owned(),
        c if (first_f..=char::from(Key::F24)).contains(&c) => format!("F{}", c as u32 - first_f as u32 + 1),
        c if c == char::from(Key::Pause) => "Pause".to_owned(),
        c if c == char::from(Key::SysReq) => "Print".to_owned(),
        // A few backends encode Ctrl+letter as a control character. Slint also uses
        // control characters for named keys such as Tab and Shift.
        '\u{1}'..='\u{7}' | '\u{b}'..='\u{f}' | '\u{1a}' if ctrl => {
            char::from(b'A' + c as u8 - 1).to_string()
        }
        c if c.is_ascii_alphanumeric() => c.to_ascii_uppercase().to_string(),
        c if c.is_alphabetic() => {
            let upper: String = c.to_uppercase().collect();
            if upper.chars().count() == 1 { upper } else { return None }
        }
        c if matches!(c, ';' | '\'' | ',' | '.' | '/' | '[' | ']' | '-' | '=' | '`' | '\\') => c.to_string(),
        _ => return None,
    };
    let mut out = String::new();
    for (on, name) in [(ctrl, "Ctrl"), (alt, "Alt"), (shift, "Shift"), (meta, "Super")] {
        if on {
            out.push_str(name);
            out.push('+');
        }
    }
    out.push_str(&key);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::{combo, setting};
    use slint::platform::{Key, PointerEventButton, WindowEvent};
    use slint::{ComponentHandle, LogicalPosition};
    use std::{cell::RefCell, rc::Rc};

    slint::slint! {
        #[edition = "1.19"]
        import { KeyCapture, Rebind } from "ui/widgets.slint";
        export { Rebind }
        export component CaptureTest inherits Window {
            width: 200px;
            height: 32px;
            callback captured(string, bool, bool, bool, bool) -> bool;
            KeyCapture {
                id: "test";
                width: parent.width;
                captured(text, ctrl, alt, shift, meta) => {
                    root.captured(text, ctrl, alt, shift, meta)
                }
            }
        }
    }

    fn begin(ui: &CaptureTest) {
        let position = LogicalPosition::new(30., 16.);
        ui.window().dispatch_event(WindowEvent::PointerPressed { position, button: PointerEventButton::Left });
        ui.window().dispatch_event(WindowEvent::PointerReleased { position, button: PointerEventButton::Left });
        ui.global::<Rebind>().set_ready(true);
    }

    fn press(ui: &CaptureTest, key: Key) {
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        ui.window().dispatch_event(WindowEvent::KeyReleased { text: key.into() });
    }

    #[test]
    fn valid_key_finishes_capture_and_escape_cancels() {
        assert_eq!(setting("ñ", false, true, false, false), Ok("Alt+Ñ".into()));
        assert!(setting("ñ", false, false, false, false).is_err());
        i_slint_backend_testing::init_no_event_loop();
        let ui = CaptureTest::new().unwrap();
        let captured = Rc::new(RefCell::new(Vec::new()));
        ui.on_captured({
            let captured = captured.clone();
            move |text, ctrl, alt, shift, meta| {
                let Ok(value) = setting(&text, ctrl, alt, shift, meta) else { return false };
                captured.borrow_mut().push(value);
                true
            }
        });
        begin(&ui);
        press(&ui, Key::PageUp);
        assert_eq!(ui.global::<Rebind>().get_id(), "test", "an unsupported key leaves capture open");
        press(&ui, Key::F8);
        press(&ui, Key::F1);
        begin(&ui);
        press(&ui, Key::Escape);
        press(&ui, Key::F12);
        assert_eq!(ui.global::<Rebind>().get_id(), "");
        assert_eq!(*captured.borrow(), ["F8"]);
    }

    #[test]
    fn function_key_events_persist_and_build_platform_registration_requests() {
        use shadowless_core_proto::{Settings, ShortcutTrigger};
        use slint::{Model, ModelRc, VecModel};
        use crate::{staging, MainWindow, ShortcutRow, stage_shortcut, worker::Command};

        i_slint_backend_testing::init_no_event_loop();
        let ui = CaptureTest::new().unwrap();
        let window = MainWindow::new().unwrap();
        window.set_connection("Connected".into());
        let rows = vec![
            ShortcutRow { id: "marker".into(), trigger: "Ctrl+Shift+F9".into(), state: "active".into() },
            ShortcutRow { id: "toggle-overlay".into(), trigger: "Alt+Z".into(), state: "active".into() },
        ];
        window.set_saved_shortcut_rows(ModelRc::new(VecModel::from(rows.clone())));
        window.set_shortcut_rows(ModelRc::new(VecModel::from(rows)));
        let (commands, sent) = std::sync::mpsc::sync_channel(1);
        staging::set_actions(commands);
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("settings");
        ui.on_captured({
            let window = window.as_weak();
            move |text, ctrl, alt, shift, meta| {
                stage_shortcut(&window.unwrap(), "marker", setting(&text, ctrl, alt, shift, meta))
            }
        });
        assert!(!stage_shortcut(&window, "marker", Ok("Alt+Z".into())));
        let conflict = window.global::<crate::Tr>().invoke_message(super::CONFLICT.into(), "".into(), "".into());
        assert_eq!(window.global::<crate::Rebind>().get_error(), conflict);
        assert_eq!(window.get_pending_count(), 0);
        begin(&ui);
        press(&ui, Key::F7);
        assert_eq!(window.get_pending_count(), 1);
        staging::discard(&window);
        assert!(matches!(sent.try_recv().unwrap(), Command::RefreshShortcuts));
        assert_eq!(window.get_pending_count(), 0);
        assert_eq!(window.get_shortcut_rows().row_data(0).unwrap().trigger, "Ctrl+Shift+F9");
        assert!(!path.exists());

        let modifiers = [
            (Key::Control, "Ctrl+", "CTRL+", 0x2, 4),
            (Key::Alt, "Alt+", "ALT+", 0x1, 8),
            (Key::Shift, "Shift+", "SHIFT+", 0x4, 1),
        ];
        for (key, label, vk) in [(Key::F1, "F1", 0x70), (Key::F8, "F8", 0x77), (Key::F12, "F12", 0x7B)] {
            for mask in 0..8 {
                begin(&ui);
                let mut display = String::new();
                let mut portal = String::new();
                let (mut win_flags, mut hypr_mask) = (0x4000, 0);
                let held = modifiers.iter().enumerate().filter(|(bit, _)| mask & (1 << bit) != 0);
                for (_, &(modifier, shown, xdg, win, hypr)) in held.clone() {
                    ui.window().dispatch_event(WindowEvent::KeyPressed { text: modifier.into() });
                    display.push_str(shown);
                    portal.push_str(xdg);
                    win_flags |= win;
                    hypr_mask |= hypr;
                }
                press(&ui, key);
                for (_, &(modifier, ..)) in held.rev() {
                    ui.window().dispatch_event(WindowEvent::KeyReleased { text: modifier.into() });
                }
                assert!(sent.try_recv().is_err(), "capture only stages the setting");
                staging::commit(&window);
                let Command::Setting(setting_key, value) = sent.try_recv().unwrap() else { panic!("expected a staged setting") };
                assert_eq!(setting_key, "shortcut_marker");
                let mut settings = Settings::default();
                settings.set(&setting_key, &value).unwrap();
                settings.save(&path).unwrap();
                window.set_action_pending(false);
                staging::pump(&window);

                let settings = Settings::load(&path);
                let stored = settings.shortcuts[4].as_deref().unwrap();
                assert_eq!(stored, display + label);
                let trigger = ShortcutTrigger::parse(stored).unwrap();
                assert_eq!(trigger.portal(), portal + label);
                assert_eq!((trigger.hypr_key().as_str(), trigger.hypr_mask()), (label, hypr_mask));
                assert_eq!(trigger.windows_registration(), (win_flags, vk));
            }
        }
    }

    #[test]
    fn builds_canonical_text() {
        assert_eq!(combo("\u{f70d}", true, false, true, false).as_deref(), Some("Ctrl+Shift+F10"));
        assert_eq!(combo("z", false, true, false, false).as_deref(), Some("Alt+Z"));
        assert_eq!(combo("Z", false, true, true, false).as_deref(), Some("Alt+Shift+Z"));
        assert_eq!(combo(" ", false, false, false, true).as_deref(), Some("Super+Space"));
        assert_eq!(combo("\u{1a}", true, false, false, false).as_deref(), Some("Ctrl+Z"));
    }

    #[test]
    fn ignores_modifier_only_and_unknown_keys() {
        assert_eq!(combo("\u{10}", false, false, false, false), None); // Shift press
        assert_eq!(combo("", true, false, false, false), None);
        assert_eq!(combo("é", true, false, false, false).as_deref(), Some("Ctrl+É"));
        assert_eq!(combo("ñ", false, true, false, false).as_deref(), Some("Alt+Ñ"));
        assert_eq!(combo("☃", true, false, false, false), None);
        assert_eq!(combo("\t", true, false, false, false), None);
    }
}
