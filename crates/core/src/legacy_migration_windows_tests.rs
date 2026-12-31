use super::translate as translate_text;
use crate::legacy_migration::{migrate, plan, Folders, Outcome, RECORD};
use crate::settings::Settings;
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn translate(value: &Value) -> Result<BTreeMap<String, String>, String> {
    translate_text(&value.to_string())
}

/// A synthetic 0.3 Windows config.json with the shape `Config.cs` serialises (indented, PascalCase, BOM-less).
fn config(clips: &std::path::Path) -> Value {
    json!({
        "Language": "es",
        "BufferSeconds": 120,
        "MaxReplaySizeMb": 0,
        "FrameRate": 120,
        "BitrateMbps": 40,
        "Hotkey": "Ctrl+Shift+F10",
        "ToggleReplayHotkey": "Ctrl+Shift+F9",
        "PauseRecordingHotkey": "Ctrl+Shift+F8",
        "OverlayHotkey": "Alt+Z",
        "StartReplayOnLaunch": true,
        "DiscordRichPresenceEnabled": false,
        "ShowRecordingIndicator": true,
        "RecordingIndicatorPosition": "top-left",
        "Codec": "hevc",
        "MonitorIndex": 1,
        "CaptureSource": "desktop",
        "CaptureSystemAudio": true,
        "SystemAudioVolume": 80,
        "SystemAudioMuted": false,
        "CaptureMicrophone": true,
        "MicrophoneVolume": 100,
        "MicrophoneMuted": true,
        "MicrophoneBoostDb": 6,
        "AudioBitrateKbps": 192,
        "ProcessAudioRoutes": [{ "Executable": "discord.exe", "Track": 2, "Enabled": true }],
        "OutputDirectory": clips.to_str().unwrap(),
        "OrganizeReplaysByGame": true,
        "AccentColor": "violet",
        "PlayerVolume": 70
    })
}

#[test]
fn config_json_translates_into_the_shared_0_3_keys() {
    let keys = translate(&config(std::path::Path::new("D:/Clips"))).unwrap();
    for (key, value) in [
        ("bufferSeconds", "120"),
        ("fps", "120"),
        ("bitrateMbps", "40"),
        ("codec", "hevc"),
        ("outputDirectory", "D:/Clips"),
        ("organizeByGame", "true"),
        ("discord/presence", "false"),
        ("startup/startReplayOnLaunch", "true"),
        ("audio/systemVolume", "80"),
        ("audio/microphoneMuted", "true"),
        ("audio/microphoneBoost", "6"),
        ("overlay/position", "top-left"),
        ("overlay/shortcuts", "Alt+Z,Ctrl+Shift+F10,Ctrl+Shift+F9,Ctrl+Shift+F8"),
        ("windows/monitorIndex", "1"),
    ] {
        assert_eq!(keys.get(key).map(String::as_str), Some(value), "{key}");
    }
    assert!(keys["windows/processAudioRoutes"].contains("discord.exe"));
    // 0.3 deserialises with default System.Text.Json options: names match case-sensitively, other casings are ignored.
    let lower = translate(&json!({ "framerate": 30 })).unwrap();
    assert_eq!(lower.get("fps"), None);
    assert!(translate(&json!([1, 2])).is_err());
}

#[test]
fn windows_plan_applies_compatible_values_and_preserves_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let clips = dir.path().join("Clips");
    std::fs::create_dir_all(&clips).unwrap();
    let legacy = translate(&config(&clips)).unwrap();
    let p = plan(&legacy, &Settings::default(), &Folders::default()).unwrap();
    let applied: Vec<&str> = p.apply.iter().map(|(k, _)| k.as_str()).collect();
    for key in ["replay_secs", "fps", "video_bitrate_kbps", "output_root", "game_folders", "presence", "replay_on_launch",
        "system_gain", "mic_mute", "mic_boost_db", "indicator_pos", "shortcut_capture", "shortcut_pause"] {
        assert!(applied.contains(&key), "{key} in {applied:?}");
    }
    // 0.3's Alt+Z overlay binding is preserved (new default is Alt+X); save matches the default.
    assert!(applied.contains(&"shortcut_overlay") && !applied.contains(&"shortcut_save"));
    for key in ["windows/language", "windows/monitorIndex", "windows/processAudioRoutes", "windows/playerVolume"] {
        assert!(p.deferred.contains_key(key), "{key} preserved");
    }
}

#[test]
fn windows_advanced_layout_migrates_with_sparse_tracks_and_disabled_routes() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("config.json");
    let settings = dir.path().join("core-settings");
    let text = json!({
        "AudioRoutingMode": "Advanced",
        "SeparateAudioTracks": true,
        "AdvancedMicrophoneTrack": 5,
        "CaptureMicrophone": true,
        "ProcessAudioRoutes": [
            { "Executable": " C:\\Apps\\Discord.EXE ", "Track": 4 },
            { "Executable": "discord", "Track": 3 },
            { "Executable": "browser.exe", "Track": 6, "Enabled": false }
        ]
    }).to_string();
    std::fs::write(&source, &text).unwrap();
    let read = || Settings::load(&settings).requested_audio(&contracts::AudioPlan::Mixed);
    assert!(matches!(migrate(&source, &settings, &Folders::default()), Outcome::Migrated(_)));
    let layout = read().windows_routing.expect("Windows layout");
    assert!(layout.advanced && layout.separate_game);
    assert_eq!(layout.microphone_track, 5);
    assert_eq!(layout.routes.iter().map(|route| (route.executable.as_str(), route.track, route.enabled))
        .collect::<Vec<_>>(), [("browser.exe", 6, false), ("discord.exe", 4, true)]);
    let record: Value = serde_json::from_str(&std::fs::read_to_string(dir.path().join(RECORD)).unwrap()).unwrap();
    assert_eq!(record["version"], 1);
    assert!(record["applied"].as_array().unwrap().contains(&json!("windows_audio_routing")));
    assert_eq!(std::fs::read_to_string(&source).unwrap(), text);
}

#[test]
fn existing_windows_migration_record_adopts_separate_game_mode_once() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("config.json");
    let settings = dir.path().join("core-settings");
    let completion = dir.path().join(RECORD);
    let text = r#"{"SeparateAudioTracks":true,"CaptureMicrophone":true}"#;
    std::fs::write(&source, text).unwrap();
    std::fs::write(&settings, "mic=off\n").unwrap();
    std::fs::write(completion, json!({
        "version": 1, "source": source, "applied": ["mic"], "kept": [], "skipped": [], "deferred": {},
        "supplement": {"applied": [], "kept": [], "source_read": true}
    }).to_string()).unwrap();
    assert_eq!(migrate(&source, &settings, &Folders::default()), Outcome::Migrated(1));
    let audio = Settings::load(&settings).requested_audio(&contracts::AudioPlan::Mixed);
    assert!(audio.windows_routing.unwrap().separate_game);
    assert_eq!(audio.mic_enabled, Some(false));
    assert_eq!(migrate(&source, &settings, &Folders::default()), Outcome::AlreadyDone);
    assert_eq!(std::fs::read_to_string(&source).unwrap(), text);
}

#[test]
fn explicit_windows_groups_win_over_legacy_routing() {
    let legacy = translate(&json!({"AudioRoutingMode": "advanced", "AdvancedMicrophoneTrack": 6})).unwrap();
    let mut settings = Settings::default();
    settings.set("audio_groups", "pc,PC,pc,ec,system").unwrap();
    let p = plan(&legacy, &settings, &Folders::default()).unwrap();
    assert!(p.kept.iter().any(|key| key == "windows_audio_routing"));
    assert!(!p.apply.iter().any(|(key, _)| key == "windows_audio_routing"));
}

#[test]
fn oversized_windows_routes_request_review_and_keep_the_source_routes() {
    let routes: Vec<_> = (0..64)
        .map(|n| json!({"Executable": format!("application-{n}.exe"), "Track": 2}))
        .collect();
    let legacy = translate(&json!({"AudioRoutingMode": "advanced", "ProcessAudioRoutes": routes})).unwrap();
    let mut settings = Settings::default();
    let p = plan(&legacy, &settings, &Folders::default()).unwrap();
    assert_eq!(p.deferred["windows/processAudioRoutes"].0, legacy["windows/processAudioRoutes"]);
    for (key, value) in p.apply {
        settings.set(&key, &value).unwrap();
    }
    assert!(settings.requested_audio(&contracts::AudioPlan::Mixed).windows_routing.unwrap().review_required);
}

#[test]
fn missing_previous_windows_file_preserves_deferred_routes_and_requests_review() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("config.json");
    let settings = dir.path().join("core-settings");
    let completion = dir.path().join(RECORD);
    let recorded_routes = json!({"value": "[{\"Executable\":\"Discord.exe\",\"Track\":2}]", "reason": "preserved"});
    std::fs::write(&completion, json!({
        "version": 1, "source": source, "applied": [], "kept": [], "skipped": [],
        "deferred": { "windows/processAudioRoutes": recorded_routes },
        "supplement": {"applied": [], "kept": [], "source_read": true}
    }).to_string()).unwrap();
    assert_eq!(migrate(&source, &settings, &Folders::default()), Outcome::Migrated(1));
    let audio = Settings::load(&settings).requested_audio(&contracts::AudioPlan::Mixed);
    assert!(audio.windows_routing.unwrap().review_required);
    let record: Value = serde_json::from_str(&std::fs::read_to_string(completion).unwrap()).unwrap();
    assert_eq!(record["deferred"]["windows/processAudioRoutes"], recorded_routes);
    assert_eq!(migrate(&source, &settings, &Folders::default()), Outcome::AlreadyDone);
}

#[test]
fn windows_supplement_uses_the_intact_backup_when_the_recorded_file_is_damaged() {
    let dir = tempfile::tempdir().unwrap();
    let primary = dir.path().join("config.json");
    let backup = dir.path().join("config.json.bak");
    let settings = dir.path().join("core-settings");
    let completion = dir.path().join(RECORD);
    let old_record = json!({
        "version": 1, "source": primary, "applied": [], "kept": [], "skipped": [],
        "deferred": { "windows/processAudioRoutes": { "value": "[]", "reason": "preserved" } }
    }).to_string();
    let run = || crate::legacy_migration::migrate_candidates(
        [primary.as_path(), backup.as_path()], &settings, &Folders::default());
    std::fs::write(&completion, &old_record).unwrap();
    // Damaged and no intact copy: fail, write nothing, retry next start.
    std::fs::write(&primary, "{ damaged").unwrap();
    assert!(matches!(run(), Outcome::Failed(_)));
    assert_eq!(std::fs::read_to_string(&completion).unwrap(), old_record);
    assert!(!settings.exists());
    // An intact backup appears: it is used, the record stays version 1 and keeps naming the primary.
    let good = r#"{"SeparateAudioTracks":true}"#;
    std::fs::write(&backup, good).unwrap();
    assert!(matches!(run(), Outcome::Migrated(_)));
    let body: Value = serde_json::from_slice(&std::fs::read(&completion).unwrap()).unwrap();
    assert_eq!(body["version"], 1);
    assert_eq!(body["source"], json!(primary));
    assert_eq!(body["windows_audio_supplement"]["source_read"], true);
    assert!(Settings::load(&settings).audio.windows_routing.unwrap().separate_game);
    assert_eq!(std::fs::read_to_string(&primary).unwrap(), "{ damaged");
    assert_eq!(std::fs::read_to_string(&backup).unwrap(), good);
    assert_eq!(run(), Outcome::AlreadyDone);
}

#[test]
fn explicit_default_audio_devices_survive_windows_migration() {
    let legacy = translate(&json!({
        "MicrophoneDeviceId": "old-mic",
        "SystemAudioDeviceId": "old-speakers",
    })).unwrap();
    assert_eq!(legacy["audio/input"], "old-mic");
    assert_eq!(legacy["audio/output"], "old-speakers");
    let mut settings = Settings::default();
    settings.set("input_device", "default").unwrap();
    settings.set("output_device", "default").unwrap();
    let p = plan(&legacy, &settings, &Folders::default()).unwrap();
    assert_eq!(p.kept, ["output_device", "input_device"]);
    assert!(p.apply.is_empty());
}

#[test]
fn windows_migration_is_atomic_idempotent_and_never_touches_config_json() {
    let dir = tempfile::tempdir().unwrap();
    let roaming = dir.path().join("Roaming/Shadowless");
    std::fs::create_dir_all(&roaming).unwrap();
    let clips = dir.path().join("Clips");
    std::fs::create_dir_all(&clips).unwrap();
    let legacy = roaming.join("config.json");
    // 0.3 writes UTF-8 with a BOM on some systems; both forms are read.
    let text = format!("\u{feff}{}", serde_json::to_string_pretty(&config(&clips)).unwrap());
    std::fs::write(&legacy, &text).unwrap();
    let settings = roaming.join("core-settings");
    let profile = Settings::lock_profile(&settings).unwrap();
    let first = migrate(&legacy, &profile.path, &Folders::default());
    assert!(matches!(first, Outcome::Migrated(n) if n > 5), "{first:?}");
    let saved = Settings::load(&settings);
    assert_eq!(saved.fps, Some(120));
    assert!(roaming.join(RECORD).is_file());
    assert_eq!(std::fs::read_to_string(&legacy).unwrap(), text, "config.json is only read");
    assert_eq!(migrate(&legacy, &profile.path, &Folders::default()), Outcome::AlreadyDone);
    assert_eq!(Settings::load(&settings), saved);

    // A damaged config.json fails without writing anything.
    let broken = dir.path().join("broken/config.json");
    std::fs::create_dir_all(broken.parent().unwrap()).unwrap();
    std::fs::write(&broken, "{ not json").unwrap();
    let target = broken.with_file_name("core-settings");
    assert!(matches!(migrate(&broken, &target, &Folders::default()), Outcome::Failed(_)));
    assert!(!target.exists() && !broken.with_file_name(RECORD).exists());
}

#[test]
fn damaged_windows_primary_uses_the_intact_backup() {
    check_windows_primary("{ truncated", false);
}

#[test]
fn malformed_windows_overlay_uses_the_intact_backup() {
    check_windows_primary(r#"{"CaptureOverlays":[42]}"#, false);
}

#[test]
fn mistyped_unmapped_windows_property_uses_the_intact_backup() {
    check_windows_primary(r#"{"ReplayEnabled":"true"}"#, false);
    check_windows_primary(r#"{"ReplayEnabled":"true","ReplayEnabled":true}"#, false);
}

/// 0.3 loads config.json with `JsonSerializer.Deserialize<Config>(json)` and default options, which match property
/// names case-sensitively: a differently cased key is an unknown property that 0.3 ignores, so it neither imports a
/// value nor rejects the file (legacy writes exact PascalCase; only hand-edited files differ).
#[test]
fn differently_cased_windows_keys_are_ignored_like_0_3() {
    check_windows_primary(r#"{"FrameRate":60,"rEPLAYeNABLED":"true","framerate":"fast","CaptureOverlays":[{"width":"wide"}]}"#, true);
}

#[test]
fn valid_windows_primary_wins_over_the_backup() {
    check_windows_primary(
        r#"{"FrameRate":60,"OutputDirectory":null,"CaptureOverlays":[null,{"Width":0.25,"FilePath":null}],"ProcessAudioRoutes":[{"Executable":null,"Track":2}],"Unknown":true}"#,
        true,
    );
}

fn check_windows_primary(primary_text: &str, primary_valid: bool) {
    let dir = tempfile::tempdir().unwrap();
    let clips = dir.path().join("Clips");
    std::fs::create_dir(&clips).unwrap();
    let primary = dir.path().join("config.json");
    let backup = dir.path().join("config.json.bak");
    std::fs::write(&primary, primary_text).unwrap();
    std::fs::write(&backup, config(&clips).to_string()).unwrap();
    let layout = crate::paths::Layout {
        profile: crate::paths::Profile::Production,
        settings: dir.path().join("core-settings"),
        config_dir: dir.path().to_owned(),
        state_dir: dir.path().to_owned(),
        cache_dir: dir.path().to_owned(),
        legacy_configs: vec![primary.clone(), backup.clone()],
    };
    let result = crate::legacy_migration::migrate_candidates(
        layout.legacy_configs.iter().map(std::path::PathBuf::as_path), &layout.settings, &Folders::default(),
    );
    assert!(matches!(result, Outcome::Migrated(_)), "{result:?}");
    assert_eq!(Settings::load(&layout.settings).fps, Some(if primary_valid { 60 } else { 120 }), "{primary_text}");
    assert_eq!(std::fs::read_to_string(&primary).unwrap(), primary_text);
    let record: Value = serde_json::from_slice(&std::fs::read(dir.path().join(RECORD)).unwrap()).unwrap();
    if primary_valid {
        assert_eq!(record["source"], primary.to_str().unwrap());
        assert_eq!(record["source_failures"], json!([]));
    } else {
        assert_eq!(record["source"], backup.to_str().unwrap());
        assert_eq!(record["source_failures"][0]["source"], primary.to_str().unwrap());
    }
}

#[test]
fn windows_json_rejects_incompatible_property_types() {
    assert!(translate(&json!({ "CaptureMicrophone": 1 })).is_err());
    assert!(translate(&json!({ "FrameRate": "60" })).is_err());
    assert!(translate(&json!({ "OutputDirectory": ["Clips"] })).is_err());
    assert!(translate(&json!({ "Hotkey": 15 })).is_err());
    assert!(translate(&json!({ "CaptureMode": false })).is_err());
    assert!(translate(&json!({ "AdvancedMicrophoneTrack": null })).is_err());
    assert!(translate(&json!({ "CaptureOverlays": [{ "Width": "0.25" }] })).is_err());
    assert!(translate(&json!({ "ProcessAudioRoutes": [false] })).is_err());
    assert!(translate(&json!({ "ProcessAudioRoutes": [{ "Enabled": null }] })).is_err());
}

#[test]
fn windows_settings_override_refuses_confirmed_legacy_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let primary = dir.path().join("config.json");
    let backup = dir.path().join("backup/config.json.bak");
    std::fs::create_dir(backup.parent().unwrap()).unwrap();
    for legacy in [&primary, &backup] {
        std::fs::write(legacy, "{}").unwrap();
    }
    let candidates = [primary.clone(), backup.clone()];
    for legacy in [&primary, &backup] {
        let error = Settings::lock_profile_refusing_legacy(legacy, &candidates).err().expect("legacy alias must be refused");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(std::fs::read_to_string(legacy).unwrap(), "{}");
    }

    // A directory at a candidate path cannot be opened as a regular legacy file.
    let invalid = dir.path().join("not-a-file");
    std::fs::create_dir(&invalid).unwrap();
    let own = tempfile::tempdir().unwrap();
    let settings = own.path().join("core-settings");
    std::fs::write(&settings, "fps=60").unwrap();
    Settings::lock_profile_refusing_legacy(&settings, &[invalid, primary, backup]).unwrap();
}

#[test]
fn interrupted_windows_run_converges_and_broken_candidates_write_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let clips = dir.path().join("Clips");
    std::fs::create_dir(&clips).unwrap();
    let legacy = dir.path().join("config.json");
    let text = config(&clips).to_string();
    std::fs::write(&legacy, &text).unwrap();
    let settings = dir.path().join("core-settings");
    // Crash after the settings were committed but before the completion record: the next start converges.
    assert!(matches!(migrate(&legacy, &settings, &Folders::default()), Outcome::Migrated(_)));
    let first = std::fs::read(&settings).unwrap();
    std::fs::remove_file(dir.path().join(RECORD)).unwrap();
    assert_eq!(migrate(&legacy, &settings, &Folders::default()), Outcome::Migrated(0));
    assert_eq!(std::fs::read(&settings).unwrap(), first);
    assert!(dir.path().join(RECORD).is_file());
    assert_eq!(std::fs::read_to_string(&legacy).unwrap(), text, "0.3 can still be reinstalled with its config");

    // Primary and backup both damaged: nothing is written, so the next start retries.
    let broken = dir.path().join("broken");
    std::fs::create_dir(&broken).unwrap();
    let (primary, backup) = (broken.join("config.json"), broken.join("config.json.bak"));
    std::fs::write(&primary, "{ truncated").unwrap();
    std::fs::write(&backup, r#"{"FrameRate":"60"}"#).unwrap();
    let target = broken.join("core-settings");
    let result = crate::legacy_migration::migrate_candidates([primary.as_path(), backup.as_path()].into_iter(), &target, &Folders::default());
    assert!(matches!(result, Outcome::Failed(_)), "{result:?}");
    assert!(!target.exists() && !broken.join(RECORD).exists());
    assert_eq!(std::fs::read_to_string(&primary).unwrap(), "{ truncated");
}

#[test]
fn a_kept_0_3_run_entry_migrates_as_launch_at_login() {
    let legacy = translate(&json!({ "FrameRate": 60 })).unwrap();
    let with_entry = Folders { autostart_entry: true, ..Folders::default() };
    let p = plan(&legacy, &Settings::default(), &with_entry).unwrap();
    assert!(p.apply.iter().any(|(k, v)| k == "autostart" && v == "on"));
    // No Run entry: 0.4's default (off) already matches; nothing is stored.
    let p = plan(&legacy, &Settings::default(), &Folders::default()).unwrap();
    assert!(!p.apply.iter().any(|(k, _)| k == "autostart"));
    // A 0.4 choice is never replaced.
    let mut current = Settings::default();
    current.set("autostart", "off").unwrap();
    let p = plan(&legacy, &current, &with_entry).unwrap();
    assert!(!p.apply.iter().any(|(k, _)| k == "autostart"));
}
