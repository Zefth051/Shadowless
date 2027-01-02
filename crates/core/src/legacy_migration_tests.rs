use super::*;

/// Written by Qt 6.12 `QSettings(…, IniFormat)` from a synthetic program (no real user data); `@CLIPS@` is replaced.
const QT_FIXTURE: &str = include_str!("legacy_migration_fixture.conf");

fn fixture(clips: &Path) -> String {
    QT_FIXTURE.replace("@CLIPS@", &clips.to_string_lossy().replace('\\', "\\\\"))
}

struct Env {
    dir: tempfile::TempDir,
    legacy: PathBuf,
    settings: PathBuf,
    clips: PathBuf,
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let clips = dir.path().join("Old clips ä");
    std::fs::create_dir(&clips).unwrap();
    let legacy = dir.path().join("Shadowless.conf");
    std::fs::write(&legacy, fixture(&clips)).unwrap();
    let new = dir.path().join("shadowless");
    std::fs::create_dir(&new).unwrap();
    Env { settings: new.join("settings"), legacy, clips, dir }
}

fn folders(env: &Env) -> Folders {
    Folders { videos: Some(env.dir.path().join("Videos")), default_clips: Some(env.dir.path().join("Videos/Shadowless")), autostart_entry: false }
}

#[test]
fn linux_and_windows_capture_overlay_preferences_keep_geometry_and_visibility() {
    let env = env();
    let path = env.dir.path().join("Mäsk logo.gif");
    let layer = json!({"id": "badge", "path": path, "enabled": false, "x": 0.2, "y": 0.3,
        "width": 0.4, "height": 0.2, "opacity": 65 });
    let scene = json!({"version": 1, "enabled": true, "layers": [layer]});
    let qt_payload: String = scene.to_string().bytes().map(char::from).collect();
    let linux = BTreeMap::from([("overlays/scene".into(), format!("@ByteArray({qt_payload})"))]);
    let windows = windows::translate(&json!({
        "CaptureOverlaysEnabled": true, "CaptureOverlays": [{
            "Id": "badge", "FilePath": path, "Enabled": false, "X": 0.2, "Y": 0.3,
            "Width": 0.4, "Height": 0.2, "Opacity": 65
        }]
    }).to_string()).unwrap();
    for legacy in [linux, windows] {
        let mut current = Settings::default();
        let changes = plan(&legacy, &current, &folders(&env)).unwrap();
        let (_, value) = changes.apply.iter().find(|(key, _)| key == "capture_overlays").unwrap();
        current.set("capture_overlays", value).unwrap();
        assert_eq!(serde_json::to_value(&current.capture_overlays).unwrap(), scene);
        assert!(plan(&legacy, &current, &folders(&env)).unwrap().kept.contains(&"capture_overlays".into()));
    }
}

#[test]
fn decodes_qt_variant_maps_lists_and_escapes() {
    let map = parse_ini(&fixture(Path::new("/x"))).unwrap();
    assert_eq!(map["overlay/shortcuts"], "Alt+Z, Ctrl+Shift+S, Alt+F10, Alt+F9");
    assert_eq!(map["audio/input"], "alsa_input.usb-Mic_ä-00.mono-fallback");
    assert!(map["overlays/scene"].starts_with("@ByteArray({\"items\""));
    let Some(Variant::Map(included)) = variant(&map["audio/applicationIncluded"]) else { panic!("map") };
    assert_eq!(included.get("Celeste, The Game"), Some(&Variant::Bool(true)));
    assert_eq!(included.get("Spotify"), Some(&Variant::Bool(false)));
    let Some(Variant::Map(tracks)) = variant(&map["audio/applicationTracks"]) else { panic!("map") };
    assert_eq!(tracks.get("Discord"), Some(&Variant::Int(3)));
    assert_eq!(variant("@Variant(\\0\\0\\0\\b\\0\\0\\0\\x2)"), None, "truncated streams are rejected");
}

#[test]
fn fresh_upgrade_takes_every_compatible_value_and_defers_the_rest() {
    let env = env();
    assert_eq!(migrate(&env.legacy, &env.settings, &folders(&env)), Outcome::Migrated(34));
    let s = Settings::load(&env.settings);
    let line = s.line();
    for field in ["codec=hevc", "fps=144", "replay_secs=120", "mic=on", "game_folders=on", "indicator=on", "indicator_pos=bottom-left",
        "icon=rose", "input_layout=qwerty", "input_sidecar=on", "input_corner=top-right", "input_scale=150", "input_opacity=70",
        "autostart=off", "presence=off"] {
        assert!(line.contains(field), "{field} in {line}");
    }
    assert_eq!(s.container.as_deref(), Some("mkv"));
    assert_eq!(s.video_bitrate_kbps, Some(40_000));
    assert_eq!(s.capture_source.as_deref(), Some("monitor:DP-1"));
    assert_eq!(s.replay_on_launch, Some(true));
    assert_eq!(s.output_root.as_deref(), Some(env.clips.as_path()), "clips stay where they are");
    assert_eq!(s.output_device.as_deref(), Some("alsa_output.pci-0000_00_1f.3.analog-stereo.monitor"));
    assert_eq!(s.input_device.as_deref(), Some("alsa_input.usb-Mic_ä-00.mono-fallback"));
    assert_eq!(s.audio.codec.as_deref(), Some("opus"));
    assert_eq!(s.audio.bitrate_kbps, Some(160));
    let l = s.audio.levels.clone();
    assert_eq!((l.system_gain, l.mic_gain, l.mic_boost_db, l.game_gain, l.music_gain), (Some(80), Some(65), Some(6), Some(90), Some(40)));
    assert_eq!((l.mic_mute, l.music_mute, l.system_mute, l.game_mute), (Some(true), Some(true), None, None));
    assert_eq!(s.shortcuts[1].as_deref(), Some("Ctrl+Shift+S"));
    assert_eq!(s.shortcuts[0].as_deref(), Some("Alt+Z"), "legacy Alt+Z is preserved over new Alt+X default");
    assert!(s.shortcuts[2].is_none(), "unchanged shortcuts stay default");
    assert!(s.audio.has_choices());
    assert!(line.contains("audio_app_choices="), "{line}");

    let record: Value = serde_json::from_slice(&std::fs::read(env.settings.with_file_name(RECORD)).unwrap()).unwrap();
    for key in ["compression/idle", "overlays/scene", "continuousRecording", "audio/applicationTracks"] {
        assert!(record["deferred"][key]["value"].is_string(), "{key} preserved");
    }
    // 0.3 dynamic application audio (on in the fixture) is 0.4's automatic routing: nothing to store or defer.
    assert_eq!(record["deferred"]["audio/dynamicApplicationMode"]["value"], "true");
    assert!(!line.contains("audio_routing="), "{line}");
    assert_eq!(record["skipped"], serde_json::json!([]), "every compatible value was usable");
    assert_eq!(record["kept"], serde_json::json!([]));
    assert!(record["deferred"]["overlays/scene"]["value"].as_str().unwrap().contains("hi, there"));
    assert_eq!(std::fs::read_to_string(&env.legacy).unwrap(), fixture(&env.clips), "0.3 file untouched");
}

#[test]
fn explicit_new_settings_win_and_a_second_run_reads_nothing() {
    let env = env();
    let mut mine = Settings::default();
    for (k, v) in [("codec", "av1"), ("system_gain", "50"), ("input_layout", "none"), ("shortcut_save", "Ctrl%2BF1")] {
        mine.set(k, v).unwrap();
    }
    mine.save(&env.settings).unwrap();
    assert!(matches!(migrate(&env.legacy, &env.settings, &folders(&env)), Outcome::Migrated(_)));
    let s = Settings::load(&env.settings);
    assert_eq!(s.codec.as_deref(), Some("av1"));
    assert_eq!(s.audio.levels.system_gain, Some(50));
    assert_eq!(s.look.get("input_layout").map(String::as_str), Some("none"));
    assert!(!s.look.contains_key("input_sidecar"), "no sidecar without the migrated layout");
    assert_eq!(s.shortcuts[1].as_deref(), Some("Ctrl+F1"));
    // Done once: even a changed 0.3 file is not read again.
    let after = std::fs::read(&env.settings).unwrap();
    std::fs::write(&env.legacy, "[General]\ncodec=h264\n").unwrap();
    assert_eq!(migrate(&env.legacy, &env.settings, &folders(&env)), Outcome::AlreadyDone);
    assert_eq!(std::fs::read(&env.settings).unwrap(), after);
}

#[test]
fn an_interrupted_run_converges_to_the_same_result() {
    let env = env();
    let profile = Settings::lock_profile(&env.settings).unwrap();
    let run = || migrate_candidates([env.legacy.as_path()], &profile.path, &folders(&env));
    // Simulate a crash after the settings were committed but before the record was written.
    assert!(matches!(run(), Outcome::Migrated(_)));
    let first = std::fs::read(&env.settings).unwrap();
    std::fs::remove_file(env.settings.with_file_name(RECORD)).unwrap();
    assert_eq!(run(), Outcome::Migrated(0));
    assert_eq!(std::fs::read(&env.settings).unwrap(), first);
    assert!(env.settings.with_file_name(RECORD).exists());
}

#[test]
fn fresh_installs_and_failures_write_nothing() {
    let env = env();
    let missing = env.dir.path().join("none.conf");
    assert_eq!(migrate(&missing, &env.settings, &folders(&env)), Outcome::NoLegacy);
    assert!(!env.settings.exists() && !env.settings.with_file_name(RECORD).exists());

    // Unreadable current settings: refuse rather than replace them.
    std::fs::create_dir(&env.settings).unwrap();
    assert!(matches!(migrate(&env.legacy, &env.settings, &folders(&env)), Outcome::Failed(_)));
    assert!(!env.settings.with_file_name(RECORD).exists(), "retried on the next start");
    std::fs::remove_dir(&env.settings).unwrap();

    // A directory instead of the 0.3 file, or an oversized one.
    assert!(matches!(migrate(env.dir.path(), &env.settings, &folders(&env)), Outcome::Failed(_)));
    let big = env.dir.path().join("big.conf");
    std::fs::write(&big, vec![b'a'; (MAX_BYTES + 10) as usize]).unwrap();
    assert!(matches!(migrate(&big, &env.settings, &folders(&env)), Outcome::Failed(_)));
    assert!(!env.settings.exists());
}

#[test]
fn default_clip_folder_continuity_without_an_explicit_folder() {
    let env = env();
    let videos = env.dir.path().join("Videos");
    std::fs::create_dir_all(videos.join("Captail")).unwrap();
    let without = |text: &str| text.lines().filter(|l| !l.starts_with("outputDirectory=")).collect::<Vec<_>>().join("\n");
    let legacy = parse_ini(&(without(&fixture(&env.clips)) + "\n")).unwrap();
    // 0.3 fell back to ~/Videos/Captail when ~/Videos/Shadowless did not exist: keep using it.
    let p = plan(&legacy, &Settings::default(), &folders(&env)).unwrap();
    assert!(p.apply.iter().any(|(k, v)| k == "output_root" && *v == escape(&videos.join("Captail").to_string_lossy())));
    // With ~/Videos/Shadowless present (0.4's default too) nothing needs to be stored.
    std::fs::create_dir_all(videos.join("Shadowless")).unwrap();
    let p = plan(&legacy, &Settings::default(), &folders(&env)).unwrap();
    assert!(!p.apply.iter().any(|(k, _)| k == "output_root"));
    // A missing explicit folder stays selected so it can be used when it returns.
    let mut gone = legacy.clone();
    gone.insert("outputDirectory".into(), env.dir.path().join("disconnected").to_string_lossy().into_owned());
    let p = plan(&gone, &Settings::default(), &folders(&env)).unwrap();
    assert!(p.apply.iter().any(|(key, _)| key == "output_root"));
}

#[test]
fn invalid_old_values_are_reported_not_forced() {
    let mut legacy = parse_ini(&fixture(Path::new("/nonexistent"))).unwrap();
    legacy.insert("fps".into(), "10".into());
    legacy.insert("appearance/accent".into(), "plaid".into());
    legacy.insert("inputOverlay/layout".into(), "made-up".into());
    let p = plan(&legacy, &Settings::default(), &Folders::default()).unwrap();
    for key in ["fps", "appearance/accent", "inputOverlay/layout"] {
        assert!(p.skipped.iter().any(|(k, _)| k == key), "{key}");
    }
    assert!(!p.apply.iter().any(|(k, _)| k == "input_sidecar"), "sidecar never without a valid layout");
}

#[test]
fn launch_at_login_carries_over_only_while_its_entry_exists() {
    let mut legacy = BTreeMap::new();
    legacy.insert("startup/launchAtLogin".to_owned(), "true".to_owned());
    let with_entry = Folders { autostart_entry: true, ..Folders::default() };
    let p = plan(&legacy, &Settings::default(), &with_entry).unwrap();
    assert!(p.apply.contains(&("autostart".into(), "on".into())));
    // The user removed the login item since: 0.4 does not claim it is on (and never creates it).
    let p = plan(&legacy, &Settings::default(), &Folders::default()).unwrap();
    assert!(!p.apply.iter().any(|(k, _)| k == "autostart"));
    assert!(!p.skipped.iter().any(|(k, _)| k == "startup/launchAtLogin"), "nothing to report: it is simply off");
    // Off stays off; a choice made in 0.4 always wins.
    legacy.insert("startup/launchAtLogin".to_owned(), "false".to_owned());
    assert!(plan(&legacy, &Settings::default(), &with_entry).unwrap().apply.contains(&("autostart".into(), "off".into())));
    let mut chosen = Settings::default();
    chosen.autostart = Some(false);
    legacy.insert("startup/launchAtLogin".to_owned(), "true".to_owned());
    assert!(!plan(&legacy, &chosen, &with_entry).unwrap().apply.iter().any(|(k, _)| k == "autostart"));
}

#[cfg(unix)]
#[test]
fn migration_rejects_the_source_aliased_through_a_directory() {
    let env = env();
    let dir_alias = env.dir.path().join("alias");
    std::os::unix::fs::symlink(env.dir.path(), &dir_alias).unwrap();
    let destination = dir_alias.join("Shadowless.conf");
    let before = std::fs::read(&env.legacy).unwrap();
    assert!(matches!(migrate(&env.legacy, &destination, &folders(&env)), Outcome::Failed(_)));
    assert_eq!(std::fs::read(&env.legacy).unwrap(), before);
    assert!(!destination.with_file_name(RECORD).exists());
    let profile = Settings::lock_profile(&destination).unwrap();
    assert_eq!(profile.ensure_distinct_legacy_source(&env.legacy).unwrap_err().kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn damaged_ini_does_not_write_settings_or_completion() {
    let env = env();
    for broken in ["[General]\n", "[General]\nvideoCodec=hevc\ntruncated\n", "[General]\nvideoCodec=\"hevc"] {
        std::fs::write(&env.legacy, broken).unwrap();
        assert!(matches!(migrate(&env.legacy, &env.settings, &folders(&env)), Outcome::Failed(_)), "{broken:?}");
        assert!(!env.settings.exists());
        assert!(!env.settings.with_file_name(RECORD).exists());
    }
}

#[test]
fn damaged_core_settings_are_preserved() {
    let env = env();
    let broken = b"codec=av1 broken";
    std::fs::write(&env.settings, broken).unwrap();
    assert!(matches!(migrate(&env.legacy, &env.settings, &folders(&env)), Outcome::Failed(_)));
    assert_eq!(std::fs::read(&env.settings).unwrap(), broken);
    assert!(!env.settings.with_file_name(RECORD).exists());
}

#[test]
fn an_empty_migration_marker_does_not_count_as_completion() {
    let env = env();
    std::fs::write(env.settings.with_file_name(RECORD), b"").unwrap();
    assert!(matches!(migrate(&env.legacy, &env.settings, &folders(&env)), Outcome::Failed(_)));
    assert!(!env.settings.exists());
}

#[test]
fn migration_retains_a_disconnected_custom_clips_folder() {
    let env = env();
    std::fs::remove_dir(&env.clips).unwrap();
    assert!(matches!(migrate(&env.legacy, &env.settings, &folders(&env)), Outcome::Migrated(_)));
    assert_eq!(Settings::load(&env.settings).output_root.as_deref(), Some(env.clips.as_path()));
    assert!(!env.clips.exists());
}

#[cfg(unix)]
#[test]
fn migration_preserves_clips_through_a_symlinked_leaf() {
    let env = env();
    let linked = env.dir.path().join("linked-clips");
    std::os::unix::fs::symlink(&env.clips, &linked).unwrap();
    std::fs::write(&env.legacy, fixture(&linked)).unwrap();
    let clip = env.clips.join("original.mp4");
    std::fs::write(&clip, b"synthetic clip").unwrap();
    assert!(matches!(migrate(&env.legacy, &env.settings, &folders(&env)), Outcome::Migrated(_)));
    assert_eq!(Settings::load(&env.settings).output_root.as_deref(), Some(env.clips.as_path()));
    assert_eq!(std::fs::read(clip).unwrap(), b"synthetic clip");
}

/// Owner RC9 report: 0.3's dynamic application audio must not turn into one mixed PC track. "On" (the 0.3 default) is
/// 0.4's automatic per-application routing; an explicit "off" keeps 0.3's device-only capture.
#[test]
fn dynamic_application_audio_choice_carries_over() {
    let mut base = parse_ini(&fixture(Path::new("/nonexistent"))).unwrap();
    assert_eq!(base.insert("audio/applicationMode".into(), "false".into()).as_deref(), Some("true"));
    let mode = |value: Option<&str>| {
        let mut legacy = base.clone();
        match value {
            Some(v) => { legacy.insert("audio/dynamicApplicationMode".into(), v.into()); }
            None => { legacy.remove("audio/dynamicApplicationMode"); }
        }
        audio_modes::convert(&Settings::default(), audio_modes::ProfileKind::Linux, Some(&legacy), false).mode
    };
    assert_eq!(mode(Some("true")), contracts::AudioMode::Individual);
    assert_eq!(mode(None), contracts::AudioMode::Individual, "0.3 default was on");
    assert_eq!(mode(Some("false")), contracts::AudioMode::Dual);
    base.insert("audio/applicationMode".into(), "true".into());
    let mut legacy = base.clone();
    legacy.insert("audio/dynamicApplicationMode".into(), "false".into());
    let converted = audio_modes::convert(&Settings::default(), audio_modes::ProfileKind::Linux, Some(&legacy), false);
    assert_eq!(converted.mode, contracts::AudioMode::Groups, "the manual map wins over dynamic off");
}

/// Owner RC9 report: 0.3 stored "Discord" and "discord" as separate apps; 0.4 names are case-insensitive, and one
/// duplicate made the whole list (including every game flag) unusable. Duplicates merge; a flag set on either wins.
#[test]
fn case_duplicate_application_choices_merge_instead_of_dropping_the_list() {
    let map = |pairs: &[(&str, bool)]| pairs.iter().map(|(k, v)| ((*k).to_owned(), Variant::Bool(*v))).collect();
    let included = Some(map(&[("Discord", true), ("discord", false), ("osu!", true), ("Muted", false)]));
    let games = Some(map(&[("discord", false), ("osu!", true), ("Fortnite", true), ("Écho", false), ("écho", false)]));
    let choices = app_choices(&[included, games]);
    assert_eq!(choices.len(), 6, "{choices:?}");
    assert_eq!(choices["Discord"], serde_json::json!({"included": true, "game": false}));
    assert_eq!(choices["osu!"], serde_json::json!({"included": true, "game": true}));
    assert_eq!(choices["Muted"], serde_json::json!({"included": false, "game": false}));
    // 0.3 included an app it had no inclusion entry for (a game-only entry is recorded, not muted).
    assert_eq!(choices["Fortnite"], serde_json::json!({"included": true, "game": true}));
    // 0.4 folds ASCII case only: these stay two apps.
    assert!(choices.contains_key("Écho") && choices.contains_key("écho"));
    let mut s = Settings::default();
    s.set("audio_app_choices", &escape(&Value::Object(choices).to_string())).unwrap();
}

/// A profile migrated by 0.4.0 RC9 (record version 1) adopts, once, what that version could not: the per-application
/// choices it skipped and the 0.3 dynamic-audio choice. Anything RC9 applied, or that the user set since, is kept.
#[test]
fn a_profile_migrated_by_an_earlier_build_adopts_the_restored_audio_choices_once() {
    let env = env();
    let legacy = fixture(&env.clips).replace("applicationMode=true", "applicationMode=false")
        .replace("dynamicApplicationMode=true", "dynamicApplicationMode=false");
    std::fs::write(&env.legacy, &legacy).unwrap();
    let mut mine = Settings::default();
    mine.set("codec", "av1").unwrap();
    mine.save(&env.settings).unwrap();
    let rc9 = serde_json::json!({
        "version": 1, "source": env.legacy.to_string_lossy(), "source_failures": [], "applied": ["codec"], "kept": [],
        "skipped": [{ "key": "audio/applicationIncluded", "reason": "invalid or duplicate application choice name" }],
        "deferred": { "audio/dynamicApplicationMode": { "value": "false", "reason": "not migrated yet" } },
    });
    let record = env.settings.with_file_name(RECORD);
    std::fs::write(&record, serde_json::to_vec(&rc9).unwrap()).unwrap();

    let profile = Settings::lock_profile(&env.settings).unwrap();
    let run = || migrate_candidates([env.legacy.as_path()], &profile.path, &folders(&env));
    assert_eq!(run(), Outcome::Migrated(1));
    let s = Settings::load(&env.settings);
    assert!(s.audio.has_choices(), "skipped choices adopted");
    assert_eq!(s.audio.mode, Some(contracts::AudioMode::Dual), "0.3 dynamic audio off becomes Dual");
    assert_eq!(s.codec.as_deref(), Some("av1"), "nothing else re-imported");
    let body: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    assert_eq!(body["version"], 1, "older builds still accept the record");
    assert_eq!(body["applied"], serde_json::json!(["codec"]), "the original record is kept");
    assert_eq!(body["supplement"]["applied"], serde_json::json!(["audio_app_choices"]));

    // Once only.
    let after = std::fs::read(&env.settings).unwrap();
    assert_eq!(run(), Outcome::AlreadyDone);
    assert_eq!(std::fs::read(&env.settings).unwrap(), after);
}

#[test]
fn the_supplement_keeps_what_the_earlier_build_applied_or_the_user_chose() {
    let env = env();
    let mut mine = Settings::default();
    mine.set("audio_routing", "dynamic").unwrap();
    mine.save(&env.settings).unwrap();
    let legacy = fixture(&env.clips).replace("applicationMode=true", "applicationMode=false")
        .replace("dynamicApplicationMode=true", "dynamicApplicationMode=false");
    std::fs::write(&env.legacy, &legacy).unwrap();
    // RC9 applied the choices (no duplicates); the user cleared them later.
    let rc9 = serde_json::json!({
        "version": 1, "source": env.legacy.to_string_lossy(), "source_failures": [], "applied": ["audio_app_choices"],
        "kept": [], "skipped": [], "deferred": {},
    });
    let record = env.settings.with_file_name(RECORD);
    std::fs::write(&record, serde_json::to_vec(&rc9).unwrap()).unwrap();
    let before = std::fs::read(&env.settings).unwrap();
    assert_eq!(migrate(&env.legacy, &env.settings, &folders(&env)), Outcome::Migrated(0));
    assert_eq!(std::fs::read(&env.settings).unwrap(), before, "cleared choices and the user's routing are kept");
    let body: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    assert_eq!(body["version"], 1);
    assert_eq!(body["supplement"]["kept"], serde_json::json!([]));
}


/// Codex review of the supplement: a 0.4 layout, a 0.4 exclusion and a temporarily unreadable 0.3 file are respected.
#[test]
fn the_supplement_respects_0_4_layouts_exclusions_and_unreadable_sources() {
    let env = env();
    let legacy = fixture(&env.clips).replace("applicationMode=true", "applicationMode=false")
        .replace("dynamicApplicationMode=true", "dynamicApplicationMode=false");
    std::fs::write(&env.legacy, &legacy).unwrap();
    let mut mine = Settings::default();
    mine.set("audio_groups", "c,Chat,c,ec,app:Discord;p,PC,pc,ec,system").unwrap();
    mine.set("app_audio_disabled", "discord").unwrap();
    mine.save(&env.settings).unwrap();
    let rc9 = serde_json::json!({
        "version": 1, "source": env.legacy.to_string_lossy(), "source_failures": [], "applied": [], "kept": [],
        "skipped": [], "deferred": {},
    });
    let record = env.settings.with_file_name(RECORD);
    std::fs::write(&record, serde_json::to_vec(&rc9).unwrap()).unwrap();
    // Unreadable 0.3 file: fails, record untouched, retried later.
    let good = std::fs::read(&env.legacy).unwrap();
    std::fs::write(&env.legacy, [0xff_u8, 0xfe, 0x00, 0x5b]).unwrap();
    assert!(matches!(migrate(&env.legacy, &env.settings, &folders(&env)), Outcome::Failed(_)));
    assert!(serde_json::from_slice::<Value>(&std::fs::read(&record).unwrap()).unwrap()["supplement"].is_null());
    std::fs::write(&env.legacy, good).unwrap();
    assert!(matches!(migrate(&env.legacy, &env.settings, &folders(&env)), Outcome::Migrated(_)));
    let s = Settings::load(&env.settings);
    assert!(!s.audio.has_routing(), "a 0.4 group layout is never replaced by static routing");
    assert!(s.audio.has_choices());
    assert!(!s.audio.choice("discord").unwrap().included, "the 0.4 exclusion wins");
}

#[test]
fn current_audio_layout_migration_precedence() {
    use audio_modes::{convert, ProfileKind::*};
    use contracts::AudioMode::*;
    let seeded = contracts::group_wire::format(&contracts::GroupSet::defaults());
    let canonical = "game,Game,game,dc,;chat,Chat,chat,ec,;music,Music,music,dc,;mic,Microphone,mic,ec,mic;pc,PC,pc,ec,system";
    for (platform, fields, mode, mask) in [
        (Linux, "audio_routing=dynamic", Individual, "game,chat,music,mic"),
        (Linux, "audio_routing=static audio_routes=auto", Dual, "game,chat,music,mic"),
        (Linux, "audio_routing=legacy", Single, "game,chat,music,mic"),
        (Linux, "audio_routing=auto audio_routes=auto audio_groups=auto", Dual, "game,chat,music,mic"),
        (Windows, "audio_routing=auto audio_routes=auto", Single, "game,chat,music,mic"),
        (Windows, "audio_routing=dynamic", Single, "game,chat,music,mic"),
        (Linux, "audio_routes=-", Single, "game,chat,music,mic"),
        (Linux, "audio_routes=2=system,4=mic", Dual, "game,chat,music,mic"),
        (Windows, "audio_routes=2=mic", Single, "game,chat,music,mic"),
        (Linux, "audio_routes=1=system,2=app:Discord,4=app:Spotify", Individual, "chat,music"),
        (Linux, "audio_routes=1=system,2=app:Discord,2=app:Spotify,2=mic", Groups, "chat,music"),
        (Linux, "audio_routes=1=system,3=app:A,3=app:B", Groups, "-"),
        (Linux, "audio_routing=dynamic audio_routes=1=system,2=app:Discord,2=app:Vesktop", Individual, "chat"),
        (Linux, "app_audio=Discord,Spotify", Individual, "chat,music"),
        (Linux, "app_audio=Discord+Spotify", Groups, "chat,music"),
        (Linux, "audio_groups=pc,PC,pc,ec,system+mic", Single, "game,chat,music,mic"),
        (Linux, "audio_groups=pc,PC,pc,ec,system;mic,Microphone,mic,ec,mic", Dual, "game,chat,music,mic"),
        (Windows, "audio_groups=pc,PC,pc,ec,system;custom,Personal,chat,ec,app:Discord+app:Vesktop", Groups, "game,chat,music,mic"),
        (Linux, "audio_groups=pc,PC,pc,ec,system;chat,Chat,chat,ec,app:Discord+app:Vesktop", Groups, "game,chat,music,mic"),
        (Linux, "audio_groups=pc,PC,pc,ec,system;custom,Personal,chat,ei,app:Discord+app:Vesktop", Individual, "game,chat,music,mic"),
        (Windows, "audio_routes=1=system,2=mic audio_separate=-", Dual, "-"),
        (Linux, "audio_groups=bad audio_routes=1=system,2=mic", Dual, "game,chat,music,mic"),
    ] {
        let settings = Settings::parse_audio_migration_input(&format!("{fields}\n")).unwrap();
        let result = convert(&settings, platform, None, false);
        assert_eq!((result.mode, result.separate.format().as_str()), (mode, mask), "{fields}");
        if fields == "audio_routes=-" {
            assert_eq!((result.system, result.mic), (Some(false), Some(false)));
        }
        if fields.contains("custom,") {
            assert!(result.notices.iter().any(|notice| notice.contains("Custom audio group")));
        }
    }
    for (platform, routing, group, mode, mask) in [
        (Linux, "legacy", seeded.as_str(), Groups, "game,chat,music,mic"),
        (Linux, "static", canonical, Dual, "chat,mic"),
        (Windows, "static", canonical, Groups, "chat,mic"),
    ] {
        let fields = format!("audio_groups={group} audio_routes=1=app:Spotify audio_routing={routing}\n");
        let settings = Settings::parse_migration_input(&fields).unwrap();
        let result = convert(&settings, platform, None, false);
        assert_eq!((result.mode, result.separate.format().as_str()), (mode, mask), "{fields}");
    }
    for platform in [Linux, Windows] {
        assert_eq!(convert(&Settings::default(), platform, None, true).mode, Single);
    }
}

#[test]
fn first_read_persists_conversion_and_source_enables_once_and_preserves_old_tokens() {
    use contracts::{AudioMode, AudioPlan};
    let env = env();
    let old = "audio_groups=invalid  audio_routes=1=system,4=app:Discord,4=app:Vesktop\t\
               isolate_apps=on audio_routing=auto input_device=microphone output_device=studio\n";
    std::fs::write(&env.settings, old).unwrap();
    let profile = Settings::lock_profile(&env.settings).unwrap();
    migrate_audio_modes(&profile.path).unwrap();
    let first = std::fs::read_to_string(&env.settings).unwrap();
    assert!(first.starts_with(old));
    let current = Settings::load(&env.settings);
    let requested = current.requested_audio(&AudioPlan::Mixed);
    assert_eq!(requested.mode, AudioMode::Groups);
    assert_eq!(requested.separate.format(), "chat");
    assert_eq!((requested.system_enabled, requested.mic_enabled), (Some(true), Some(false)));
    assert_eq!(requested.output_device.as_deref(), Some("studio"));
    assert_eq!(requested.input_device.as_deref(), Some("microphone"));
    let notices = audio_mode_notices(&env.settings).unwrap();
    assert!(notices.as_array().unwrap().iter().any(|notice| notice.as_str().unwrap().contains("contiguous")));
    migrate_audio_modes(&profile.path).unwrap();
    assert_eq!(std::fs::read_to_string(&env.settings).unwrap(), first);

    let chosen = "audio_mode=individual audio_separate=mic,game audio_routing=static\n";
    std::fs::write(&env.settings, chosen).unwrap();
    migrate_audio_modes(&profile.path).unwrap();
    assert_eq!(std::fs::read_to_string(&env.settings).unwrap(), chosen);
    let absent = "audio_mode=single audio_routes=-\n";
    std::fs::write(&env.settings, absent).unwrap();
    migrate_audio_modes(&profile.path).unwrap();
    assert_eq!(std::fs::read_to_string(&env.settings).unwrap(), absent);
    let request = Settings::load(&env.settings).requested_audio(&AudioPlan::Mixed);
    assert_eq!(request.separate, contracts::Separation::default());
    assert_eq!(request.system_enabled, Some(true));
}

#[test]
fn original_linux_layouts_and_deferred_modes_convert_deterministically() {
    use contracts::{AudioMode::*, AudioPlan};
    for (application, four_track, map, expected, mask, notice) in [
        (true, true, true, Groups, "game,music,mic", "automatic classification"),
        (true, false, true, Groups, "game,chat", "manual application assignments"),
        (true, false, false, Individual, "game,chat,music,mic", "track map was unavailable"),
    ] {
        let env = env();
        let source = fixture(&env.clips).replace("fourTrackMode=false", &format!("fourTrackMode={four_track}"))
            .replace("applicationMode=true", &format!("applicationMode={application}"));
        let source = if map { source } else {
            let lines = source.lines().filter(|line| !line.starts_with("applicationTracks=")).collect::<Vec<_>>();
            format!("{}\n", lines.join("\n"))
        };
        std::fs::write(&env.legacy, &source).unwrap();
        let lock = Settings::lock_profile(&env.settings).unwrap();
        let outcome = migrate_candidates([env.legacy.as_path()], &lock.path, &folders(&env));
        assert!(matches!(outcome, Outcome::Migrated(_)), "{outcome:?}");
        let audio = Settings::load(&env.settings).requested_audio(&AudioPlan::Mixed);
        assert_eq!(audio.mode, expected);
        assert_eq!(audio.separate.format(), mask);
        assert!(audio_mode_notices(&env.settings).unwrap().to_string().contains(notice));
        assert_eq!(std::fs::read_to_string(&env.legacy).unwrap(), source);
    }
}

#[test]
fn windows_native_audio_modes_cover_simple_advanced_shared_and_unavailable_routes() {
    use contracts::{AudioMode::*, AudioPlan};
    for (native, expected, separate) in [
        (json!({}), Single, "game,chat,music,mic"),
        (json!({"SeparateAudioTracks": true}), Groups, "game,mic"),
        (json!({"AudioRoutingMode": "Advanced", "SeparateAudioTracks": true}), Dual, "game,chat,music,mic"),
        (json!({"AudioRoutingMode": "Advanced", "AdvancedMicrophoneTrack": 5,
            "ProcessAudioRoutes": [{"Executable": "discord.exe", "Track": 4},
                {"Executable": "spotify.exe", "Track": 6}, {"Executable": "disabled.exe", "Track": 4, "Enabled": false}]}),
            Individual, "chat,music,mic"),
        (json!({"AudioRoutingMode": "Advanced", "AdvancedMicrophoneTrack": 5,
            "ProcessAudioRoutes": [{"Executable": "discord.exe", "Track": 4}, {"Executable": "spotify.exe", "Track": 4}]}),
            Groups, "chat,music,mic"),
        (json!({"AudioRoutingMode": "Advanced", "AdvancedMicrophoneTrack": 4,
            "ProcessAudioRoutes": [{"Executable": "discord.exe", "Track": 4}]}), Groups, "chat"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("config.json");
        let path = dir.path().join("settings");
        let mut raw = native;
        raw["CaptureMicrophone"] = json!(true);
        raw["CaptureSystemAudio"] = json!(true);
        std::fs::write(&source, raw.to_string()).unwrap();
        let profile = Settings::lock_profile(&path).unwrap();
        assert!(matches!(migrate_candidates([source.as_path()], &profile.path, &Folders::default()), Outcome::Migrated(_)));
        let audio = Settings::load(&path).requested_audio(&AudioPlan::Mixed);
        assert_eq!(audio.mode, expected, "{raw}");
        assert_eq!(audio.separate.format(), separate, "{raw}");
        assert_eq!((audio.system_enabled, audio.mic_enabled), (Some(true), Some(true)));
        assert!(audio.windows_routing.is_none());
        assert_eq!(std::fs::read_to_string(&source).unwrap(), raw.to_string());
    }
    let native = windows::review_required_token();
    let profile = Settings::parse_migration_input(&format!("windows_audio_routing={native}\n")).unwrap();
    let review = audio_modes::convert(&profile, audio_modes::ProfileKind::Windows, None, false);
    assert_eq!(review.mode, Single);
    assert!(review.notices.iter().any(|notice| notice.contains("could not be restored")));

    let native = json!({"advanced": true, "routes": (1..=6).map(|track| {
        json!({"executable": format!("app-{track}.exe"), "track": track})
    }).collect::<Vec<_>>()});
    let settings = Settings::parse_migration_input(&format!(
        "windows_audio_routing={} system_audio=on mic=off\n", escape(&native.to_string())
    )).unwrap();
    let full = audio_modes::convert(&settings, audio_modes::ProfileKind::Windows, None, false);
    assert_eq!(full.mode, Individual);
    assert_eq!(full.system, None, "conversion keeps the explicitly enabled desktop source");

    let native = json!({"separateGame": true});
    let native = escape(&native.to_string());
    for (fields, mode) in [
        ("audio_routing=static", Single),
        ("audio_routing=dynamic audio_routes=1=system,2=mic", Dual),
        ("audio_routes=1=system,2=app:Discord", Individual),
    ] {
        let profile = Settings::parse_migration_input(&format!("windows_audio_routing={native} {fields}\n")).unwrap();
        assert_eq!(audio_modes::convert(&profile, audio_modes::ProfileKind::Windows, None, false).mode, mode);
    }
}

#[test]
fn swapped_and_shifted_custom_shortcuts_survive_migration_and_reload() {
    for (legacy_list, expected) in [
        (
            "Alt+F10, F13, Alt+Z, Ctrl+Alt+F24",
            [Some("Alt+F10"), Some("F13"), Some("Alt+Z"), Some("Ctrl+Alt+F24"), None],
        ),
        (
            "Alt+Z, Alt+F10, F8, Alt+F9",
            [Some("Alt+Z"), Some("Alt+F10"), Some("F8"), None, None],
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("Shadowless.conf");
        let settings = dir.path().join("core-settings");
        std::fs::write(&legacy, format!("[overlay]\nshortcuts={legacy_list}\n")).unwrap();
        assert!(matches!(migrate(&legacy, &settings, &Folders::default()), Outcome::Migrated(_)));
        let loaded = Settings::load(&settings);
        let actual: [Option<&str>; crate::shortcuts::COUNT] =
            std::array::from_fn(|i| loaded.shortcuts[i].as_deref());
        assert_eq!(&actual[..expected.len()], &expected[..], "reloaded shortcuts for {legacy_list}");
        assert_eq!(actual[5], None, "new toggle-mic slot stays default on legacy migration");
        let raw = std::fs::read_to_string(&settings).unwrap();
        let reparsed = Settings::parse_migration_input(&raw).unwrap();
        assert_eq!(reparsed.shortcuts, loaded.shortcuts, "migration reparse for {legacy_list}");
    }
}

#[test]
fn end_to_end_sanitized_0_3_and_rc9_upgrade_preserves_settings_and_clips() {
    let dir = tempfile::tempdir().unwrap();
    let clips = dir.path().join("srv-clips");
    std::fs::create_dir(&clips).unwrap();
    let clip_file = clips.join("sample-clip.mp4");
    std::fs::write(&clip_file, b"untouched-clip-bytes").unwrap();
    let clip_mtime = std::fs::metadata(&clip_file).unwrap().modified().unwrap();

    // Sanitized 0.3 config shaped like a real Linux 0.3 profile (no personal paths or names).
    let legacy = dir.path().join("Shadowless.conf");
    let conf = format!(
        "[General]\n\
         bitrateMbps=35\n\
         bufferSeconds=120\n\
         codec=hevc\n\
         container=mp4\n\
         continuousRecording=false\n\
         fps=60\n\
         microphone=true\n\
         organizeByGame=true\n\
         outputDirectory={}\n\
         separateAudioTracks=true\n\
         source=DP-1\n\
         systemAudio=true\n\
         \n\
         [appearance]\n\
         accent=violet\n\
         \n\
         [audio]\n\
         applicationMode=false\n\
         bitrateKbps=0\n\
         codec=aac\n\
         dynamicApplicationMode=true\n\
         fourTrackMode=false\n\
         gameMuted=false\n\
         gameVolume=100\n\
         input=alsa_input.usb-StudioMic-01.analog-stereo\n\
         microphoneBoost=5\n\
         microphoneMuted=false\n\
         microphoneTrack=1\n\
         microphoneVolume=100\n\
         musicMuted=false\n\
         musicVolume=100\n\
         output=alsa_output.usb-Headset-01.analog-stereo.monitor\n\
         pcTrack=0\n\
         systemMuted=false\n\
         systemVolume=100\n\
         \n\
         [compression]\n\
         idle=false\n\
         \n\
         [discord]\n\
         presence=true\n\
         \n\
         [inputOverlay]\n\
         corner=bottom-right\n\
         layout=qwerty\n\
         opacity=100\n\
         scale=80\n\
         sidecar=false\n\
         \n\
         [overlay]\n\
         indicator=true\n\
         position=bottom-left\n\
         shortcuts=Alt+Z, Ctrl+Shift+F10, Alt+F10, Alt+F9\n\
         \n\
         [overlays]\n\
         scene=\"@ByteArray({{\\\"enabled\\\":true,\\\"layers\\\":[],\\\"version\\\":1}})\"\n\
         \n\
         [startup]\n\
         launchAtLogin=true\n\
         startReplayOnLaunch=true\n",
        clips.to_string_lossy().replace('\\', "/")
    );
    std::fs::write(&legacy, &conf).unwrap();

    // 1. Fresh 0.3 -> 0.4.0 migration.
    let fresh_settings = dir.path().join("fresh").join("core-settings");
    std::fs::create_dir_all(fresh_settings.parent().unwrap()).unwrap();
    let folders = Folders {
        videos: Some(dir.path().join("Videos")),
        default_clips: Some(dir.path().join("Videos/Shadowless")),
        autostart_entry: true,
    };
    let profile = Settings::lock_profile(&fresh_settings).unwrap();
    assert!(matches!(
        migrate_candidates([legacy.as_path()], &profile.path, &folders),
        Outcome::Migrated(_)
    ));
    let s = Settings::load(&fresh_settings);
    assert_eq!(s.replay_secs, Some(120));
    assert_eq!(s.codec.as_deref(), Some("hevc"));
    assert_eq!(s.container.as_deref(), Some("mp4"));
    assert_eq!(s.fps, Some(60));
    assert_eq!(s.video_bitrate_kbps, Some(35_000));
    assert_eq!(s.capture_source.as_deref(), Some("monitor:DP-1"));
    assert_eq!(s.output_root.as_deref(), Some(clips.as_path()));
    assert_eq!(s.autostart, Some(true));
    assert_eq!(s.replay_on_launch, Some(true));
    assert_eq!(s.game_folders, Some(true));
    assert_eq!(s.presence, Some(true));
    assert_eq!(s.audio.codec.as_deref(), Some("aac"));
    assert_eq!(s.audio.levels.mic_boost_db, Some(5));
    // Stored advanced audio and input overlay preferences survive on disk untouched.
    assert_eq!(s.audio.mode, Some(contracts::AudioMode::Individual));
    assert_eq!(s.audio.separate.map(|sep| sep.format()).as_deref(), Some("game,chat,music,mic"));
    assert_eq!(s.look.get("input_layout").map(String::as_str), Some("qwerty"));
    assert_eq!(s.look.get("input_scale").map(String::as_str), Some("80"));
    assert_eq!(std::fs::read(&clip_file).unwrap(), b"untouched-clip-bytes");
    assert_eq!(std::fs::metadata(&clip_file).unwrap().modified().unwrap(), clip_mtime);

    // 2. RC9 -> current upgrade: existing RC9 values (including shortcut_pause and input overrides) stay intact.
    let rc9_dir = dir.path().join("rc9");
    std::fs::create_dir(&rc9_dir).unwrap();
    let rc9_settings = rc9_dir.join("core-settings");
    std::fs::write(
        &rc9_settings,
        "mic=on replay_secs=120 codec=hevc fps=60 shortcut_pause=Alt%2BF8 \
         output_device=alsa_output.usb-Headset-01.analog-stereo.monitor \
         input_device=alsa_input.usb-StudioMic-01.analog-stereo \
         game_folders=on presence=on autostart=on icon=violet indicator=on indicator_pos=bottom-left \
         input_corner=bottom-right input_layout=none input_opacity=100 input_scale=85 input_sidecar=off \
         capture_source=monitor:DP-1 container=mp4 video_bitrate_kbps=35000 replay_on_launch=on \
         system_audio=on mic_boost_db=5 audio_bitrate_kbps=0 audio_codec=aac\n",
    ).unwrap();
    let rc9_record = serde_json::json!({
        "version": 1,
        "source": legacy.to_string_lossy(),
        "source_failures": [],
        "applied": ["codec", "container", "fps", "replay_secs", "video_bitrate_kbps", "capture_source",
            "replay_on_launch", "game_folders", "presence", "mic", "system_audio", "output_device",
            "input_device", "audio_codec", "audio_bitrate_kbps", "mic_boost_db", "indicator",
            "indicator_pos", "icon", "input_layout", "input_sidecar", "input_corner", "input_scale", "input_opacity"],
        "kept": [],
        "skipped": [],
        "deferred": {
            "audio/dynamicApplicationMode": { "reason": "deferred in RC9", "value": "true" },
            "separateAudioTracks": { "reason": "deferred in RC9", "value": "true" }
        }
    });
    std::fs::write(rc9_dir.join(RECORD), serde_json::to_vec_pretty(&rc9_record).unwrap()).unwrap();
    let rc9_profile = Settings::lock_profile(&rc9_settings).unwrap();
    assert!(matches!(
        migrate_candidates([legacy.as_path()], &rc9_profile.path, &folders),
        Outcome::Migrated(_)
    ));
    let upgraded = Settings::load(&rc9_settings);
    assert_eq!(upgraded.shortcuts[3].as_deref(), Some("Alt+F8"), "RC9 shortcut_pause preserved");
    assert_eq!(upgraded.look.get("input_layout").map(String::as_str), Some("none"), "RC9 input_layout preserved");
    assert_eq!(upgraded.look.get("input_scale").map(String::as_str), Some("85"), "RC9 input_scale preserved");
    assert_eq!(upgraded.autostart, Some(true));
    assert_eq!(upgraded.audio.codec.as_deref(), Some("aac"));
    assert_eq!(upgraded.audio.mode, Some(contracts::AudioMode::Individual));
    assert_eq!(upgraded.audio.separate.map(|sep| sep.format()).as_deref(), Some("game,chat,music,mic"));
}
