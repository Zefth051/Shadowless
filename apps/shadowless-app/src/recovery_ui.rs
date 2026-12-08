//! Recovery history: real Core data (size, expiry, usage) formatted for the panel.
use crate::worker::RecoverySnapshot;
use crate::{MainWindow, RecoveryEntry};
use slint::{ModelRc, SharedString, VecModel};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn human_bytes(b: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1000.0 && i < U.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 { format!("{b} B") } else { format!("{v:.1} {}", U[i]) }
}

fn span(secs: u64) -> String {
    match secs {
        0..=59 => "under a minute".into(),
        60..=3599 => format!("{} min", secs / 60),
        3600..=172_799 => format!("{} h", secs / 3600),
        _ => format!("{} days", secs / 86_400),
    }
}

/// Time left rounds up, so a fresh 24 h version reads "24 h", not "23 h".
fn span_left(secs: u64) -> String {
    match secs {
        0..=59 => "under a minute".into(),
        60..=3599 => format!("{} min", secs.div_ceil(60)),
        3600..=172_799 => format!("{} h", secs.div_ceil(3600)),
        _ => format!("{} days", secs.div_ceil(86_400)),
    }
}

pub fn retention_text(value: &str) -> &'static str {
    match value {
        "session" => "Kept until Shadowless closes",
        "boot" => "Kept until restart",
        "24h" | "day" => "Kept 24 h",
        "3d" => "Kept 3 days",
        "7d" => "Kept 7 days",
        "manual" => "Kept until you delete it",
        _ => "Kept 24 h",
    }
}

pub fn apply(window: &MainWindow, snapshot: RecoverySnapshot) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let rows: Vec<RecoveryEntry> = snapshot
        .entries
        .iter()
        .map(|e| RecoveryEntry {
            id: SharedString::from(e.version_id.as_str()),
            name: SharedString::from(e.original_name.as_str()),
            size: human_bytes(e.size).into(),
            when: format!("replaced {} ago", span(now.saturating_sub(e.replaced_at))).into(),
            expires: match e.expires_at {
                Some(t) if t > now => format!("expires in {}", span_left(t - now)),
                Some(_) => "expiring now".to_owned(),
                None => "kept until deleted".to_owned(),
            }
            .into(),
            replaced_by: SharedString::from(e.replaced_by.to_string_lossy().as_ref()),
        })
        .collect();
    let u = snapshot.usage;
    window.set_recovery_usage(format!("{} version{} · {}", u.count, if u.count == 1 { "" } else { "s" }, human_bytes(u.bytes)).into());
    window.set_recovery_entries(ModelRc::new(VecModel::from(rows)));
}
