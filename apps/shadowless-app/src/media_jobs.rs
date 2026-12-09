//! Background picture/waveform/marker generation for the editor, separated from the worker loop so its
//! bounding and staleness rules are testable with a fake source (no sleeps, no Core, no ffmpeg).
//!
//! Rules (each covered by a test below):
//! * a job checks `obsolete()` before EVERY item, so an obsolete job costs at most the one item already in flight;
//! * at most `limit` jobs hold a slot at once; a job that is obsolete while waiting for a slot never starts;
//! * every result carries the request id (`generation`) it was produced for, and the UI applies results only when the id
//!   is current and the editor page is still showing (`editor_result_applies`).
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crate::worker::{EditorUpdate, THUMBS};

/// What the jobs need from Core (implemented by the real client and by test fakes).
pub trait MediaSource {
    fn thumbnail(&mut self, name: &str, at_ms: u64) -> io::Result<PathBuf>;
    fn waveform(&mut self, name: &str, stream: u32) -> io::Result<PathBuf>;
    fn markers(&mut self, name: &str) -> io::Result<Vec<(i64, String)>>;
}

pub struct SlotGuard(Arc<AtomicUsize>);

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Take one of `limit` slots. While none is free, `wait` runs between attempts; an obsolete job gives up instead.
pub fn acquire(slots: &Arc<AtomicUsize>, limit: usize, obsolete: &dyn Fn() -> bool, wait: &dyn Fn()) -> Option<SlotGuard> {
    loop {
        if slots.fetch_add(1, Ordering::SeqCst) < limit {
            return Some(SlotGuard(slots.clone()));
        }
        slots.fetch_sub(1, Ordering::SeqCst);
        if obsolete() {
            return None;
        }
        wait();
    }
}

pub struct ClipJob {
    pub name: String,
    pub duration_ms: u64,
    pub waves: Vec<u32>,
    pub generation: u64,
}

/// Overview pictures, markers, then one waveform per audio track.
pub fn run_clip_job(source: &mut dyn MediaSource, job: &ClipJob, obsolete: &dyn Fn() -> bool, push: &mut dyn FnMut(EditorUpdate)) {
    let generation = job.generation;
    for index in 0..THUMBS {
        if obsolete() {
            return;
        }
        let at_ms = job.duration_ms * (2 * index as u64 + 1) / (2 * THUMBS as u64);
        match source.thumbnail(&job.name, at_ms) {
            Ok(path) => push(EditorUpdate::Thumb { generation, index, path }),
            Err(_) => break, // a clip without decodable video: keep going with markers and waveforms
        }
    }
    if !obsolete() {
        if let Ok(rows) = source.markers(&job.name) {
            push(EditorUpdate::Markers { generation, rows });
        }
    }
    for (pos, stream) in job.waves.iter().enumerate() {
        if obsolete() {
            return;
        }
        if let Ok(path) = source.waveform(&job.name, *stream) {
            push(EditorUpdate::Wave { generation, pos, path });
        } // a failed waveform leaves that lane empty; other lanes still load
    }
}

/// Zoom-aware pictures for `[from_ms, to_ms]`, quantised to 100 ms so Core's cache is reused.
#[allow(clippy::too_many_arguments)]
pub fn run_detail_job(
    source: &mut dyn MediaSource,
    name: &str,
    clip: u64,
    generation: u64,
    from_ms: u64,
    to_ms: u64,
    count: usize,
    obsolete: &dyn Fn() -> bool,
    push: &mut dyn FnMut(EditorUpdate),
) {
    let step = to_ms.saturating_sub(from_ms) / count.max(1) as u64;
    for index in 0..count {
        if obsolete() {
            return;
        }
        let at_ms = (from_ms + step * index as u64 + step / 2) / 100 * 100;
        match source.thumbnail(name, at_ms) {
            Ok(path) => push(EditorUpdate::Detail { clip, generation, index, path }),
            Err(_) => return,
        }
    }
}

/// UI side: a result belongs to the editor only while the editor page is showing AND it carries the current request id
/// (a new open, even of the same clip, gets a new id).
pub fn editor_result_applies(page: &str, current: u64, got: u64) -> bool {
    page == "editor" && current == got
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    struct Fake {
        calls: RefCell<Vec<String>>,
        fail_thumbs: bool,
        fail_waves: bool,
        fail_markers: bool,
        /// Runs after each call (tests flip the "current request" from here to model a switch mid-job).
        after_call: Option<Box<dyn Fn(usize)>>,
    }
    impl Fake {
        fn note(&mut self, what: String) {
            self.calls.borrow_mut().push(what);
            let n = self.calls.borrow().len();
            if let Some(hook) = &self.after_call {
                hook(n);
            }
        }
    }
    impl MediaSource for Fake {
        fn thumbnail(&mut self, name: &str, at_ms: u64) -> io::Result<PathBuf> {
            self.note(format!("thumb {name} {at_ms}"));
            if self.fail_thumbs { Err(io::Error::other("no video")) } else { Ok(PathBuf::from(format!("{name}-{at_ms}.jpg"))) }
        }
        fn waveform(&mut self, name: &str, stream: u32) -> io::Result<PathBuf> {
            self.note(format!("wave {name} {stream}"));
            if self.fail_waves { Err(io::Error::other("ffmpeg")) } else { Ok(PathBuf::from(format!("{name}-{stream}.png"))) }
        }
        fn markers(&mut self, name: &str) -> io::Result<Vec<(i64, String)>> {
            self.note(format!("markers {name}"));
            if self.fail_markers { Err(io::Error::other("core")) } else { Ok(vec![(1000, "m".into())]) }
        }
    }

    fn job(name: &str, generation: u64) -> ClipJob {
        ClipJob { name: name.into(), duration_ms: 8000, waves: vec![1, 2], generation }
    }

    fn kinds(updates: &[EditorUpdate]) -> String {
        updates.iter().map(|u| match u {
            EditorUpdate::Thumb { .. } => 't',
            EditorUpdate::Markers { .. } => 'm',
            EditorUpdate::Wave { .. } => 'w',
            EditorUpdate::Detail { .. } => 'd',
            _ => '?',
        }).collect()
    }

    #[test]
    fn a_full_job_produces_every_item_in_order_tagged_with_its_request() {
        let (mut src, mut out) = (Fake::default(), Vec::new());
        run_clip_job(&mut src, &job("a.mp4", 7), &|| false, &mut |u| out.push(u));
        assert_eq!(kinds(&out), format!("{}mww", "t".repeat(THUMBS)));
        assert!(out.iter().all(|u| match u {
            EditorUpdate::Thumb { generation, .. } | EditorUpdate::Markers { generation, .. } | EditorUpdate::Wave { generation, .. } => *generation == 7,
            _ => false,
        }));
    }

    #[test]
    fn an_obsolete_job_never_calls_core_at_all() {
        let (mut src, mut out) = (Fake::default(), Vec::new());
        run_clip_job(&mut src, &job("a.mp4", 1), &|| true, &mut |u| out.push(u));
        assert!(src.calls.borrow().is_empty() && out.is_empty());
    }

    #[test]
    fn switching_mid_job_stops_the_expensive_work_not_just_the_results() {
        // Request 1 is current for exactly three Core calls, then the user switches (request 2 becomes current).
        let current = Rc::new(Cell::new(1u64));
        let mut src = Fake::default();
        let switch = current.clone();
        src.after_call = Some(Box::new(move |n| if n == 3 { switch.set(2) }));
        let mut out = Vec::new();
        run_clip_job(&mut src, &job("a.mp4", 1), &|| current.get() != 1, &mut |u| out.push(u));
        assert_eq!(src.calls.borrow().len(), 3, "calls after the switch must not happen: {:?}", src.calls.borrow());
        assert_eq!(kinds(&out), "ttt");
    }

    #[test]
    fn rapid_switching_costs_one_item_per_obsolete_job() {
        // Ten jobs queued back to back, only the last is current: the first nine make no calls.
        let current = Cell::new(10u64);
        let mut total = 0;
        for generation in 1..=10 {
            let mut src = Fake::default();
            run_clip_job(&mut src, &job("a.mp4", generation), &|| current.get() != generation, &mut |_| {});
            total += src.calls.borrow().len();
        }
        assert_eq!(total, THUMBS + 1 + 2);
    }

    #[test]
    fn failures_degrade_one_kind_without_stopping_the_others() {
        let mut out = Vec::new();
        run_clip_job(&mut Fake { fail_thumbs: true, ..Default::default() }, &job("a", 1), &|| false, &mut |u| out.push(u));
        assert_eq!(kinds(&out), "mww", "no pictures, markers and both waveforms still arrive");
        out.clear();
        run_clip_job(&mut Fake { fail_waves: true, ..Default::default() }, &job("a", 1), &|| false, &mut |u| out.push(u));
        assert_eq!(kinds(&out), format!("{}m", "t".repeat(THUMBS)));
        out.clear();
        run_clip_job(&mut Fake { fail_markers: true, ..Default::default() }, &job("a", 1), &|| false, &mut |u| out.push(u));
        assert_eq!(kinds(&out), format!("{}ww", "t".repeat(THUMBS)));
        let mut src = Fake { fail_thumbs: true, ..Default::default() };
        run_clip_job(&mut src, &job("a", 1), &|| false, &mut |_| {});
        assert_eq!(src.calls.borrow().iter().filter(|c| c.starts_with("thumb")).count(), 1, "stops after the first failed picture");
    }

    #[test]
    fn slots_are_bounded_released_and_a_waiting_obsolete_job_gives_up() {
        let slots = Arc::new(AtomicUsize::new(0));
        let a = acquire(&slots, 2, &|| false, &|| unreachable!()).unwrap();
        let b = acquire(&slots, 2, &|| false, &|| unreachable!()).unwrap();
        assert_eq!(slots.load(Ordering::SeqCst), 2);
        // Third: contended; obsolete -> gives up without waiting, budget unchanged.
        assert!(acquire(&slots, 2, &|| true, &|| unreachable!()).is_none());
        assert_eq!(slots.load(Ordering::SeqCst), 2);
        // Third again, not obsolete: waits until a slot is released (released from the wait hook: deterministic).
        let released = RefCell::new(Some(a));
        let c = acquire(&slots, 2, &|| false, &|| drop(released.borrow_mut().take())).unwrap();
        assert_eq!(slots.load(Ordering::SeqCst), 2);
        drop((b, c));
        assert_eq!(slots.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_panicking_job_still_releases_its_slot() {
        let slots = Arc::new(AtomicUsize::new(0));
        let s = slots.clone();
        let result = std::panic::catch_unwind(move || {
            let _guard = acquire(&s, 1, &|| false, &|| ()).unwrap();
            panic!("job failed");
        });
        assert!(result.is_err());
        assert_eq!(slots.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn teardown_marks_every_job_obsolete() {
        // Session::drop stores u64::MAX; a job for any real request id then stops before touching Core.
        let latest = std::sync::atomic::AtomicU64::new(5);
        let mut src = Fake::default();
        latest.store(u64::MAX, Ordering::SeqCst);
        run_clip_job(&mut src, &job("a", 5), &|| latest.load(Ordering::SeqCst) != 5, &mut |_| {});
        run_detail_job(&mut src, "a", 5, 1, 0, 8000, 6, &|| latest.load(Ordering::SeqCst) != 5, &mut |_| {});
        assert!(src.calls.borrow().is_empty());
    }

    #[test]
    fn detail_jobs_quantise_stop_on_failure_and_on_switch() {
        let mut out = Vec::new();
        let mut src = Fake::default();
        run_detail_job(&mut src, "a", 3, 9, 1000, 7000, 6, &|| false, &mut |u| out.push(u));
        assert_eq!(kinds(&out), "dddddd");
        assert!(src.calls.borrow().iter().all(|c| c.rsplit(' ').next().unwrap().parse::<u64>().unwrap() % 100 == 0));
        let current = Rc::new(Cell::new(9u64));
        let switch = current.clone();
        let mut src = Fake { after_call: Some(Box::new(move |n| if n == 2 { switch.set(10) })), ..Default::default() };
        run_detail_job(&mut src, "a", 3, 9, 0, 6000, 6, &|| current.get() != 9, &mut |_| {});
        assert_eq!(src.calls.borrow().len(), 2);
        let mut src = Fake { fail_thumbs: true, ..Default::default() };
        run_detail_job(&mut src, "a", 3, 9, 0, 6000, 6, &|| false, &mut |_| {});
        assert_eq!(src.calls.borrow().len(), 1);
    }

    #[test]
    fn results_apply_only_to_the_current_request_on_the_editor_page() {
        assert!(editor_result_applies("editor", 4, 4));
        assert!(!editor_result_applies("editor", 5, 4), "stale: another clip (or the same clip reopened) owns the editor");
        assert!(!editor_result_applies("library", 4, 4), "left the editor: nothing may be applied");
        assert!(!editor_result_applies("player", 4, 4));
        // Reopening the same clip: a new request id, so the older request's results are rejected.
        let first = 4;
        let reopened = first + 1;
        assert!(!editor_result_applies("editor", reopened, first));
    }

    use std::rc::Rc;
}
