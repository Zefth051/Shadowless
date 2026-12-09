//! Recovery history: real Core data (size, expiry, usage) formatted for the panel.
use crate::worker::RecoverySnapshot;
use crate::{MainWindow, RecoveryEntry};
use slint::{Model, ModelRc, SharedString, VecModel};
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
            duration: "".into(),
            thumb: slint::Image::default(),
            has_thumb: false,
        })
        .map(|mut row| {
            apply_cached(&mut row);
            row
        })
        .collect();
    let u = snapshot.usage;
    window.set_recovery_usage(format!("{} version{} · {}", u.count, if u.count == 1 { "" } else { "s" }, human_bytes(u.bytes)).into());
    // Cached previews belong to versions that still exist: drop the rest so the cache stays bounded by the list.
    PREVIEWS.with(|p| p.borrow_mut().retain(|id, _| rows.iter().any(|r| r.id == id.as_str())));
    window.set_recovery_entries(ModelRc::new(VecModel::from(rows)));
    window.invoke_recovery_previews_wanted();
}

thread_local! {
    /// Version id -> (duration text, picture). A stored version never changes, so an entry is valid until the version is gone.
    static PREVIEWS: std::cell::RefCell<std::collections::HashMap<String, (String, Option<slint::Image>)>> = std::cell::RefCell::new(std::collections::HashMap::new());
}

fn apply_cached(row: &mut RecoveryEntry) {
    PREVIEWS.with(|p| {
        if let Some((duration, image)) = p.borrow().get(row.id.as_str()) {
            row.duration = duration.as_str().into();
            if let Some(image) = image { row.thumb = image.clone(); row.has_thumb = true; }
        }
    });
}

/// Versions of the open list that have no preview yet (at most 12 per request).
pub fn wanted(window: &MainWindow) -> Vec<String> {
    let model = window.get_recovery_entries();
    (0..model.row_count())
        .filter_map(|i| model.row_data(i))
        .filter(|row| PREVIEWS.with(|p| !p.borrow().contains_key(row.id.as_str())))
        .map(|row| row.id.to_string())
        .take(12)
        .collect()
}

pub fn preview_arrived(window: &MainWindow, id: &str, duration_ms: Option<u64>, thumb: Option<std::path::PathBuf>) {
    let duration = duration_ms.map(crate::format_duration).unwrap_or_default();
    let image = thumb.and_then(|p| slint::Image::load_from_path(&p).ok());
    let model = window.get_recovery_entries();
    // A late result for a version that is no longer listed (deleted/restored meanwhile) is dropped, never cached.
    if !(0..model.row_count()).any(|i| model.row_data(i).is_some_and(|r| r.id == id)) { return; }
    PREVIEWS.with(|p| { p.borrow_mut().insert(id.to_owned(), (duration, image)); });
    if let Some(model) = model.as_any().downcast_ref::<VecModel<RecoveryEntry>>() {
        for i in 0..model.row_count() {
            if let Some(mut row) = model.row_data(i) {
                if row.id == id { apply_cached(&mut row); model.set_row_data(i, row); break; }
            }
        }
    }
}
