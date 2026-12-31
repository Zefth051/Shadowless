//! In-app updates (Linux AppImage and Windows Setup/Portable). Network and disk work run off the Core thread;
//! the app polls `update status`. Only public builds (feature `public-updates`) check or install.
//! `update install <version>` needs the exact version a completed check offered (the app asks the user to confirm
//! it first). The transport is the system `curl`; when it is missing the verbs fail with an actionable message.

use serde_json::{json, Value};
use shadowless_update::{
    ManifestCheck, OfferedUpdate, Phase, Transport, UpdatePayload, CURRENT_BUILD, CURRENT_VERSION,
    GIT_SHORT_HASH,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    Idle,
    Checking,
    UpToDate,
    Available(OfferedUpdate),
    Busy(Phase, OfferedUpdate),
    #[cfg(windows)]
    Prepared(String, String),
    #[cfg(windows)]
    Completed(String, String),
    Installed(String, String),
    Failed(String),
}

type MakeTransport = Arc<dyn Fn() -> Box<dyn Transport> + Send + Sync>;

fn initial_state() -> State {
    #[cfg(windows)]
    if let Some(result) = windows_install_dir().and_then(|dir| shadowless_update::windows_patch::read_update_result(&dir)) {
        if !result.applied { return State::Failed(format!("The previous update failed: {}", result.message)); }
        if result.version == CURRENT_VERSION && result.build == CURRENT_BUILD {
            return State::Completed(result.version, result.message);
        }
    }
    State::Idle
}

#[cfg(all(test, windows))]
#[test]
fn prepared_is_not_reported_as_installed_and_completed_can_check_again() {
    let mut service = UpdateService::production();
    service.enabled = true;
    service.curl_seen.store(true, Ordering::Relaxed);
    UpdateService::set(&service.state, State::Prepared("9.9.9".into(), "Close Shadowless to apply.".into()));
    let status = service.status_json();
    assert_eq!(status["state"], "prepared");
    assert_eq!(status["version"], "9.9.9");
    assert!(service.admit().unwrap_err().contains("prepared"));
    UpdateService::set(&service.state, State::Completed(CURRENT_VERSION.into(), "Applied".into()));
    assert_eq!(service.status_json()["state"], "installed");
    assert!(service.admit().is_ok());
}

pub(super) struct UpdateService {
    enabled: bool,
    #[cfg(not(windows))]
    appimage: Option<PathBuf>,
    #[cfg(windows)]
    windows_kind: shadowless_update::WindowsPackageKind,
    scratch: PathBuf,
    curl: Arc<dyn Fn() -> bool + Send + Sync>,
    /// curl was found once: no more `curl --version` runs on the Core thread for every status poll.
    curl_seen: AtomicBool,
    transport: MakeTransport,
    state: Arc<Mutex<State>>,
}

#[cfg(windows)]
fn detect_windows_package_kind() -> shadowless_update::WindowsPackageKind {
    let Some(exe) = std::env::current_exe().ok() else {
        return shadowless_update::WindowsPackageKind::Portable;
    };
    let Some(exe_dir) = exe.parent() else {
        return shadowless_update::WindowsPackageKind::Portable;
    };
    let bundle_root = if exe_dir.file_name().is_some_and(|n| n.eq_ignore_ascii_case("runtime")) {
        exe_dir.parent().unwrap_or(exe_dir)
    } else {
        exe_dir
    };
    if bundle_root.join("unins000.exe").is_file() || exe_dir.join("unins000.exe").is_file() {
        shadowless_update::WindowsPackageKind::Setup
    } else {
        shadowless_update::WindowsPackageKind::Portable
    }
}

#[cfg(windows)]
fn windows_install_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe_dir = exe.parent()?;
    let bundle_root = if exe_dir.file_name().is_some_and(|n| n.eq_ignore_ascii_case("runtime")) {
        exe_dir.parent().unwrap_or(exe_dir)
    } else {
        exe_dir
    };
    Some(bundle_root.to_path_buf())
}

#[cfg(windows)]
fn windows_download_dir(kind: shadowless_update::WindowsPackageKind, scratch: &std::path::Path) -> PathBuf {
    if kind == shadowless_update::WindowsPackageKind::Portable {
        if let Some(profile) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
            let downloads = PathBuf::from(profile).join("Downloads");
            if downloads.is_dir() {
                return downloads;
            }
        }
    }
    scratch.join("Shadowless-Update")
}

#[cfg(windows)]
fn install_windows_offered(
    transport: &dyn Transport,
    offered: &OfferedUpdate,
    kind: shadowless_update::WindowsPackageKind,
    scratch: &std::path::Path,
    state: &Mutex<State>,
) -> State {
    if let Err(reason) = shadowless_update::windows_patch::require_unelevated_update() {
        return State::Failed(reason);
    }
    let finish_full = |path: PathBuf| match kind {
        shadowless_update::WindowsPackageKind::Setup => match std::process::Command::new(&path).spawn() {
            Ok(_) => State::Prepared(
                offered.version.clone(),
                format!("Installer launched for Shadowless {}. Close Shadowless if prompted to finish upgrading.", offered.version),
            ),
            Err(_) => State::Failed(format!(
                "Update downloaded and verified at {}, but the installer could not be started.",
                path.display()
            )),
        },
        shadowless_update::WindowsPackageKind::Portable => {
            let _ = std::process::Command::new("explorer.exe")
                .arg(format!("/select,{}", path.display()))
                .spawn();
            State::Prepared(
                offered.version.clone(),
                format!(
                    "Shadowless {} downloaded and verified ({}). Close Shadowless and replace your Portable folder with the ZIP contents.",
                    offered.version,
                    path.display()
                ),
            )
        }
    };

    match &offered.payload {
        UpdatePayload::WindowsManifest(u) => {
            if let (Some(install_dir), Ok(staging)) = (windows_install_dir(),
                tempfile::Builder::new().prefix("Shadowless-Update-").tempdir_in(scratch)) {
                let stage_dir = staging.path().join("stage");
                let launcher_src = install_dir.join("Shadowless.exe");
                if launcher_src.is_file() {
                    let outcome = shadowless_update::windows_patch::stage_windows_update(
                        transport,
                        u,
                        &install_dir,
                        shadowless_update::CURRENT_RUNTIME_EPOCH,
                        &stage_dir,
                        vec![std::process::id()],
                        Some(launcher_src.clone()),
                        &mut |phase| UpdateService::set(state, State::Busy(phase, offered.clone())),
                    );
                    match outcome {
                        shadowless_update::windows_patch::WindowsStageOutcome::Staged { plan_path, .. } => {
                            UpdateService::set(state, State::Busy(Phase::Installing, offered.clone()));
                            let helper = stage_dir.join("shadowless-updater.exe");
                            if std::fs::copy(&launcher_src, &helper).is_ok() {
                                use std::os::windows::process::CommandExt;
                                const DETACHED_PROCESS: u32 = 0x0000_0008;
                                const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
                                if std::process::Command::new(&helper)
                                    .arg("--apply-update")
                                    .arg(&plan_path)
                                    .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
                                    .spawn()
                                    .is_ok()
                                {
                                    let _ = staging.keep();
                                    return State::Prepared(
                                        offered.version.clone(),
                                        format!(
                                            "Shadowless {} (build {}) verified and staged. Close Shadowless to apply the update and relaunch automatically.",
                                            u.version, u.build
                                        ),
                                    );
                                }
                            }
                            // Helper copy/spawn failed: fall through to full package download.
                        }
                        shadowless_update::windows_patch::WindowsStageOutcome::AlreadyCurrent => {
                            return State::Installed(
                                offered.version.clone(),
                                format!("Shadowless {} (build {}) is already installed.", u.version, u.build),
                            );
                        }
                        shadowless_update::windows_patch::WindowsStageOutcome::FallbackFull(_) => {
                            // Automatic fallback to full Setup/Portable below.
                        }
                    }
                }
            }
            let asset = match kind {
                shadowless_update::WindowsPackageKind::Setup => &u.full.setup,
                shadowless_update::WindowsPackageKind::Portable => &u.full.portable,
            };
            let dest = windows_download_dir(kind, scratch);
            match shadowless_update::download_and_verify_windows_asset(
                transport,
                &u.version,
                asset,
                kind,
                &dest,
                &mut |phase| UpdateService::set(state, State::Busy(phase, offered.clone())),
            ) {
                Ok(path) => finish_full(path),
                Err(message) => State::Failed(message),
            }
        }
        UpdatePayload::Legacy(r) => {
            let dest = windows_download_dir(kind, scratch);
            match shadowless_update::download_and_verify_windows_with(
                transport,
                r,
                kind,
                &dest,
                &mut |phase| UpdateService::set(state, State::Busy(phase, offered.clone())),
            ) {
                Ok(path) => finish_full(path),
                Err(message) => State::Failed(message),
            }
        }
        UpdatePayload::LinuxManifest(_) => State::Failed("Unsupported update payload for Windows.".into()),
    }
}

impl UpdateService {
    pub(super) fn production() -> Self {
        Self {
            enabled: shadowless_update::enabled(),
            #[cfg(not(windows))]
            appimage: std::env::var_os("APPIMAGE").map(PathBuf::from).filter(|p| p.is_absolute()),
            #[cfg(windows)]
            windows_kind: detect_windows_package_kind(),
            scratch: std::env::temp_dir(),
            curl: Arc::new(shadowless_update::curl::curl_available),
            transport: Arc::new(|| {
                Box::new(shadowless_update::curl::CurlTransport { user_agent: format!("Shadowless/{CURRENT_VERSION}") })
            }),
            state: Arc::new(Mutex::new(initial_state())),
            curl_seen: AtomicBool::new(false),
        }
    }

    fn can_install(&self) -> bool {
        #[cfg(windows)]
        {
            true
        }
        #[cfg(not(windows))]
        {
            self.appimage.is_some()
        }
    }

    /// Probed until found (the user may install curl while Shadowless runs), then remembered.
    fn has_curl(&self) -> bool {
        if self.curl_seen.load(Ordering::Relaxed) {
            return true;
        }
        let found = (self.curl)();
        self.curl_seen.store(found, Ordering::Relaxed);
        found
    }

    fn state(&self) -> State {
        self.state.lock().map_or(State::Idle, |s| s.clone())
    }

    fn set(state: &Mutex<State>, next: State) {
        if let Ok(mut s) = state.lock() {
            *s = next;
        }
    }

    pub(super) fn status_json(&self) -> Value {
        let state = self.state();
        let (name, offered, message) = match &state {
            State::Idle => ("idle", None, None),
            State::Checking => ("checking", None, None),
            State::UpToDate => ("up_to_date", None, None),
            State::Available(r) => ("available", Some(r), None),
            State::Busy(Phase::Downloading, r) => ("downloading", Some(r), None),
            State::Busy(Phase::Verifying, r) => ("verifying", Some(r), None),
            State::Busy(Phase::Installing, r) => ("installing", Some(r), None),
            State::Installed(_, m) => ("installed", None, Some(m.clone())),
            #[cfg(windows)]
            State::Prepared(_, m) => ("prepared", None, Some(m.clone())),
            #[cfg(windows)]
            State::Completed(_, m) => ("installed", None, Some(m.clone())),
            State::Failed(m) => ("failed", None, Some(m.clone())),
        };
        json!({
            "enabled": self.enabled,
            "curl": self.has_curl(),
            "appimage": self.can_install(),
            "current": CURRENT_VERSION,
            "current_build": CURRENT_BUILD,
            "git_hash": GIT_SHORT_HASH,
            "state": name,
            "version": offered.map(|r| r.version.clone()).or(match &state {
                State::Installed(v, _) => Some(v.clone()),
                #[cfg(windows)] State::Prepared(v, _) => Some(v.clone()),
                #[cfg(windows)] State::Completed(v, _) => Some(v.clone()),
                _ => None }),
            "build": offered.map(|r| r.build).filter(|&b| b > 0),
            "download_kind": offered.map(|r| r.kind.as_str()),
            "size": offered.map(|r| r.size),
            "message": message,
        })
    }

    fn admit(&self) -> Result<(), String> {
        if !self.enabled {
            return Err("In-app updates are disabled in this build. Download new releases from GitHub Releases.".into());
        }
        match self.state() {
            State::Checking | State::Busy(..) => return Err("An update check or install is already running.".into()),
            // The running binary is still the old version: a new check would offer the same release again.
            State::Installed(_, _) => return Err("An update is already installed. Restart Shadowless to use it.".into()),
            #[cfg(windows)]
            State::Prepared(_, _) => return Err("An update is prepared. Close Shadowless to finish it.".into()),
            _ => {}
        }
        if !self.has_curl() {
            return Err("Updates need the system curl program, which was not found. Install curl and try again.".into());
        }
        Ok(())
    }

    pub(super) fn check(&self) -> Result<(), String> {
        self.admit()?;
        Self::set(&self.state, State::Checking);
        let (state, transport) = (self.state.clone(), self.transport.clone());
        #[cfg(windows)]
        let kind = self.windows_kind;
        #[cfg(not(windows))]
        let appimage = self.appimage.clone();
        self.spawn(move || {
            #[cfg(windows)]
            let result = {
                let install_dir = windows_install_dir();
                shadowless_update::check_manifest_windows(
                    &*transport(),
                    shadowless_update::manifest::DEFAULT_MANIFEST_URL,
                    CURRENT_VERSION,
                    CURRENT_BUILD,
                    kind,
                    install_dir.as_deref(),
                    shadowless_update::CURRENT_RUNTIME_EPOCH,
                )
            };
            #[cfg(not(windows))]
            let result = shadowless_update::check_manifest_linux(
                &*transport(),
                shadowless_update::manifest::DEFAULT_MANIFEST_URL,
                CURRENT_VERSION,
                CURRENT_BUILD,
                appimage.as_deref(),
            );
            let next = match result {
                ManifestCheck::Available(offered) => State::Available(offered),
                ManifestCheck::UpToDate => State::UpToDate,
                ManifestCheck::Failed(message) => State::Failed(message),
            };
            Self::set(&state, next);
        })
    }

    /// `version` is what the user confirmed; it must be the release the last check offered.
    pub(super) fn install(&self, version: &str) -> Result<(), String> {
        self.admit()?;
        #[cfg(not(windows))]
        let Some(appimage) = self.appimage.clone() else {
            return Err("Updates can only be installed when Shadowless runs from its AppImage.".into());
        };
        let offered = match self.state() {
            State::Available(offered) if offered.version == version => offered,
            _ => return Err("Check for updates first; no offered update matches that version.".into()),
        };
        Self::set(&self.state, State::Busy(Phase::Downloading, offered.clone()));
        let (state, transport, scratch) = (self.state.clone(), self.transport.clone(), self.scratch.clone());
        #[cfg(windows)]
        let kind = self.windows_kind;
        self.spawn(move || {
            #[cfg(not(windows))]
            let next = {
                let result = match &offered.payload {
                    UpdatePayload::LinuxManifest(u) => shadowless_update::download_and_install_linux_manifest(
                        &*transport(),
                        u,
                        &appimage,
                        &scratch,
                        &mut |phase| Self::set(&state, State::Busy(phase, offered.clone())),
                    )
                    .map(|_| ()),
                    UpdatePayload::Legacy(r) => shadowless_update::download_and_install_with(
                        &*transport(),
                        r,
                        &appimage,
                        &scratch,
                        &mut |phase| Self::set(&state, State::Busy(phase, offered.clone())),
                    ),
                    UpdatePayload::WindowsManifest(_) => Err("Unsupported update payload for Linux.".into()),
                };
                match result {
                    Ok(()) => State::Installed(
                        offered.version.clone(),
                        format!("Shadowless {} is installed. Restart Shadowless to use it.", offered.version),
                    ),
                    Err(message) => State::Failed(message),
                }
            };
            #[cfg(windows)]
            let next = install_windows_offered(&*transport(), &offered, kind, &scratch, &state);
            Self::set(&state, next);
        })
    }

    fn spawn(&self, job: impl FnOnce() + Send + 'static) -> Result<(), String> {
        std::thread::Builder::new().name("update".into()).spawn(job).map(drop).map_err(|error| {
            Self::set(&self.state, State::Failed("Could not start the update task.".into()));
            error.to_string()
        })
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;
    use shadowless_update::{sha256_hex, FetchError, Response};
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    const CONTENT: &[u8] = b"new appimage bytes";

    fn asset_url(version: &str) -> String {
        format!("https://github.com/Zefth051/Shadowless/releases/download/linux-v{version}/Shadowless-{version}-linux-x86_64.AppImage")
    }

    fn listing(version: &str) -> Vec<u8> {
        json!([{
            "tag_name": format!("linux-v{version}"), "draft": false, "prerelease": false,
            "assets": [{
                "name": format!("Shadowless-{version}-linux-x86_64.AppImage"),
                "browser_download_url": asset_url(version),
                "digest": format!("sha256:{}", sha256_hex(&mut &CONTENT[..]).unwrap()),
                "size": CONTENT.len(),
            }],
        }]).to_string().into_bytes()
    }

    struct Fake(HashMap<String, Result<Vec<u8>, u16>>);
    impl Transport for Fake {
        fn get(&self, url: &str, _: usize, _: bool) -> Result<Response, FetchError> {
            let key = if url.starts_with("https://api.github.com/") { "list" } else { url };
            match self.0.get(key) {
                Some(Ok(body)) => Ok(Response { status: 200, body: body.clone(), next_page: false, redirect: None }),
                Some(Err(code)) => Ok(Response { status: *code, body: vec![], next_page: false, redirect: None }),
                None => Err(FetchError::Other("unexpected request".into())),
            }
        }
    }

    fn service(enabled: bool, curl: bool, appimage: Option<PathBuf>, routes: Vec<(&str, Result<Vec<u8>, u16>)>) -> UpdateService {
        let routes: HashMap<String, Result<Vec<u8>, u16>> = routes.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
        let routes = Arc::new(routes);
        UpdateService {
            enabled,
            appimage,
            scratch: std::env::temp_dir(),
            curl: Arc::new(move || curl),
            transport: Arc::new(move || Box::new(Fake((*routes).clone()))),
            state: Arc::new(Mutex::new(State::Idle)),
            curl_seen: AtomicBool::new(false),
        }
    }

    fn settle(s: &UpdateService) -> Value {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let status = s.status_json();
            if !matches!(status["state"].as_str(), Some("checking" | "downloading" | "verifying" | "installing")) {
                return status;
            }
            assert!(Instant::now() < deadline, "update task did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn development_builds_never_contact_the_network() {
        let s = service(false, true, None, vec![]);
        assert!(s.check().unwrap_err().contains("disabled in this build"));
        assert!(s.install("9.9.9").unwrap_err().contains("disabled in this build"));
        assert_eq!(s.status_json()["state"], "idle");
        assert_eq!(s.status_json()["enabled"], false);
    }

    #[test]
    fn missing_curl_is_an_actionable_error() {
        let s = service(true, false, None, vec![]);
        let error = s.check().unwrap_err();
        assert!(error.contains("curl") && error.contains("Install curl"), "{error}");
        assert_eq!(s.status_json()["curl"], false);
    }

    #[test]
    fn check_reports_up_to_date_available_and_failures() {
        let s = service(true, true, None, vec![("list", Ok(b"[]".to_vec()))]);
        s.check().unwrap();
        assert_eq!(settle(&s)["state"], "up_to_date");

        let s = service(true, true, None, vec![("list", Ok(listing("9.9.9")))]);
        s.check().unwrap();
        let status = settle(&s);
        assert_eq!((status["state"].as_str(), status["version"].as_str()), (Some("available"), Some("9.9.9")));
        assert_eq!(status["size"], CONTENT.len());

        let s = service(true, true, None, vec![("list", Err(429))]);
        s.check().unwrap();
        let status = settle(&s);
        assert_eq!(status["state"], "failed");
        assert!(status["message"].as_str().unwrap().contains("rate-limited"));
    }

    #[test]
    fn install_needs_the_appimage_and_the_confirmed_offered_version() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("Shadowless.AppImage");
        std::fs::write(&app, b"original").unwrap();
        let routes = || vec![("list", Ok(listing("9.9.9"))), (asset_url("9.9.9").leak() as &str, Ok(CONTENT.to_vec()))];

        let s = service(true, true, None, routes());
        s.check().unwrap();
        settle(&s);
        assert!(s.install("9.9.9").unwrap_err().contains("runs from its AppImage"));

        let s = service(true, true, Some(app.clone()), routes());
        assert!(s.install("9.9.9").unwrap_err().contains("Check for updates first"), "no check yet");
        s.check().unwrap();
        settle(&s);
        assert!(s.install("9.9.8").unwrap_err().contains("Check for updates first"), "unconfirmed version");
        assert_eq!(std::fs::read(&app).unwrap(), b"original");

        s.install("9.9.9").unwrap();
        let status = settle(&s);
        assert_eq!(status["state"], "installed", "{status}");
        assert!(status["message"].as_str().unwrap().contains("Restart Shadowless"));
        assert_eq!(std::fs::read(&app).unwrap(), CONTENT);
        // Until restart, no second check/install of the same release.
        assert!(s.check().unwrap_err().contains("Restart Shadowless"));
        assert!(s.install("9.9.9").unwrap_err().contains("Restart Shadowless"));
    }

    #[test]
    fn curl_is_probed_until_found_then_remembered() {
        let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let present = Arc::new(AtomicBool::new(false));
        let mut s = service(true, false, None, vec![]);
        let (p, q) = (probes.clone(), present.clone());
        s.curl = Arc::new(move || { p.fetch_add(1, Ordering::SeqCst); q.load(Ordering::SeqCst) });
        assert_eq!(s.status_json()["curl"], false);
        assert_eq!(s.status_json()["curl"], false);
        present.store(true, Ordering::SeqCst);
        assert_eq!(s.status_json()["curl"], true, "installed while running");
        assert_eq!(s.status_json()["curl"], true);
        assert_eq!(probes.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn a_failed_download_keeps_the_installed_appimage() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("Shadowless.AppImage");
        std::fs::write(&app, b"original").unwrap();
        let s = service(true, true, Some(app.clone()), vec![
            ("list", Ok(listing("9.9.9"))),
            (asset_url("9.9.9").leak(), Ok(b"tampered bytes!!!!".to_vec())),
        ]);
        s.check().unwrap();
        settle(&s);
        s.install("9.9.9").unwrap();
        let status = settle(&s);
        assert_eq!(status["state"], "failed");
        assert!(status["message"].as_str().unwrap().contains("preserved"), "{status}");
        assert_eq!(std::fs::read(&app).unwrap(), b"original");
    }
}
