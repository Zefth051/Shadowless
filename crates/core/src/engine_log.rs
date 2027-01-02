//! Timestamped, bounded record of the recorder's audio events, engine warnings and capture command outcomes.
//!
//! Goes through `shadowless_diagnostics::notice!` (stderr plus the in-memory support ring, sanitized on export), so a
//! physical test can tell afterwards which application, route or save failed and when. Only state changes are
//! logged, never per-packet data: each kind is limited per minute, and the whole session has a hard cap.
//! Names use `name=`, `title=` and `device=` keys, which the support-bundle sanitizer redacts.

use contracts::{DynamicAudioEvent, TerminalInventory};
use std::collections::BTreeMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PER_KIND_PER_WINDOW: u32 = 30;
const WINDOW: Duration = Duration::from_secs(60);
const SESSION_CAP: u64 = 5000;
const FIELD_CHARS: usize = 120;

pub(crate) struct EngineLog {
    window_start: Instant,
    counts: BTreeMap<&'static str, u32>,
    suppressed: BTreeMap<&'static str, u64>,
    total: u64,
    /// The newest facts of each kind: the log can scroll them away before a report is exported.
    latest: BTreeMap<String, String>,
}

impl Default for EngineLog {
    fn default() -> Self {
        Self { window_start: Instant::now(), counts: BTreeMap::new(), suppressed: BTreeMap::new(), total: 0, latest: BTreeMap::new() }
    }
}

impl EngineLog {
    /// Records one line of `kind`; returns the lines actually emitted (for tests).
    pub(crate) fn record(&mut self, kind: &'static str, detail: &str) -> Vec<String> {
        self.record_at(kind, detail, Instant::now(), SystemTime::now())
    }

    fn record_at(&mut self, kind: &'static str, detail: &str, now: Instant, wall: SystemTime) -> Vec<String> {
        let mut lines = Vec::new();
        if now.duration_since(self.window_start) >= WINDOW {
            for (kind, count) in std::mem::take(&mut self.suppressed) {
                lines.push(format!("{} engine-log suppressed {count} {kind} lines in the last minute", stamp(wall)));
            }
            self.counts.clear();
            self.window_start = now;
        }
        let count = self.counts.entry(kind).or_default();
        if *count >= PER_KIND_PER_WINDOW {
            *self.suppressed.entry(kind).or_default() += 1;
        } else {
            *count += 1;
            lines.push(format!("{} {kind} {detail}", stamp(wall)));
        }
        let mut written = Vec::new();
        for line in lines {
            if self.total < SESSION_CAP {
                // Invariant: every free-text value in a line is `{:?}`-quoted (`field`, `file_name`, error and engine
                // messages), so removing quoted strings leaves only kinds, keys, numbers and enum names.
                shadowless_diagnostics::note_safe(&line, &shadowless_diagnostics::strip_quoted(&line));
                written.push(line);
            } else if self.total == SESSION_CAP {
                shadowless_diagnostics::notice!("{} engine-log session cap reached; further engine lines are dropped", stamp(wall));
            } else {
                continue;
            }
            self.total += 1;
        }
        written
    }

    /// An engine message: its text stays out of an export, and the facts in it stay in.
    pub(crate) fn engine_message(&mut self, kind: &'static str, message: &str) {
        let text: String = message.chars().filter(|c| !c.is_control()).take(300).collect();
        let (key, facts) = facts(message);
        if !key.is_empty() {
            self.latest.insert(key, facts.clone());
        }
        self.record(kind, format!("{text:?} {facts}").trim_end());
    }

    pub(crate) fn latest(&self) -> impl Iterator<Item = &String> {
        self.latest.values()
    }

    pub(crate) fn audio_event(&mut self, event: &DynamicAudioEvent) {
        let (kind, detail) = describe(event);
        self.record(kind, &detail);
    }
}

/// Engine messages worth telling apart in a report, by how they start and what they contain.
const MESSAGES: [(&str, &str, &str); 14] = [
    ("capture starting: ", "", "start"),
    ("auto: dxgi failed", "", "dxgi-failed-trying-wgc"),
    ("dxgi: dxgi failed", "", "dxgi-failed-trying-wgc"),
    ("capture failed on the monitor's GPU", "", "trying-other-gpu"),
    ("wgc on '", "' failed: ", "other-gpu-failed"),
    ("wgc: borderless", "", "border-hidden"),
    ("wgc: capturing with the yellow border: ", "access denied by user", "border-denied-by-user"),
    ("wgc: capturing with the yellow border: ", "access denied by system", "border-denied-by-system"),
    ("wgc: capturing with the yellow border: ", "", "border-shown"),
    ("native-win started: ", "", "started"),
    ("capture lost", "", "lost"),
    ("capture recovered", "", "recovered"),
    ("audio: format ", "", "audio-format"),
    ("audio: levels ", "", "audio-levels"),
];
const NUMBERS: [&str; 11] = ["hz", "channels", "bits", "peak_db", "rms_db", "clipped", "discontinuities", "skipped_ms", "silent_ms",
    "seconds", "gain_db"];
const WORDS: [&str; 10] = ["method", "backend", "hw", "mmcss", "level", "track", "form", "chosen", "fell_back", "same_as_communications"];
const VALUES: [&str; 21] = ["true", "false", "Auto", "Wgc", "Dxgi", "dxgi", "wgc-borderless", "wgc-bordered", "Capture", "Device",
    "system", "mic", "communications", "speakers", "headphones", "headset", "handset", "microphone", "line", "digital", "other"];

/// What an engine message says without its free text: the kind of message, allowlisted `key=value` pairs whose value is
/// a number or a fixed word, and failed `HRESULT` codes. Anything else is left out, so a name or a path cannot pass.
/// Returns the message's identity (empty when unknown) and the text.
fn facts(message: &str) -> (String, String) {
    let tag = MESSAGES.iter().find(|(start, part, _)| message.starts_with(start) && message.contains(part)).map(|(.., tag)| *tag);
    let mut key = tag.unwrap_or_default().to_owned();
    let mut out: Vec<String> = tag.iter().map(|tag| format!("what={tag}")).collect();
    for token in message.split_ascii_whitespace() {
        let Some((name, value)) = token.trim_end_matches([',', ';']).split_once('=') else { continue };
        let known = NUMBERS.contains(&name) && shadowless_diagnostics::safe_value(value) == value && value.parse::<f64>().is_ok()
            || WORDS.contains(&name) && VALUES.contains(&value);
        if known {
            if name == "track" && tag.is_some() {
                key = format!("{key} {value}");
            }
            out.push(format!("{name}={value}"));
        }
    }
    out.extend(error_codes(message));
    (key, out.join(" "))
}

/// `code=0x887A0004` for every different failed `HRESULT` in `text`.
pub(crate) fn error_codes(text: &str) -> Vec<String> {
    let mut codes: Vec<String> = Vec::new();
    for word in text.split(|c: char| !c.is_ascii_alphanumeric()) {
        let Some(hex) = word.strip_prefix("0x").or_else(|| word.strip_prefix("0X")) else { continue };
        if hex.len() == 8 && u32::from_str_radix(hex, 16).is_ok_and(|code| code >= 0x8000_0000) {
            let code = format!("code=0x{}", hex.to_ascii_uppercase());
            if !codes.contains(&code) {
                codes.push(code);
            }
        }
    }
    codes
}

fn field(value: &str) -> String {
    let value: String = value.chars().filter(|c| !c.is_control()).take(FIELD_CHARS).collect();
    format!("{value:?}")
}

fn file_name(path: &std::path::Path) -> String {
    // Only the file name: folders can name the user.
    field(&path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default())
}

pub(crate) fn describe(event: &DynamicAudioEvent) -> (&'static str, String) {
    match event {
        DynamicAudioEvent::SpoolOpened(_) => ("engine-audio spool-opened", String::new()),
        DynamicAudioEvent::App { name, game } => ("engine-audio app", format!("name={} game={game}", field(name))),
        DynamicAudioEvent::AppFailed { name, reason } => {
            ("engine-audio app-failed", format!("name={} reason={}", field(name), field(reason)))
        }
        DynamicAudioEvent::Overflow { name } => ("engine-audio overflow", format!("name={}", field(name))),
        DynamicAudioEvent::Finalized { path, streams } => {
            ("engine-audio finalized", format!("file={} streams={streams}", file_name(path)))
        }
        DynamicAudioEvent::FinalizeFailed { path } => ("engine-audio finalize-failed", format!("file={}", file_name(path))),
        DynamicAudioEvent::Microphone { available, source } => (
            "engine-audio microphone",
            format!("state={} device={}", if *available { "restored" } else { "lost" }, field(source)),
        ),
        DynamicAudioEvent::Degraded { reason } => ("engine-audio degraded", format!("reason={reason}")),
        DynamicAudioEvent::Ready { mode, .. } => ("engine-audio ready", format!("mode={mode:?}")),
        DynamicAudioEvent::Terminal(inventory) => ("engine-audio terminal", terminal(inventory)),
    }
}

fn terminal(inventory: &TerminalInventory) -> String {
    let stems: Vec<String> = inventory.stems.iter().map(|stem| {
        format!("{{index={} title={} packets={} status={}}}", stem.index, field(&stem.title), stem.packets, field(&stem.status))
    }).collect();
    let omitted: Vec<String> = inventory.omitted.iter()
        .map(|(name, reason)| format!("{{name={} reason={}}}", field(name), field(reason))).collect();
    format!(
        "kind={:?} file={} success={} reason={} streams={} stems=[{}] omitted=[{}] additional_omissions={}",
        inventory.kind,
        inventory.path.as_deref().map(file_name).unwrap_or_else(|| "none".into()),
        inventory.success,
        inventory.reason.as_deref().map(field).unwrap_or_else(|| "none".into()),
        inventory.streams,
        stems.join(" "),
        omitted.join(" "),
        inventory.additional_omissions,
    )
}

/// UTC wall-clock time with milliseconds, e.g. `2026-12-10T19:21:18.259Z`.
fn stamp(wall: SystemTime) -> String {
    let since = wall.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = since.as_secs();
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600, rem % 3600 / 60, rem % 60, since.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exported_engine_lines_keep_structure_and_drop_every_name() {
        let hostile = "Alice's \"Secret\" Draft, /home/alex x=1";
        let mut log = EngineLog::default();
        let events = [
            DynamicAudioEvent::App { name: hostile.into(), game: true },
            DynamicAudioEvent::AppFailed { name: hostile.into(), reason: hostile.into() },
            DynamicAudioEvent::Overflow { name: hostile.into() },
            DynamicAudioEvent::Finalized { path: format!("/home/alex/{hostile}.mp4").into(), streams: 2 },
            DynamicAudioEvent::Microphone { available: false, source: hostile.into() },
        ];
        for event in &events {
            log.audio_event(event);
        }
        log.record("engine-diagnostic", &format!("{hostile:?}"));
        let exported = shadowless_diagnostics::recent_lines();
        for line in &exported {
            assert!(!line.contains("Alice") && !line.contains("Secret") && !line.contains("alex"), "{line}");
        }
        for expected in ["engine-audio app name=<…> game=true", "engine-audio finalized file=<…> streams=2",
            "engine-audio microphone state=lost device=<…>", "engine-diagnostic <…>"] {
            assert!(exported.iter().any(|line| line.ends_with(expected)), "{expected:?} in {exported:?}");
        }
    }

    #[test]
    fn engine_messages_export_facts_and_codes_but_no_text() {
        for (message, expected) in [
            ("capture starting: windows=10.0.26300.1 (25H2) method=Auto monitor='Alice TV'", "what=start method=Auto"),
            ("auto: dxgi failed, falling back to wgc: 0x887a0004 Alice's text", "what=dxgi-failed-trying-wgc code=0x887A0004"),
            ("wgc: capturing with the yellow border: access denied by user", "what=border-denied-by-user"),
            ("native-win started: backend=wgc-bordered adapter='Alice GPU' hw=true", "what=started backend=wgc-bordered hw=true"),
            ("audio: format track=mic hz=48000 channels=4 bits=32 form=microphone", "what=audio-format track=mic hz=48000 channels=4 bits=32 form=microphone"),
            ("audio: WASAPI mic audio: 0x80070005 Access denied", "code=0x80070005"),
            // A device or a file can be called anything: only numbers and fixed words pass, and success codes are not errors.
            ("x='Alice hz=Alice track=Alice backend=Alice code=Alice' 0x00000001 0x80070005Alice C:\\Users\\Alice", ""),
        ] {
            assert_eq!(facts(message).1, expected, "{message}");
        }
        let mut log = EngineLog::default();
        log.engine_message("engine-diagnostic", "audio: levels track=mic peak_db=-50.0");
        log.engine_message("engine-diagnostic", "audio: levels track=system peak_db=-3.0");
        log.engine_message("engine-diagnostic", "audio: levels track=mic peak_db=-12.5");
        assert_eq!(log.latest().collect::<Vec<_>>(), ["what=audio-levels track=mic peak_db=-12.5", "what=audio-levels track=system peak_db=-3.0"]);
        assert!(shadowless_diagnostics::recent_lines().iter().any(|l| l.ends_with("engine-diagnostic <…> what=audio-levels track=mic peak_db=-12.5")));
    }

    #[test]
    fn lines_are_timestamped_rate_limited_and_capped() {
        let mut log = EngineLog::default();
        let start = Instant::now();
        let wall = UNIX_EPOCH + Duration::from_millis(1_796_930_478_259);
        let first = log.record_at("engine-audio app-failed", "name=\"Browser\" reason=\"route-unavailable\"", start, wall);
        assert_eq!(first, vec!["2026-12-10T19:21:18.259Z engine-audio app-failed name=\"Browser\" reason=\"route-unavailable\""]);
        for _ in 0..PER_KIND_PER_WINDOW {
            assert_eq!(log.record_at("engine-warning", "x", start, wall).len(), 1);
        }
        // Past the per-minute limit: counted, not written; another kind is unaffected.
        assert!(log.record_at("engine-warning", "x", start, wall).is_empty());
        assert!(log.record_at("engine-warning", "x", start, wall).is_empty());
        assert_eq!(log.record_at("engine-audio app", "name=\"Game\" game=true", start, wall).len(), 1);
        let next = log.record_at("engine-warning", "x", start + WINDOW, wall);
        assert!(next[0].ends_with("engine-log suppressed 2 engine-warning lines in the last minute"), "{next:?}");
        assert_eq!(next.len(), 2);
        log.total = SESSION_CAP;
        log.record_at("engine-audio app", "late", start + WINDOW, wall);
        assert_eq!(log.total, SESSION_CAP + 1, "the cap notice is written once, then nothing");
        log.record_at("engine-audio app", "later", start + WINDOW, wall);
        assert_eq!(log.total, SESSION_CAP + 1);
    }

    #[test]
    fn events_name_the_source_reason_and_saved_window_without_folders() {
        use contracts::{TerminalKind, TerminalStem};
        let (kind, detail) = describe(&DynamicAudioEvent::AppFailed { name: "Zen\nBrowser".into(), reason: "route-unavailable".into() });
        assert_eq!((kind, detail.as_str()), ("engine-audio app-failed", "name=\"ZenBrowser\" reason=\"route-unavailable\""));
        let inventory = TerminalInventory {
            kind: TerminalKind::Replay, path: Some("/home/someone/Videos/Replay_1.mp4".into()), streams: 3, success: true,
            reason: None, additional_omissions: 1, omitted: vec![("Discord".into(), "route-unavailable".into())],
            stems: vec![TerminalStem { index: 1, title: "Minecraft".into(), spool: None, packets: 9, duration_us: 1, status: "included".into() }],
        };
        let (_, detail) = describe(&DynamicAudioEvent::Terminal(Box::new(inventory)));
        assert!(!detail.contains("someone") && detail.contains("file=\"Replay_1.mp4\""), "{detail}");
        assert!(detail.contains("omitted=[{name=\"Discord\" reason=\"route-unavailable\"}] additional_omissions=1"), "{detail}");
        let exported = shadowless_diagnostics::sanitize_line(&detail, &[]);
        assert!(!exported.contains("Discord") && !exported.contains("Minecraft"), "export redacts names: {exported}");
    }
}
