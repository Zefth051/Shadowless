//! Working copy of the editor's markers (UI side). Persisting/embedding goes through Core (`markers`, chapters) once wired;
//! until then edits live only for the open clip. Pure helpers are unit-tested.
use crate::{EditorMarker, MainWindow};
use slint::{ComponentHandle, Model as _, ModelRc, VecModel};

pub fn sorted(mut v: Vec<(i32, String, bool)>) -> Vec<(i32, String, bool)> {
    v.sort_by_key(|m| m.0);
    v
}

/// Index of the nearest marker strictly after (step > 0) or before (step < 0) the playhead.
pub fn neighbour(markers: &[i32], playhead_ms: f32, step: i32) -> Option<usize> {
    let p = playhead_ms.round() as i32;
    let it = markers.iter().copied().enumerate();
    if step > 0 {
        it.filter(|(_, ms)| *ms > p + 1).min_by_key(|(_, ms)| *ms).map(|(i, _)| i)
    } else {
        it.filter(|(_, ms)| *ms < p - 1).max_by_key(|(_, ms)| *ms).map(|(i, _)| i)
    }
}

fn read(window: &MainWindow) -> Vec<(i32, String, bool)> {
    window.get_editor_markers().iter().map(|m| (m.ms, m.label.to_string(), m.auto)).collect()
}

fn write(window: &MainWindow, v: Vec<(i32, String, bool)>) {
    let rows = sorted(v).into_iter().map(|(ms, label, auto)| EditorMarker { ms, label: label.into(), auto }).collect::<Vec<_>>();
    window.set_editor_markers(ModelRc::new(VecModel::from(rows)));
}

pub fn set_from_core(window: &MainWindow, rows: Vec<(i64, String)>) {
    let v: Vec<_> = rows.into_iter().map(|(ms, label)| (ms.clamp(0, i32::MAX as i64) as i32, label, false)).collect();
    if !v.is_empty() { window.set_editor_markers_visible(true); } // a file that already carries chapters (also imported ones)
    write(window, v);
}

pub fn clear(window: &MainWindow) {
    write(window, vec![]);
    window.set_editor_embedded_chapters(-1);
}

pub fn connect(window: &MainWindow) {
    let weak = window.as_weak();
    window.on_add_marker(move |ms| {
        if let Some(w) = weak.upgrade() {
            let mut v = read(&w);
            let n = v.len() + 1;
            v.push((ms, format!("marker {n}"), false));
            write(&w, v);
        }
    });
    let weak = window.as_weak();
    window.on_rename_marker(move |i, label| {
        if let Some(w) = weak.upgrade() {
            let mut v = read(&w);
            if let Some(m) = v.get_mut(i as usize) { m.1 = label.to_string(); }
            write(&w, v);
        }
    });
    let weak = window.as_weak();
    window.on_delete_marker(move |i| {
        if let Some(w) = weak.upgrade() {
            let mut v = read(&w);
            if (i as usize) < v.len() { v.remove(i as usize); }
            write(&w, v);
        }
    });
    // Without the mpv feature there is no preview: playhead moves only.
    #[cfg(not(feature = "mpv"))]
    {
        let weak = window.as_weak();
        window.on_step_seek(move |delta| {
            if let Some(w) = weak.upgrade() {
                let end = w.get_editor_duration_ms() as f32;
                w.set_editor_playhead_ms((w.get_editor_playhead_ms() + delta).clamp(0.0, end));
            }
        });
        window.on_toggle_play(|| {});
        window.on_seek_editor(|_| {});
    }
    let weak = window.as_weak();
    window.on_navigate_marker(move |step| {
        if let Some(w) = weak.upgrade() {
            let v = read(&w);
            let ms: Vec<i32> = v.iter().map(|m| m.0).collect();
            if let Some(i) = neighbour(&ms, w.get_editor_playhead_ms(), step) {
                w.set_editor_playhead_ms(ms[i] as f32);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn neighbours() {
        let m = [1000, 5000, 9000];
        assert_eq!(neighbour(&m, 5000.0, 1), Some(2));
        assert_eq!(neighbour(&m, 5000.0, -1), Some(0));
        assert_eq!(neighbour(&m, 9500.0, 1), None);
        assert_eq!(neighbour(&m, 0.0, -1), None);
    }
    #[test]
    fn sorts_by_time() {
        let v = sorted(vec![(3, "c".into(), false), (1, "a".into(), true)]);
        assert_eq!(v[0].0, 1);
    }
}
