//! Settings → Input and Settings → About: decoding of Core's `update status`, `input status` and `input devices`
//! replies and the plain-text view state the pages show. Pure functions so every state is unit-tested.

use serde_json::Value;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateInfo {
    pub enabled: bool,
    pub curl: bool,
    pub appimage: bool,
    pub current: String,
    pub current_build: Option<u64>,
    pub git_hash: Option<String>,
    pub state: String,
    pub version: Option<String>,
    pub build: Option<u64>,
    pub download_kind: Option<String>,
    pub size: Option<u64>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InputInfo {
    pub layout: String,
    pub sidecar: bool,
    pub source: String,
    pub detail: String,
    pub access_available: bool,
    pub rule_installed: bool,
    pub cleanup_pending: bool,
    pub helper: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Device {
    pub name: String,
    pub class: String,
    pub triple: String,
    pub readable: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SystemStatus {
    pub update: Option<UpdateInfo>,
    pub input: Option<InputInfo>,
    pub devices: Vec<Device>,
}

fn body(reply: &str, prefix: &str) -> Option<Value> {
    serde_json::from_str(reply.strip_prefix(prefix)?).ok()
}
fn text(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or_default().to_owned()
}
fn flag(v: &Value, key: &str) -> bool {
    v[key].as_bool().unwrap_or(false)
}

pub fn parse_update(reply: &str) -> Option<UpdateInfo> {
    let v = body(reply, "update ")?;
    Some(UpdateInfo {
        enabled: flag(&v, "enabled"),
        curl: flag(&v, "curl"),
        appimage: flag(&v, "appimage"),
        current: text(&v, "current"),
        current_build: v["current_build"].as_u64(),
        git_hash: v["git_hash"].as_str().map(str::to_owned),
        state: text(&v, "state"),
        version: v["version"].as_str().map(str::to_owned),
        build: v["build"].as_u64(),
        download_kind: v["download_kind"].as_str().map(str::to_owned),
        size: v["size"].as_u64(),
        message: v["message"].as_str().map(str::to_owned),
    })
}

pub fn parse_input(reply: &str) -> Option<InputInfo> {
    let v = body(reply, "input ")?;
    Some(InputInfo {
        layout: text(&v, "layout"),
        sidecar: flag(&v, "sidecar"),
        source: text(&v, "source"),
        detail: text(&v, "detail"),
        access_available: flag(&v, "access_available"),
        rule_installed: flag(&v, "rule_installed"),
        cleanup_pending: flag(&v, "cleanup_pending"),
        helper: flag(&v, "helper"),
    })
}

pub fn parse_devices(reply: &str) -> Vec<Device> {
    let Some(v) = body(reply, "input-devices ") else { return Vec::new() };
    v["devices"].as_array().into_iter().flatten().map(|d| Device {
        name: text(d, "name"),
        class: text(d, "class"),
        triple: text(d, "triple"),
        readable: flag(d, "readable"),
    }).collect()
}

/// What the About page shows for updates. `action` is `check`, `install` or empty (no button).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateView {
    pub status: String,
    pub action: &'static str,
    pub action_label: String,
    pub busy: bool,
}

pub fn update_view(info: Option<&UpdateInfo>) -> UpdateView {
    let Some(info) = info else {
        return UpdateView { status: "Update status is unavailable while Core is not connected.".into(), ..UpdateView::default() };
    };
    let view = |status: String, action: &'static str, label: &str, busy: bool| UpdateView { status, action, action_label: label.into(), busy };
    if !info.enabled {
        return view("In-app updates are off in this build. New versions are published on GitHub Releases.".into(), "", "", false);
    }
    if !info.curl {
        return view("Updates need the system curl program, which was not found. Install curl and reopen Settings.".into(), "", "", false);
    }
    let current_label = match (info.current_build, info.git_hash.as_deref().filter(|s| !s.is_empty())) {
        (Some(b), Some(h)) => format!("{} (build {b}, {h})", info.current),
        (Some(b), None) => format!("{} (build {b})", info.current),
        _ => info.current.clone(),
    };
    let version_raw = info.version.clone().unwrap_or_default();
    let version = match info.build.filter(|&b| b > 0) {
        Some(b) => format!("{version_raw} (build {b})"),
        None => version_raw,
    };
    match info.state.as_str() {
        "checking" => view("Checking for updates…".into(), "", "", true),
        "up_to_date" => view(format!("Shadowless {current_label} is up to date."), "check", "Check again", false),
        "available" if !info.appimage => view(
            format!("Shadowless {version} is available. Download it from GitHub Releases: in-app install works only when Shadowless runs from its AppImage."),
            "check", "Check again", false,
        ),
        "available" => view(format!("Shadowless {version} is available ({}).", size_text(info.size)), "install", "Install update…", false),
        "downloading" => view(format!("Downloading Shadowless {version}…"), "", "", true),
        "verifying" => view("Verifying the download (SHA-256)…".into(), "", "", true),
        "installing" => view("Installing…".into(), "", "", true),
        "prepared" => view(info.message.clone().unwrap_or_else(|| "Update prepared. Close Shadowless to finish it.".into()), "", "", false),
        "installed" => view(info.message.clone().unwrap_or_else(|| "Update installed. Restart Shadowless to use it.".into()), "", "", false),
        "failed" => view(info.message.clone().unwrap_or_else(|| "The update failed.".into()), "check", "Try again", false),
        _ => view(format!("Shadowless {current_label}"), "check", "Check for updates", false),
    }
}

fn size_text(size: Option<u64>) -> String {
    size.map_or_else(|| "size unknown".into(), |bytes| format!("{:.1} MB", bytes as f64 / 1_000_000.0))
}

/// Input page status line, an actionable problem (empty when none) and whether access controls apply.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InputView {
    pub status: String,
    pub problem: String,
    pub can_grant: bool,
    pub show_revoke: bool,
    pub can_revoke: bool,
}

pub fn input_view(info: Option<&InputInfo>) -> InputView {
    let Some(info) = info else {
        return InputView { status: "Input overlay is only available on Linux with Core connected.".into(), ..InputView::default() };
    };
    let status = match (info.layout.as_str(), info.source.as_str()) {
        ("none" | "", _) => "Input overlay is off. Shadowless does not open any input device.".to_owned(),
        (_, "active") => "Reading the selected input devices for the overlay.".into(),
        (_, "no-devices") => "No supported keyboard, mouse or controller is connected.".into(),
        (_, "permission-denied") => "Shadowless cannot read your input devices yet.".into(),
        (_, "error") => format!("The input source stopped: {}", info.detail),
        _ => "The input source is not running.".into(),
    };
    let access_available = info.helper && info.access_available;
    let show_revoke = info.rule_installed || info.cleanup_pending;
    let problem = if info.cleanup_pending {
        if access_available {
            "Input access removal is incomplete. Select Revoke access to try again.".into()
        } else {
            "Input access removal is incomplete. Automatic cleanup is unavailable.".into()
        }
    } else if !info.helper {
        "The input access helper is not installed with this build, so access cannot be granted from here.".to_owned()
    } else if !info.access_available {
        "Access setup is unavailable: pkexec (polkit) was not found.".into()
    } else if info.source == "permission-denied" {
        "Grant access to the devices below. Your system asks for your password once; the permission stays after a restart.".into()
    } else {
        String::new()
    };
    InputView {
        status, problem, can_grant: access_available && !info.cleanup_pending,
        show_revoke, can_revoke: show_revoke && access_available,
    }
}

/// `access_event` from Core: `event input-access {"result":"...","message":"..."}` → a user-facing line.
pub fn access_message(line: &str) -> Option<String> {
    let v = body(line, "event input-access ")?;
    let message = text(&v, "message");
    Some(if message.is_empty() { text(&v, "result") } else { message })
}

/// `shadowless-diagnostics-YYYYMMDD-HHMMSS.zip` inside `folder`, never an existing file.
pub fn diagnostics_destination(folder: &std::path::Path, stamp: &str) -> std::path::PathBuf {
    for n in 0.. {
        let suffix = if n == 0 { String::new() } else { format!("-{n}") };
        let path = folder.join(format!("shadowless-diagnostics-{stamp}{suffix}.zip"));
        if path.symlink_metadata().is_err() {
            return path;
        }
    }
    unreachable!()
}

/// Core's `migration status`: text for the user only when the automatic 0.3 migration failed (it is retried at
/// the next start; nothing was changed). Success, fresh installs and older Cores say nothing.
pub fn migration_notice(reply: &str) -> Option<String> {
    let v = body(reply, "migration ")?;
    (v["state"].as_str() == Some("failed"))
        .then(|| format!("Your previous Shadowless settings were not carried over: {}", text(&v, "detail")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(state: &str, extra: &str) -> UpdateInfo {
        parse_update(&format!(r#"update {{"enabled":true,"curl":true,"appimage":true,"current":"0.4.0","state":"{state}"{extra}}}"#)).unwrap()
    }

    #[test]
    fn update_states_map_to_distinct_texts_and_actions() {
        let off = UpdateInfo { enabled: false, ..update("idle", "") };
        assert_eq!(update_view(Some(&off)).action, "");
        assert!(update_view(Some(&off)).status.contains("off in this build"));
        let no_curl = UpdateInfo { curl: false, ..update("idle", "") };
        assert!(update_view(Some(&no_curl)).status.contains("Install curl"));
        assert_eq!(update_view(Some(&update("idle", ""))).action, "check");
        assert!(update_view(Some(&update("checking", ""))).busy);
        let available = update("available", r#","version":"0.4.1","size":123000000"#);
        let view = update_view(Some(&available));
        assert_eq!((view.action, view.status.as_str()), ("install", "Shadowless 0.4.1 is available (123.0 MB)."));
        let no_appimage = UpdateInfo { appimage: false, ..available };
        assert_eq!(update_view(Some(&no_appimage)).action, "check");
        let phases: Vec<String> = ["downloading", "verifying", "installing"].iter()
            .map(|s| update_view(Some(&update(s, r#","version":"0.4.1""#))).status).collect();
        assert_eq!(phases, ["Downloading Shadowless 0.4.1…", "Verifying the download (SHA-256)…", "Installing…"]);
        let prepared = update_view(Some(&update("prepared", r#","message":"Close Shadowless to apply.""#)));
        assert_eq!((prepared.status.as_str(), prepared.action, prepared.busy), ("Close Shadowless to apply.", "", false));
        let failed = update_view(Some(&update("failed", r#","message":"Update SHA-256 verification failed; the installed AppImage was preserved.""#)));
        assert_eq!((failed.action, failed.busy), ("check", false));
        assert!(failed.status.contains("preserved"));
        assert!(update_view(None).status.contains("not connected"));
    }

    #[test]
    fn input_status_is_explicit_and_access_needs_the_helper() {
        let info = |layout: &str, source: &str, helper: bool, rule: bool| InputInfo {
            layout: layout.into(), source: source.into(), helper, access_available: true, rule_installed: rule, ..InputInfo::default()
        };
        assert!(input_view(Some(&info("none", "off", true, false))).status.contains("does not open any input device"));
        let denied = input_view(Some(&info("qwerty", "permission-denied", true, false)));
        assert!(denied.problem.contains("Grant access") && denied.can_grant && !denied.can_revoke);
        let no_helper = input_view(Some(&info("qwerty", "permission-denied", false, false)));
        assert!(no_helper.problem.contains("helper is not installed") && !no_helper.can_grant);
        assert!(input_view(Some(&info("qwerty", "active", true, true))).can_revoke);
    }

    #[test]
    fn device_and_event_replies_decode() {
        let devices = parse_devices(r#"input-devices {"devices":[{"name":"Pad","class":"gamepad","triple":"054c:0ce6:gamepad","readable":false}],"all_readable":false}"#);
        assert_eq!(devices, [Device { name: "Pad".into(), class: "gamepad".into(), triple: "054c:0ce6:gamepad".into(), readable: false }]);
        assert!(parse_devices("err nope").is_empty());
        assert_eq!(access_message(r#"event input-access {"result":"Cancelled","message":"The request was cancelled."}"#).as_deref(), Some("The request was cancelled."));
        assert_eq!(parse_input("input {}").unwrap().layout, "");
    }

    #[test]
    fn diagnostics_destination_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let first = diagnostics_destination(dir.path(), "20261210-010203");
        assert_eq!(first.file_name().unwrap(), "shadowless-diagnostics-20261210-010203.zip");
        std::fs::write(&first, b"x").unwrap();
        assert_eq!(diagnostics_destination(dir.path(), "20261210-010203").file_name().unwrap(), "shadowless-diagnostics-20261210-010203-1.zip");
    }

    #[test]
    fn only_a_failed_migration_is_reported() {
        assert_eq!(migration_notice(r#"migration {"state":"failed","detail":"Could not read the current settings: denied"}"#).as_deref(),
            Some("Your previous Shadowless settings were not carried over: Could not read the current settings: denied"));
        for quiet in [r#"migration {"state":"migrated","detail":"12"}"#, r#"migration {"state":"done","detail":""}"#,
            r#"migration {"state":"none","detail":""}"#, "migration null", "err Unsupported", ""] {
            assert_eq!(migration_notice(quiet), None, "{quiet}");
        }
    }
}

#[cfg(test)]
#[test]
fn input_actions_follow_pending_cleanup_even_with_layout_off() {
    let info = parse_input(r#"input {"layout":"none","helper":true,"access_available":true,"cleanup_pending":true}"#).unwrap();
    for (helper, access_available) in [(true, true), (false, false), (true, false)] {
        let pending = InputInfo { helper, access_available, ..info.clone() };
        let view = input_view(Some(&pending));
        assert!(view.problem.starts_with("Input access removal is incomplete."));
        assert!(!view.can_grant);
        assert!(view.show_revoke);
        assert_eq!(view.can_revoke, helper && access_available);
        let active = InputInfo { layout: "qwerty".into(), ..pending.clone() };
        assert!(!input_view(Some(&active)).can_grant);
        let finished = InputInfo { cleanup_pending: false, ..active };
        let view = input_view(Some(&finished));
        assert!(!view.show_revoke && !view.can_revoke);
        assert_eq!(view.can_grant, helper && access_available);
        assert!(!view.problem.contains("removal is incomplete"));
    }
    assert!(input_view(Some(&InputInfo { cleanup_pending: false, rule_installed: true, ..info })).can_revoke);
}

#[cfg(test)]
#[test]
fn consent_copy_describes_model_class_seat_and_persistence() {
    let input = include_str!("../ui/pages/settings/input.slint");
    let translations = include_str!("../i18n/es/LC_MESSAGES/shadowless-app.po").replace("\r\n", "\n");
    let docs = include_str!("../../../docs/LINUX_INPUT_ACCESS.md");
    let consent = input.lines().find(|line| line.contains("I understand:")).unwrap();
    for scope in ["all devices of each selected model and class", "read and write", "active seat user", "until revoked"] {
        assert!(consent.contains(scope), "missing consent scope: {scope}");
        assert!(docs.contains(scope), "missing documentation scope: {scope}");
    }
    let msgid = consent.split('"').nth(1).unwrap();
    assert!(translations.contains(&format!("msgid \"{msgid}\"\nmsgstr \"Lo entiendo:")));
}
