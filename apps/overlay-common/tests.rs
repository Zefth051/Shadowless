use super::*;

#[test]
fn indicator_tracks_capture_and_feedback_until_it_expires() {
    let mut state = State::default();
    let now = Instant::now();
    assert!(!state.indicator_visible());
    state.apply(r#"{"ev":"replay","on":true}"#, now);
    state.apply(r#"{"ev":"recording","on":true}"#, now);
    state.apply(r#"{"ev":"config","paused":true}"#, now);
    assert!(state.indicator_visible() && state.replay && state.recording && state.paused);
    state.apply(r#"{"ev":"recording","on":false}"#, now);
    state.apply(r#"{"ev":"replay","on":false}"#, now);
    assert!(!state.indicator_visible() && !state.paused);

    state.apply(r#"{"ev":"saving"}"#, now);
    assert_eq!(state.indicator_feedback(), "saving");
    assert_eq!(state.apply(r#"{"ev":"clip-saved"}"#, now), None);
    assert_eq!(state.indicator_feedback(), "saved");
    assert!(state.indicator_visible());
    assert_eq!(
        state.tick(now + Duration::from_millis(1599)),
        Some(now + Duration::from_millis(1600))
    );
    assert_eq!(state.tick(now + Duration::from_millis(1600)), None);
    assert!(!state.indicator_visible());
}

#[test]
fn saved_toasts_play_once_even_with_indicator_disabled_and_respect_sound_setting() {
    let mut state = State::default();
    let now = Instant::now();
    state.apply(r#"{"ev":"config","indicator":false,"nstyle":"glass","nsize":"large","npos":"bottom-left","nms":100}"#, now);
    let saved =
        r#"{"ev":"toast","kind":"saved","title":"Clip saved","detail":"A \"quote\" and \\ path"}"#;
    assert_eq!(state.apply(saved, now), Some(Sound::Saved));
    assert!(!state.indicator_visible());
    assert_eq!(state.cfg.nstyle, "glass");
    assert_eq!(state.toasts[0].detail, "A \"quote\" and \\ path");
    assert_eq!(state.toast_size(), (420, 402));
    assert_eq!(state.toast_margin(), 12);
    state.apply(r#"{"ev":"config","sound":false}"#, now);
    assert_eq!(state.apply(saved, now), None);
    assert_eq!(state.apply(r#"{"ev":"toast","kind":"error"}"#, now), None);
    assert_eq!(state.indicator_feedback(), "error");
    assert!(!state.indicator_visible());
}

#[test]
fn toast_stack_caps_at_four_and_keeps_cards_through_leave_animation() {
    let mut state = State::default();
    let now = Instant::now();
    state.apply(r#"{"ev":"config","nms":1000}"#, now);
    for _ in 0..5 {
        state.apply(r#"{"ev":"toast","kind":"saved"}"#, now);
    }
    assert_eq!(
        state.toasts.iter().map(|t| t.id).collect::<Vec<_>>(),
        [2, 3, 4, 5]
    );
    assert_eq!(state.toast_margin(), 46);
    assert_eq!(
        state.tick(now + Duration::from_millis(999)),
        Some(now + Duration::from_millis(1000))
    );
    assert!(state.toasts.iter().all(|t| t.out_since.is_none()));
    assert_eq!(
        state.tick(now + Duration::from_millis(1000)),
        Some(now + Duration::from_millis(1220))
    );
    assert!(state.toasts.iter().all(|t| t.out_since.is_some()));
    assert_eq!(state.tick(now + Duration::from_millis(1220)), None);
    assert!(state.toasts.is_empty());
}

#[test]
fn keyed_toast_updates_in_place() {
    let now = Instant::now();
    let mut state = State::default();
    state.apply(r#"{"ev":"toast","kind":"export","title":"Finishing recording 10%","detail":"a","key":"f"}"#, now);
    state.apply(r#"{"ev":"toast","kind":"export","title":"Finishing recording 60%","detail":"a","key":"f"}"#, now);
    assert_eq!(state.toasts.len(), 1);
    assert_eq!(state.toasts[0].title, "Finishing recording 60%");
    state.apply(r#"{"ev":"toast","kind":"saved","title":"Clip saved"}"#, now);
    state.apply(r#"{"ev":"toast","kind":"saved","title":"Clip saved"}"#, now);
    assert_eq!(state.toasts.len(), 3);
}

#[test]
fn capture_changes_and_errors_have_their_own_sound() {
    let now = Instant::now();
    let sound = |kind: &str| State::default().apply(&format!(r#"{{"ev":"toast","kind":"{kind}"}}"#), now);
    assert_eq!([sound("rec-on"), sound("replay-on"), sound("resume")], [Some(Sound::On); 3]);
    assert_eq!([sound("rec-off"), sound("replay-off"), sound("pause")], [Some(Sound::Off); 3]);
    assert_eq!([sound("error"), sound("device")], [Some(Sound::Error); 2]);
    assert_eq!(sound("export"), None, "progress repeats");
    for sound in [Sound::Saved, Sound::On, Sound::Off, Sound::Error] {
        let wav = sound.wav();
        assert_eq!((&wav[..4], &wav[8..12]), (&b"RIFF"[..], &b"WAVE"[..]));
        assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()) as usize, wav.len() - 8);
    }
}

#[test]
fn the_overlay_is_hidden_from_captures_only_when_asked() {
    let mut state = State::default();
    let now = Instant::now();
    assert!(!state.cfg.hidden);
    state.apply(r#"{"ev":"config","hidden":true}"#, now);
    assert!(state.cfg.hidden);
    state.apply(r#"{"ev":"config","hidden":false}"#, now);
    assert!(!state.cfg.hidden);
}
