//! Core wrapper around `shadowless-game-identity`: combines platform process/window adapters,
//! offline catalog with safe fallback, local Steam library titles, Sober/FNF profiles,
//! `(pid, start_time)` cache, recording latch + hysteresis, and manual overrides.

use shadowless_game_identity::catalog::OfflineCatalog;
use shadowless_game_identity::platform::ProcessFactProvider;
use shadowless_game_identity::profiles::{load_fnf_profiles, SoberAdapter};
use shadowless_game_identity::service::{DetectionService, ServiceConfig};
use shadowless_game_identity::steam::load_local_steam_titles;
use shadowless_game_identity::window::{default_active_window_adapter, ActiveWindowAdapter};
use shadowless_game_identity::{Confidence, GameIdentity, ManualOverride, Resolver};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

struct Inner {
    service: DetectionService,
    window: Box<dyn ActiveWindowAdapter + Send + Sync>,
    provider: Box<dyn ProcessFactProvider + Send + Sync>,
    started: Instant,
    /// Last recognised game kept across Alt+Tab while its PID (and `start_time`) remains alive.
    sticky: Option<(GameIdentity, Option<u64>)>,
}

/// Thread-safe game detection handle shared between Core IPC, clip filing, and presence.
#[derive(Clone)]
pub struct SharedGameDetector {
    inner: Arc<Mutex<Inner>>,
}

impl SharedGameDetector {
    /// Build a detector for the current OS using optional offline catalog and FNF profile paths.
    /// Missing or corrupt files never fail startup.
    pub fn new(catalog_candidates: &[&Path], fnf_profiles_path: Option<&Path>) -> Self {
        let mut resolver = Resolver::default();
        resolver.steam_titles = load_local_steam_titles();
        resolver.catalog = OfflineCatalog::load_with_fallback(catalog_candidates);
        match resolver.catalog.game_count() {
            0 => shadowless_diagnostics::notice!("Shadowless: no game catalog was found beside the program; most games will be filed as Desktop"),
            games => shadowless_diagnostics::notice!("Shadowless: game catalog loaded ({games} games)"),
        }
        resolver.fnf_profiles = load_fnf_profiles(fnf_profiles_path);
        resolver.sober = SoberAdapter::from_env();

        let service = DetectionService::new(resolver, ServiceConfig::default());
        let window = default_active_window_adapter();
        let provider: Box<dyn ProcessFactProvider + Send + Sync> = {
            #[cfg(windows)]
            {
                Box::new(shadowless_game_identity::platform::WindowsProcessProvider)
            }
            #[cfg(not(windows))]
            {
                Box::new(shadowless_game_identity::platform::LinuxProcProvider::default())
            }
        };

        Self {
            inner: Arc::new(Mutex::new(Inner {
                service,
                window,
                provider,
                started: Instant::now(),
                sticky: None,
            })),
        }
    }

    /// Build a detector with injected adapters (for unit tests).
    pub fn with_adapters(
        resolver: Resolver,
        window: Box<dyn ActiveWindowAdapter + Send + Sync>,
        provider: Box<dyn ProcessFactProvider + Send + Sync>,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                service: DetectionService::new(resolver, ServiceConfig::default()),
                window,
                provider,
                started: Instant::now(),
                sticky: None,
            })),
        }
    }

    /// Resolve the current capture/active `GameIdentity`.
    /// Keeps the last recognised game across Alt+Tab while its PID remains alive
    /// (verified against `start_time` when available to guard against PID reuse),
    /// switching immediately when another recognised game gains focus and clearing
    /// once the process exits.
    pub fn detect_identity(&self) -> GameIdentity {
        let Ok(mut guard) = self.inner.lock() else {
            return GameIdentity::desktop(None, None, false);
        };
        let now_ms = guard.started.elapsed().as_millis() as u64;
        let win = guard.window.active_window();
        let Inner {
            service,
            provider,
            sticky,
            ..
        } = &mut *guard;
        let ctx = service.tick(provider.as_ref(), win.as_ref(), &[], now_ms);
        let candidate = ctx.capture_identity;

        if !candidate.is_desktop() && candidate.confidence >= Confidence::Medium {
            let start_time = candidate
                .capture_context
                .pid
                .and_then(|pid| provider.read_process_facts(pid))
                .and_then(|facts| facts.start_time);
            *sticky = Some((candidate.clone(), start_time));
            return candidate;
        }

        if let Some((latched, expected_start)) = sticky.as_ref() {
            let still_same_process = latched.capture_context.pid.is_some_and(|pid| {
                if !provider.is_pid_alive(pid) {
                    return false;
                }
                match expected_start {
                    Some(st) => provider
                        .read_process_facts(pid)
                        .and_then(|f| f.start_time)
                        == Some(*st),
                    None => true,
                }
            });
            if still_same_process {
                let mut kept = latched.clone();
                kept.capture_context.active_window = false;
                return kept;
            }
            *sticky = None;
        }

        candidate
    }

    /// Convenience helper for per-game clip folder naming and presence.
    pub fn detect_display_name(&self) -> Option<String> {
        let id = self.detect_identity();
        if !id.is_desktop() && id.confidence >= Confidence::Medium {
            Some(id.display_name)
        } else {
            None
        }
    }

    pub fn set_recording(&self, recording: bool) {
        if let Ok(mut guard) = self.inner.lock() {
            if recording {
                guard.service.start_recording();
            } else {
                guard.service.stop_recording();
            }
        }
    }

    /// Add or replace a manual override rule and clear cached identities so it applies immediately.
    pub fn set_manual_override(&self, rule: ManualOverride) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.service.resolver.overrides.retain(|o| o.id != rule.id);
            guard.service.resolver.overrides.insert(0, rule);
            guard.service.cache = shadowless_game_identity::cache::IdentityCache::default();
            guard.sticky = None;
        }
    }

    pub fn clear_manual_overrides(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.service.resolver.overrides.clear();
            guard.service.cache = shadowless_game_identity::cache::IdentityCache::default();
            guard.sticky = None;
        }
    }
}

/// Resolve default offline catalog candidate paths beside the running executable or override path.
pub fn default_catalog_candidates(explicit: Option<&Path>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(p) = explicit {
        out.push(p.to_path_buf());
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push(dir.join("game-catalog.json"));
            out.push(dir.join("detectable.json"));
            if let Some(parent) = dir.parent() {
                out.push(parent.join("runtime").join("game-catalog.json"));
                out.push(parent.join("game-catalog.json"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use shadowless_game_identity::window::ActiveWindowInfo;
    use shadowless_game_identity::ProcessFacts;

    struct StaticWindow(ActiveWindowInfo);
    impl ActiveWindowAdapter for StaticWindow {
        fn adapter_name(&self) -> &'static str {
            "static-test"
        }
        fn active_window(&self) -> Option<ActiveWindowInfo> {
            Some(self.0.clone())
        }
    }

    struct StaticProvider(ProcessFacts);
    impl ProcessFactProvider for StaticProvider {
        fn read_process_facts(&self, pid: u32) -> Option<ProcessFacts> {
            (pid == self.0.pid).then(|| self.0.clone())
        }
        fn is_pid_alive(&self, pid: u32) -> bool {
            pid == self.0.pid
        }
    }

    #[test]
    fn manual_override_takes_effect_immediately_and_clears_cleanly() {
        let mut resolver = Resolver::default();
        resolver.steam_titles.insert(730, "Counter-Strike 2".into());
        let mut env = std::collections::BTreeMap::new();
        env.insert("SteamAppId".into(), "730".into());
        let facts = ProcessFacts {
            pid: 500,
            start_time: Some(42),
            exe_name: Some("cs2".into()),
            env,
            ..Default::default()
        };
        let win = ActiveWindowInfo {
            pid: Some(500),
            address: None,
            class: Some("cs2".into()),
            title: Some("Counter-Strike 2".into()),
        };
        let det = SharedGameDetector::with_adapters(
            resolver,
            Box::new(StaticWindow(win)),
            Box::new(StaticProvider(facts)),
        );
        assert_eq!(det.detect_display_name().as_deref(), Some("Counter-Strike 2"));

        det.set_manual_override(ManualOverride {
            match_steam_app_id: None,
            match_flatpak_id: None,
            match_exe_name: Some("cs2".into()),
            id: "manual:cs2-scrims".into(),
            display_name: "CS2 Scrims".into(),
            steam_app_id: Some(730),
        });
        assert_eq!(det.detect_display_name().as_deref(), Some("CS2 Scrims"));

        det.clear_manual_overrides();
        assert_eq!(det.detect_display_name().as_deref(), Some("Counter-Strike 2"));
    }

    /// The shipped catalog, a real Windows process per game and the real process reader. Only the focus is injected.
    #[cfg(windows)]
    #[test]
    fn windows_games_are_named_with_the_shipped_catalog() {
        use shadowless_game_identity::platform::WindowsProcessProvider;
        struct Running(std::process::Child, PathBuf);
        impl Drop for Running {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
                let _ = std::fs::remove_dir_all(&self.1);
            }
        }
        let catalog = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/GameCatalog.json");
        let ping = Path::new(&std::env::var_os("SystemRoot").unwrap()).join("System32/ping.exe");
        for (index, (exe, title, expected)) in [
            ("RocketLeague.exe", "Rocket League", Some("Rocket League")),
            ("VALORANT-Win64-Shipping.exe", "VALORANT", Some("VALORANT")),
            ("RobloxPlayerBeta.exe", "Roblox", Some("Roblox")),
            ("osu!.exe", "osu!", Some("osu!")),
            ("javaw.exe", "Minecraft 1.21", Some("Minecraft")),
            ("steamapps/common/Some Game/game.exe", "Some Game", Some("Some Game")),
            ("chrome.exe", "Chrome", None),
            ("shadowless-app.exe", "Shadowless", None),
        ]
        .into_iter()
        .enumerate()
        {
            let dir = std::env::temp_dir().join(format!("shadowless-detect-{}-{index}", std::process::id()));
            let path = dir.join(exe);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::copy(&ping, &path).unwrap();
            let child = std::process::Command::new(&path)
                .args(["-n", "30", "127.0.0.1"])
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let running = Running(child, dir);
            let mut resolver = Resolver::default();
            resolver.catalog = OfflineCatalog::load_with_fallback(&[&catalog]);
            let detector = SharedGameDetector::with_adapters(
                resolver,
                Box::new(StaticWindow(ActiveWindowInfo {
                    pid: Some(running.0.id()),
                    address: None,
                    class: None,
                    title: Some(title.into()),
                })),
                Box::new(WindowsProcessProvider),
            );
            assert_eq!(detector.detect_display_name().as_deref(), expected, "{exe}");
        }
    }

    struct DynamicEnv {
        active: Arc<Mutex<Option<ActiveWindowInfo>>>,
        procs: Arc<Mutex<std::collections::HashMap<u32, ProcessFacts>>>,
    }

    struct DynamicWindow(Arc<Mutex<Option<ActiveWindowInfo>>>);
    impl ActiveWindowAdapter for DynamicWindow {
        fn adapter_name(&self) -> &'static str {
            "dynamic-test"
        }
        fn active_window(&self) -> Option<ActiveWindowInfo> {
            self.0.lock().unwrap().clone()
        }
    }

    struct DynamicProvider(Arc<Mutex<std::collections::HashMap<u32, ProcessFacts>>>);
    impl ProcessFactProvider for DynamicProvider {
        fn read_process_facts(&self, pid: u32) -> Option<ProcessFacts> {
            self.0.lock().unwrap().get(&pid).cloned()
        }
        fn is_pid_alive(&self, pid: u32) -> bool {
            self.0.lock().unwrap().contains_key(&pid)
        }
    }

    #[test]
    fn sticky_game_survives_alt_tab_switches_to_new_game_and_clears_on_process_exit() {
        let mut resolver = Resolver::default();
        resolver.steam_titles.insert(730, "Counter-Strike 2".into());
        resolver.steam_titles.insert(1245620, "Elden Ring".into());
        resolver.catalog = OfflineCatalog::from_json_bytes(
            br#"{"games":[{"n":"Dolphin","e":["dolphin.exe"]}]}"#,
        )
        .unwrap();

        let env = DynamicEnv {
            active: Arc::new(Mutex::new(None)),
            procs: Arc::new(Mutex::new(std::collections::HashMap::new())),
        };
        let det = SharedGameDetector::with_adapters(
            resolver,
            Box::new(DynamicWindow(env.active.clone())),
            Box::new(DynamicProvider(env.procs.clone())),
        );

        // 1. KDE Dolphin alone must return None.
        let dolphin = ProcessFacts {
            pid: 100,
            start_time: Some(1),
            exe_name: Some("dolphin".into()),
            exe_path: Some("/usr/bin/dolphin".into()),
            window_class: Some("org.kde.dolphin".into()),
            ..Default::default()
        };
        env.procs.lock().unwrap().insert(100, dolphin);
        *env.active.lock().unwrap() = Some(ActiveWindowInfo {
            pid: Some(100),
            address: None,
            class: Some("org.kde.dolphin".into()),
            title: Some("Videos — Dolphin".into()),
        });
        assert_eq!(det.detect_display_name(), None);

        // 2. Focus Game A (CS2) -> detected.
        let mut cs2_env = std::collections::BTreeMap::new();
        cs2_env.insert("SteamAppId".into(), "730".into());
        env.procs.lock().unwrap().insert(
            200,
            ProcessFacts {
                pid: 200,
                start_time: Some(20),
                exe_name: Some("cs2".into()),
                env: cs2_env,
                ..Default::default()
            },
        );
        *env.active.lock().unwrap() = Some(ActiveWindowInfo {
            pid: Some(200),
            address: None,
            class: Some("cs2".into()),
            title: Some("Counter-Strike 2".into()),
        });
        assert_eq!(det.detect_display_name().as_deref(), Some("Counter-Strike 2"));

        // 3. Alt+Tab to KDE Dolphin while CS2 PID 200 is still alive -> stays CS2!
        *env.active.lock().unwrap() = Some(ActiveWindowInfo {
            pid: Some(100),
            address: None,
            class: Some("org.kde.dolphin".into()),
            title: Some("Videos — Dolphin".into()),
        });
        let kept = det.detect_identity();
        assert_eq!(kept.display_name, "Counter-Strike 2");
        assert!(!kept.capture_context.active_window);

        // 4. Focus Game B (Elden Ring) -> switches immediately.
        let mut er_env = std::collections::BTreeMap::new();
        er_env.insert("SteamAppId".into(), "1245620".into());
        env.procs.lock().unwrap().insert(
            300,
            ProcessFacts {
                pid: 300,
                start_time: Some(30),
                exe_name: Some("eldenring.exe".into()),
                env: er_env,
                ..Default::default()
            },
        );
        *env.active.lock().unwrap() = Some(ActiveWindowInfo {
            pid: Some(300),
            address: None,
            class: Some("steam_app_1245620".into()),
            title: Some("ELDEN RING".into()),
        });
        assert_eq!(det.detect_display_name().as_deref(), Some("Elden Ring"));

        // 5. Alt+Tab to Desktop (no focused window) while Elden Ring alive -> stays Elden Ring.
        *env.active.lock().unwrap() = None;
        assert_eq!(det.detect_display_name().as_deref(), Some("Elden Ring"));

        // 6. PID 300 reused by another process (different start_time) -> clears immediately!
        env.procs.lock().unwrap().insert(
            300,
            ProcessFacts {
                pid: 300,
                start_time: Some(999),
                exe_name: Some("discord".into()),
                ..Default::default()
            },
        );
        assert_eq!(det.detect_display_name(), None);

        // 7. Re-latch Game A, then kill its PID -> clears to None.
        *env.active.lock().unwrap() = Some(ActiveWindowInfo {
            pid: Some(200),
            address: None,
            class: Some("cs2".into()),
            title: Some("Counter-Strike 2".into()),
        });
        assert_eq!(det.detect_display_name().as_deref(), Some("Counter-Strike 2"));
        *env.active.lock().unwrap() = None;
        env.procs.lock().unwrap().remove(&200);
        assert_eq!(det.detect_display_name(), None);
    }
}
