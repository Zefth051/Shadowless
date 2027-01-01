//! Background picture/waveform/marker generation for the editor, separated from the worker loop so its
//! bounding and staleness rules are testable with a fake source (no sleeps, no Core, no ffmpeg).
//!
//! Rules (each covered by a test below):
//! * a job checks `obsolete()` before EVERY item, so an obsolete job costs at most the one item already in flight;
//! * at most `limit` jobs hold a slot at once; a job that is obsolete while waiting for a slot never starts;
//! * thumbnail calls share one gate, and Core-busy replies are retried within a per-item budget;
//! * every result carries the request id (`generation`) it was produced for, and the UI applies results only when the id
//!   is current and the editor page is still showing (`editor_result_applies`).
use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::worker::EditorUpdate;

/// What the jobs need from Core (implemented by the real client and by test fakes).
pub trait MediaSource {
    fn thumbnail(&mut self, name: &str, at_ms: u64) -> io::Result<PathBuf>;
    fn waveform(&mut self, name: &str, stream: u32) -> io::Result<PathBuf>;
    fn markers(&mut self, name: &str) -> io::Result<Vec<(i64, String)>>;
    /// Clip length in ms (gallery metadata).
    fn duration_ms(&mut self, name: &str) -> io::Result<u64>;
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

/// Core answers `err busy <text>` when the worker slot of that media kind is taken; the client turns that structured
/// code into `ErrorKind::WouldBlock` (the wording is no longer part of the contract).
pub fn is_busy(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock
}

#[derive(Clone, Copy)]
pub enum Priority {
    Editor,
    Gallery,
}

const MAX_GALLERY_PENDING: usize = 12;
const CANCEL_POLL: Duration = Duration::from_millis(10);

/// Serialises thumbnail RPCs from all connections in the app.
pub struct ThumbGate {
    state: Mutex<GateState>,
}

#[derive(Default)]
struct GateState {
    held: bool,
    next_ticket: u64,
    editor: VecDeque<u64>,
    gallery: VecDeque<u64>,
}

impl GateState {
    fn queue(&mut self, priority: Priority) -> &mut VecDeque<u64> {
        match priority {
            Priority::Editor => &mut self.editor,
            Priority::Gallery => &mut self.gallery,
        }
    }
}

impl ThumbGate {
    fn new() -> Self {
        Self { state: Mutex::default() }
    }

    /// Use this gate for both editor and gallery thumbnail RPCs.
    pub fn shared() -> &'static Self {
        static GATE: LazyLock<ThumbGate> = LazyLock::new(ThumbGate::new);
        &GATE
    }

    /// Hold the guard for one RPC. Returns `None` if the request is obsolete or evicted.
    /// Editor waiters go first, followed by the newest of up to 12 pending gallery requests.
    /// `wait` runs between checks with the mutex unlocked.
    pub fn acquire(
        &self,
        priority: Priority,
        obsolete: &dyn Fn() -> bool,
        wait: &dyn Fn(),
    ) -> Option<GateGuard<'_>> {
        if obsolete() {
            return None;
        }
        let ticket = {
            let mut state = self.state.lock().unwrap();
            let ticket = state.next_ticket;
            state.next_ticket = ticket.wrapping_add(1);
            match priority {
                Priority::Editor => state.editor.push_back(ticket),
                Priority::Gallery => {
                    if state.gallery.len() == MAX_GALLERY_PENDING {
                        state.gallery.pop_back();
                    }
                    state.gallery.push_front(ticket);
                }
            }
            ticket
        };
        let mut pending = PendingThumb { gate: self, priority, ticket: Some(ticket) };

        while !obsolete() {
            {
                let mut state = self.state.lock().unwrap();
                if !state.held && state.editor.front().or(state.gallery.front()) == Some(&ticket) {
                    state.queue(priority).pop_front();
                    state.held = true;
                    pending.ticket = None;
                    drop(state);
                    let guard = GateGuard(self);
                    return (!obsolete()).then_some(guard);
                }
                if !state.queue(priority).contains(&ticket) {
                    return None;
                }
            }
            wait();
        }
        None
    }
}

struct PendingThumb<'a> {
    gate: &'a ThumbGate,
    priority: Priority,
    ticket: Option<u64>,
}

impl Drop for PendingThumb<'_> {
    fn drop(&mut self) {
        if let Some(ticket) = self.ticket {
            self.gate.state.lock().unwrap().queue(self.priority).retain(|queued| *queued != ticket);
        }
    }
}

pub struct GateGuard<'a>(&'a ThumbGate);

impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().held = false;
    }
}

/// Clips being replaced by a running export, by job. Windows refuses to replace a file that anything still has open, so
/// the player lets go of such a clip and picture/waveform jobs leave it alone.
static REPLACING: Mutex<Vec<(u64, String)>> = Mutex::new(Vec::new());

pub fn replace_started(job: u64, name: &str) {
    REPLACING.lock().unwrap_or_else(|e| e.into_inner()).push((job, name.to_owned()));
}

pub fn replace_ended(job: u64) {
    REPLACING.lock().unwrap_or_else(|e| e.into_inner()).retain(|(id, _)| *id != job);
}

/// `clip` is a library name.
pub fn being_replaced(clip: &str) -> bool {
    REPLACING.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|(_, name)| name == clip)
}

struct JobContext<'a> {
    gate: &'a ThumbGate,
    obsolete: &'a dyn Fn() -> bool,
    wait: &'a dyn Fn(Duration),
}

impl JobContext<'_> {
    /// `None` means the job stopped. A busy error after five attempts skips the item.
    fn retry_busy<T>(&self, name: &str, mut request: impl FnMut() -> Option<io::Result<T>>) -> Option<io::Result<T>> {
        // Stop instead of waiting: the export can take minutes and this job holds a slot.
        if being_replaced(name) {
            return None;
        }
        // Four waits for five total attempts.
        for delay_ms in [40, 80, 160, 320] {
            if (self.obsolete)() {
                return None;
            }
            let result = request()?;
            if !matches!(&result, Err(error) if is_busy(error)) {
                return Some(result);
            }
            if (self.obsolete)() {
                return None;
            }
            (self.wait)(Duration::from_millis(delay_ms));
        }
        if (self.obsolete)() {
            return None;
        }
        request()
    }

    fn thumbnail(&self, source: &mut dyn MediaSource, name: &str, at_ms: u64) -> Option<io::Result<PathBuf>> {
        self.thumbnail_with(Priority::Editor, source, name, at_ms)
    }

    fn thumbnail_with(&self, priority: Priority, source: &mut dyn MediaSource, name: &str, at_ms: u64) -> Option<io::Result<PathBuf>> {
        self.retry_busy(name, || {
            let _guard = self.gate.acquire(priority, self.obsolete, &|| (self.wait)(CANCEL_POLL))?;
            // Release the gate before a busy backoff so queued requests can proceed.
            Some(source.thumbnail(name, at_ms))
        })
    }
}

fn sleep_while_current(delay: Duration, obsolete: &dyn Fn() -> bool) {
    let deadline = Instant::now() + delay;
    while !obsolete() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(remaining.min(CANCEL_POLL));
    }
}

pub struct ClipJob {
    pub name: String,
    pub duration_ms: u64,
    pub waves: Vec<u32>,
    pub generation: u64,
    /// Overview pictures to take (see `worker::overview_thumbs`).
    pub thumbs: usize,
}

/// Overview pictures, markers, then one waveform per audio track.
pub fn run_clip_job(source: &mut dyn MediaSource, job: &ClipJob, obsolete: &dyn Fn() -> bool, push: &mut dyn FnMut(EditorUpdate)) {
    let wait = |delay| sleep_while_current(delay, obsolete);
    let context = JobContext { gate: ThumbGate::shared(), obsolete, wait: &wait };
    run_clip_job_with(source, job, &context, push);
}

fn run_clip_job_with(source: &mut dyn MediaSource, job: &ClipJob, context: &JobContext<'_>, push: &mut dyn FnMut(EditorUpdate)) {
    let generation = job.generation;
    for index in 0..job.thumbs {
        let at_ms = job.duration_ms * (2 * index as u64 + 1) / (2 * job.thumbs as u64);
        let Some(result) = context.thumbnail(source, &job.name, at_ms) else { return };
        match result {
            Ok(path) => push(EditorUpdate::Thumb { generation, index, path }),
            Err(error) if is_busy(&error) => continue,
            Err(_) => break, // a clip without decodable video: keep going with markers and waveforms
        }
    }
    let Some(markers) = context.retry_busy(&job.name, || Some(source.markers(&job.name))) else { return };
    if let Ok(rows) = markers {
        push(EditorUpdate::Markers { generation, rows });
    }
    for (pos, stream) in job.waves.iter().enumerate() {
        let Some(wave) = context.retry_busy(&job.name, || Some(source.waveform(&job.name, *stream))) else { return };
        if let Ok(path) = wave {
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
    let wait = |delay| sleep_while_current(delay, obsolete);
    let context = JobContext { gate: ThumbGate::shared(), obsolete, wait: &wait };
    run_detail_job_with(source, name, clip, generation, from_ms, to_ms, count, &context, push);
}

#[allow(clippy::too_many_arguments)]
fn run_detail_job_with(
    source: &mut dyn MediaSource,
    name: &str,
    clip: u64,
    generation: u64,
    from_ms: u64,
    to_ms: u64,
    count: usize,
    context: &JobContext<'_>,
    push: &mut dyn FnMut(EditorUpdate),
) {
    let step = to_ms.saturating_sub(from_ms) / count.max(1) as u64;
    for index in 0..count {
        let at_ms = (from_ms + step * index as u64 + step / 2) / 100 * 100;
        let Some(result) = context.thumbnail(source, name, at_ms) else { return };
        match result {
            Ok(path) => push(EditorUpdate::Detail { clip, generation, index, path }),
            Err(error) if is_busy(&error) => continue,
            Err(_) => return,
        }
    }
}

/// UI side: a result belongs to the editor only while the editor page is showing AND it carries the current request id
/// (a new open, even of the same clip, gets a new id).
pub fn editor_result_applies(page: &str, current: u64, got: u64) -> bool {
    page == "editor" && current == got
}

/// Metadata for the editor gallery: duration and one picture per clip, for the names currently visible.
pub struct GalleryJob {
    /// `(clip name, opaque tag)`: the tag (the clip identity at request time) is echoed back so the UI can drop a result
    /// whose clip was replaced while the job ran.
    pub names: Vec<(String, String)>,
    pub generation: u64,
}

/// Where in the clip the gallery picture is taken (a bit in, so intros/black frames are skipped).
pub fn gallery_picture_at(duration_ms: u64) -> u64 {
    duration_ms / 10
}

/// Lower priority than the editor: pictures go through the shared gate as `Priority::Gallery`, items are produced one at a time
/// and the job stops before the next item as soon as it is obsolete. A clip that cannot be read still produces an (empty) item
/// so the UI marks it as tried and never asks again.
pub fn run_gallery_job(source: &mut dyn MediaSource, job: &GalleryJob, obsolete: &dyn Fn() -> bool, push: &mut dyn FnMut(EditorUpdate)) {
    let wait = |delay| sleep_while_current(delay, obsolete);
    let context = JobContext { gate: ThumbGate::shared(), obsolete, wait: &wait };
    run_gallery_job_with(source, job, &context, push);
}

fn run_gallery_job_with(source: &mut dyn MediaSource, job: &GalleryJob, context: &JobContext<'_>, push: &mut dyn FnMut(EditorUpdate)) {
    for (name, tag) in &job.names {
        if (context.obsolete)() {
            return;
        }
        if being_replaced(name) {
            continue; // not marked as tried: the next request reads the new file
        }
        let Some(duration) = context.retry_busy(name, || Some(source.duration_ms(name))) else { return };
        let duration_ms = duration.ok();
        let mut thumb = None;
        if let Some(duration_ms) = duration_ms {
            let Some(result) = context.thumbnail_with(Priority::Gallery, source, name, gallery_picture_at(duration_ms)) else { return };
            thumb = result.ok();
        }
        push(EditorUpdate::GalleryItem { generation: job.generation, name: name.clone(), tag: tag.clone(), duration_ms, thumb });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::THUMBS;
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    struct Fake {
        calls: RefCell<Vec<String>>,
        busy_thumbs: usize,
        busy_waves: usize,
        busy_markers: usize,
        busy_probes: usize,
        fail_durations: bool,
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

        fn reply<T>(busy: &mut usize, message: &str, make_result: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
            if *busy == 0 {
                make_result()
            } else {
                *busy -= 1;
                Err(io::Error::new(io::ErrorKind::WouldBlock, message.to_owned()))
            }
        }
    }
    impl MediaSource for Fake {
        fn thumbnail(&mut self, name: &str, at_ms: u64) -> io::Result<PathBuf> {
            self.note(format!("thumb {name} {at_ms}"));
            Self::reply(&mut self.busy_thumbs, "A thumbnail is already being generated", || {
                if self.fail_thumbs { Err(io::Error::other("no video")) } else { Ok(PathBuf::from(format!("{name}-{at_ms}.jpg"))) }
            })
        }
        fn waveform(&mut self, name: &str, stream: u32) -> io::Result<PathBuf> {
            self.note(format!("wave {name} {stream}"));
            Self::reply(&mut self.busy_waves, "A waveform is already being generated", || {
                if self.fail_waves { Err(io::Error::other("ffmpeg")) } else { Ok(PathBuf::from(format!("{name}-{stream}.png"))) }
            })
        }
        fn duration_ms(&mut self, name: &str) -> io::Result<u64> {
            self.note(format!("duration {name}"));
            Self::reply(&mut self.busy_probes, "A probe is already running", || {
                if self.fail_durations { Err(io::Error::other("unreadable")) } else { Ok(20_000) }
            })
        }
        fn markers(&mut self, name: &str) -> io::Result<Vec<(i64, String)>> {
            self.note(format!("markers {name}"));
            Self::reply(&mut self.busy_markers, "A marker request is already running", || {
                if self.fail_markers { Err(io::Error::other("core")) } else { Ok(vec![(1000, "m".into())]) }
            })
        }
    }

    fn job(name: &str, generation: u64) -> ClipJob {
        ClipJob { name: name.into(), duration_ms: 8000, waves: vec![1, 2], generation, thumbs: THUMBS }
    }

    fn run_clip_without_wait(source: &mut Fake, job: &ClipJob, obsolete: &dyn Fn() -> bool, push: &mut dyn FnMut(EditorUpdate)) {
        let gate = ThumbGate::new();
        let context = JobContext { gate: &gate, obsolete, wait: &|delay| panic!("unexpected wait of {delay:?}") };
        run_clip_job_with(source, job, &context, push);
    }

    #[allow(clippy::too_many_arguments)]
    fn run_detail_without_wait(
        source: &mut Fake,
        name: &str,
        clip: u64,
        generation: u64,
        from_ms: u64,
        to_ms: u64,
        count: usize,
        obsolete: &dyn Fn() -> bool,
        push: &mut dyn FnMut(EditorUpdate),
    ) {
        let gate = ThumbGate::new();
        let context = JobContext { gate: &gate, obsolete, wait: &|delay| panic!("unexpected wait of {delay:?}") };
        run_detail_job_with(source, name, clip, generation, from_ms, to_ms, count, &context, push);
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
        run_clip_without_wait(&mut src, &job("a.mp4", 7), &|| false, &mut |u| out.push(u));
        assert_eq!(kinds(&out), format!("{}mww", "t".repeat(THUMBS)));
        assert!(out.iter().all(|u| match u {
            EditorUpdate::Thumb { generation, .. } | EditorUpdate::Markers { generation, .. } | EditorUpdate::Wave { generation, .. } => *generation == 7,
            _ => false,
        }));
    }

    #[test]
    fn busy_replies_are_retried_and_results_keep_their_request_id() {
        let mut src = Fake { busy_thumbs: 1, busy_waves: 1, busy_markers: 1, ..Default::default() };
        let mut out = Vec::new();
        let waits = RefCell::new(Vec::new());
        let context = JobContext {
            gate: &ThumbGate::new(),
            obsolete: &|| false,
            wait: &|delay| waits.borrow_mut().push(delay.as_millis()),
        };
        run_clip_job_with(&mut src, &job("a.mp4", 7), &context, &mut |u| out.push(u));
        assert_eq!(kinds(&out), format!("{}mww", "t".repeat(THUMBS)));
        assert_eq!(*waits.borrow(), [40, 40, 40]);
        assert_eq!(src.calls.borrow().len(), THUMBS + 6);
        assert!(out.iter().all(|u| match u {
            EditorUpdate::Thumb { generation, .. } | EditorUpdate::Markers { generation, .. } | EditorUpdate::Wave { generation, .. } => *generation == 7,
            _ => false,
        }));
    }

    #[test]
    fn each_busy_item_has_five_attempts_and_does_not_block_later_items() {
        let mut src = Fake { busy_thumbs: 5, busy_waves: 5, busy_markers: 5, ..Default::default() };
        let waits = RefCell::new(Vec::new());
        let context = JobContext {
            gate: &ThumbGate::new(),
            obsolete: &|| false,
            wait: &|delay| waits.borrow_mut().push(delay.as_millis()),
        };
        let mut out = Vec::new();
        run_clip_job_with(&mut src, &job("a", 7), &context, &mut |u| out.push(u));

        let calls = src.calls.borrow();
        assert!(calls[0].starts_with("thumb a "));
        for request in [calls[0].as_str(), "markers a", "wave a 1"] {
            assert_eq!(calls.iter().filter(|call| call.as_str() == request).count(), 5, "{request}");
        }
        assert_eq!(*waits.borrow(), [40, 80, 160, 320].repeat(3));
        assert_eq!(kinds(&out), format!("{}w", "t".repeat(THUMBS - 1)));
        assert!(matches!(out.first(), Some(EditorUpdate::Thumb { index: 1, .. })));
        assert!(matches!(out.last(), Some(EditorUpdate::Wave { pos: 1, .. })));
    }

    #[test]
    fn switching_during_backoff_stops_before_the_next_attempt() {
        let gate = ThumbGate::new();
        let obsolete = Cell::new(false);
        let context = JobContext {
            gate: &gate,
            obsolete: &|| obsolete.get(),
            wait: &|delay| {
                assert_eq!(delay, Duration::from_millis(40));
                // Backoff holds no thumbnail slot.
                let _gallery = gate.acquire(Priority::Gallery, &|| false, &|| unreachable!()).unwrap();
                obsolete.set(true);
            },
        };
        let mut src = Fake { busy_thumbs: 5, ..Default::default() };
        run_clip_job_with(&mut src, &job("a", 1), &context, &mut |_| unreachable!());
        assert!(obsolete.get());
        assert_eq!(src.calls.borrow().len(), 1);
    }

    #[test]
    fn busy_detail_thumbnail_skips_one_index_and_preserves_both_ids() {
        let waits = RefCell::new(Vec::new());
        let context = JobContext {
            gate: &ThumbGate::new(),
            obsolete: &|| false,
            wait: &|delay| waits.borrow_mut().push(delay.as_millis()),
        };
        let mut src = Fake { busy_thumbs: 5, ..Default::default() };
        let mut out = Vec::new();
        run_detail_job_with(&mut src, "a", 3, 9, 0, 3000, 3, &context, &mut |u| out.push(u));

        assert_eq!(*waits.borrow(), [40, 80, 160, 320]);
        let calls = src.calls.borrow();
        assert_eq!(calls[..5], ["thumb a 500"; 5]);
        assert_eq!(calls[5..], ["thumb a 1500", "thumb a 2500"]);
        assert!(matches!(out.as_slice(), [
            EditorUpdate::Detail { clip: 3, generation: 9, index: 1, .. },
            EditorUpdate::Detail { clip: 3, generation: 9, index: 2, .. },
        ]));
    }

    #[test]
    fn jobs_leave_a_clip_alone_while_it_is_being_replaced() {
        replace_started(41, "replaced.mp4");
        assert!(being_replaced("replaced.mp4") && !being_replaced("Game/replaced.mp4"));
        let (mut src, mut out) = (Fake::default(), Vec::new());
        run_clip_without_wait(&mut src, &job("replaced.mp4", 7), &|| false, &mut |u| out.push(u));
        assert!(src.calls.borrow().is_empty() && out.is_empty());

        // The gallery goes on with the other clips.
        let gallery = GalleryJob { names: vec![("replaced.mp4".into(), "1".into()), ("Game/replaced.mp4".into(), "2".into())], generation: 3 };
        let gate = ThumbGate::new();
        let context = JobContext { gate: &gate, obsolete: &|| false, wait: &|_| unreachable!() };
        run_gallery_job_with(&mut src, &gallery, &context, &mut |u| out.push(u));
        assert!(matches!(out.as_slice(), [EditorUpdate::GalleryItem { name, .. }] if name == "Game/replaced.mp4"));
        replace_ended(41);
        assert!(!being_replaced("replaced.mp4"));
    }

    #[test]
    fn an_obsolete_job_never_calls_core_at_all() {
        let (mut src, mut out) = (Fake::default(), Vec::new());
        run_clip_without_wait(&mut src, &job("a.mp4", 1), &|| true, &mut |u| out.push(u));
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
        run_clip_without_wait(&mut src, &job("a.mp4", 1), &|| current.get() != 1, &mut |u| out.push(u));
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
            run_clip_without_wait(&mut src, &job("a.mp4", generation), &|| current.get() != generation, &mut |_| {});
            total += src.calls.borrow().len();
        }
        assert_eq!(total, THUMBS + 1 + 2);
    }

    #[test]
    fn failures_degrade_one_kind_without_stopping_the_others() {
        let mut out = Vec::new();
        run_clip_without_wait(&mut Fake { fail_thumbs: true, ..Default::default() }, &job("a", 1), &|| false, &mut |u| out.push(u));
        assert_eq!(kinds(&out), "mww", "no pictures, markers and both waveforms still arrive");
        out.clear();
        run_clip_without_wait(&mut Fake { fail_waves: true, ..Default::default() }, &job("a", 1), &|| false, &mut |u| out.push(u));
        assert_eq!(kinds(&out), format!("{}m", "t".repeat(THUMBS)));
        out.clear();
        run_clip_without_wait(&mut Fake { fail_markers: true, ..Default::default() }, &job("a", 1), &|| false, &mut |u| out.push(u));
        assert_eq!(kinds(&out), format!("{}ww", "t".repeat(THUMBS)));
        let mut src = Fake { fail_thumbs: true, ..Default::default() };
        run_clip_without_wait(&mut src, &job("a", 1), &|| false, &mut |_| {});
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
    fn editor_waiter_gets_the_gate_before_an_earlier_gallery_waiter() {
        let gate = ThumbGate::new();
        let active = RefCell::new(gate.acquire(Priority::Gallery, &|| false, &|| unreachable!()));
        let order = RefCell::new(Vec::new());
        let _gallery = gate.acquire(Priority::Gallery, &|| false, &|| {
            // The gallery request is already queued when the editor joins. Release the
            // active request from the editor's wait hook, with both waiters pending.
            let _editor = gate.acquire(Priority::Editor, &|| false, &|| {
                drop(active.borrow_mut().take().expect("editor should wait only once"));
            }).unwrap();
            order.borrow_mut().push("editor");
        }).unwrap();
        order.borrow_mut().push("gallery");
        assert_eq!(*order.borrow(), ["editor", "gallery"]);
    }

    #[test]
    fn the_thirteenth_pending_gallery_request_evicts_the_oldest() {
        fn enqueue<'a>(gate: &'a ThumbGate, active: &RefCell<Option<GateGuard<'a>>>, index: usize, served: &RefCell<Vec<usize>>) {
            let waited = Cell::new(false);
            let guard = gate.acquire(Priority::Gallery, &|| false, &|| {
                assert!(!waited.replace(true), "each waiter should progress after one wait");
                if index < 12 {
                    enqueue(gate, active, index + 1, served);
                } else {
                    assert_eq!(gate.state.lock().unwrap().gallery.len(), 12);
                    drop(active.borrow_mut().take().unwrap());
                }
            });
            if guard.is_some() {
                served.borrow_mut().push(index);
            }
        }

        let gate = ThumbGate::new();
        let active = RefCell::new(gate.acquire(Priority::Editor, &|| false, &|| unreachable!()));
        let served = RefCell::new(Vec::new());
        enqueue(&gate, &active, 0, &served);
        assert_eq!(*served.borrow(), (1..=12).rev().collect::<Vec<_>>());
    }

    #[test]
    fn an_obsolete_gallery_waiter_leaves_the_queue() {
        let gate = ThumbGate::new();
        let _active = gate.acquire(Priority::Editor, &|| false, &|| unreachable!()).unwrap();
        let obsolete = Cell::new(false);
        let waiting = gate.acquire(Priority::Gallery, &|| obsolete.get(), &|| {
            assert!(!obsolete.replace(true), "obsolete waiter should give up");
        });
        assert!(waiting.is_none());
        assert!(obsolete.get());
        assert!(gate.state.lock().unwrap().gallery.is_empty());
    }

    #[test]
    fn panic_releases_the_gate_and_removes_a_panicking_waiter() {
        let gate = ThumbGate::new();
        let holder = gate.acquire(Priority::Gallery, &|| false, &|| unreachable!()).unwrap();
        let waiting = std::panic::catch_unwind(|| {
            gate.acquire(Priority::Editor, &|| false, &|| panic!("waiting failed"));
        });
        assert!(waiting.is_err());
        assert!(gate.state.lock().unwrap().editor.is_empty());
        drop(holder);

        let active = std::panic::catch_unwind(|| {
            let _active = gate.acquire(Priority::Gallery, &|| false, &|| unreachable!()).unwrap();
            panic!("thumbnail failed");
        });
        assert!(active.is_err());
        assert!(gate.acquire(Priority::Gallery, &|| false, &|| unreachable!()).is_some());
    }

    #[test]
    fn teardown_marks_every_job_obsolete() {
        // Session::drop stores u64::MAX; a job for any real request id then stops before touching Core.
        let latest = std::sync::atomic::AtomicU64::new(5);
        let mut src = Fake::default();
        latest.store(u64::MAX, Ordering::SeqCst);
        run_clip_without_wait(&mut src, &job("a", 5), &|| latest.load(Ordering::SeqCst) != 5, &mut |_| {});
        run_detail_without_wait(&mut src, "a", 5, 1, 0, 8000, 6, &|| latest.load(Ordering::SeqCst) != 5, &mut |_| {});
        assert!(src.calls.borrow().is_empty());
    }

    #[test]
    fn detail_jobs_quantise_stop_on_failure_and_on_switch() {
        let mut out = Vec::new();
        let mut src = Fake::default();
        run_detail_without_wait(&mut src, "a", 3, 9, 1000, 7000, 6, &|| false, &mut |u| out.push(u));
        assert_eq!(kinds(&out), "dddddd");
        assert!(src.calls.borrow().iter().all(|c| c.rsplit(' ').next().unwrap().parse::<u64>().unwrap() % 100 == 0));
        let current = Rc::new(Cell::new(9u64));
        let switch = current.clone();
        let mut src = Fake { after_call: Some(Box::new(move |n| if n == 2 { switch.set(10) })), ..Default::default() };
        run_detail_without_wait(&mut src, "a", 3, 9, 0, 6000, 6, &|| current.get() != 9, &mut |_| {});
        assert_eq!(src.calls.borrow().len(), 2);
        let mut src = Fake { fail_thumbs: true, ..Default::default() };
        run_detail_without_wait(&mut src, "a", 3, 9, 0, 6000, 6, &|| false, &mut |_| {});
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

    // ---- gallery metadata ----
    fn gallery(names: &[&str], generation: u64) -> GalleryJob {
        GalleryJob { names: names.iter().map(|n| ((*n).to_owned(), format!("id-{n}"))).collect(), generation }
    }
    fn run_gallery(source: &mut Fake, job: &GalleryJob, obsolete: &dyn Fn() -> bool, waits: &RefCell<Vec<Duration>>) -> Vec<EditorUpdate> {
        let gate = ThumbGate::new();
        let wait = |d: Duration| waits.borrow_mut().push(d);
        let context = JobContext { gate: &gate, obsolete, wait: &wait };
        let mut out = Vec::new();
        run_gallery_job_with(source, job, &context, &mut |u| out.push(u));
        out
    }
    fn items(out: &[EditorUpdate]) -> Vec<(String, Option<u64>, bool, u64)> {
        out.iter().filter_map(|u| match u { EditorUpdate::GalleryItem { name, tag, duration_ms, thumb, generation } => { assert_eq!(*tag, format!("id-{name}"), "the request's tag is echoed back"); Some((name.clone(), *duration_ms, thumb.is_some(), *generation)) }, _ => None }).collect()
    }

    #[test]
    fn gallery_identity_mismatch_retry_delivers_thumb() {
        let mut source = Fake::default();
        // Initial request carried an older tag; when the clip's identity settles to `settled-id`,
        // a retry with the new tag and bumped generation delivers the thumbnail cleanly.
        let first = GalleryJob { names: vec![("trimmed.mkv".into(), "old-id".into())], generation: 1 };
        let out1 = run_gallery(&mut source, &first, &|| false, &RefCell::new(vec![]));
        assert!(matches!(out1.last(), Some(EditorUpdate::GalleryItem { tag, thumb: Some(_), generation: 1, .. }) if tag == "old-id"));

        let retry = GalleryJob { names: vec![("trimmed.mkv".into(), "settled-id".into())], generation: 2 };
        let out2 = run_gallery(&mut source, &retry, &|| false, &RefCell::new(vec![]));
        assert!(matches!(out2.last(), Some(EditorUpdate::GalleryItem { tag, thumb: Some(_), generation: 2, .. }) if tag == "settled-id"));
    }

    #[test]
    fn a_gallery_job_yields_duration_and_picture_per_clip_in_order_tagged_with_its_request() {
        let mut source = Fake::default();
        let out = run_gallery(&mut source, &gallery(&["a.mp4", "g/b.mp4"], 7), &|| false, &RefCell::new(vec![]));
        assert_eq!(items(&out), vec![("a.mp4".into(), Some(20_000), true, 7), ("g/b.mp4".into(), Some(20_000), true, 7)]);
        // the picture is taken 10 % into the clip
        assert_eq!(*source.calls.borrow(), vec!["duration a.mp4", "thumb a.mp4 2000", "duration g/b.mp4", "thumb g/b.mp4 2000"]);
    }

    #[test]
    fn an_obsolete_gallery_job_makes_no_calls_and_a_mid_job_switch_stops_before_the_next_clip() {
        let mut source = Fake::default();
        assert!(run_gallery(&mut source, &gallery(&["a", "b"], 1), &|| true, &RefCell::new(vec![])).is_empty());
        assert!(source.calls.borrow().is_empty());

        let calls = std::rc::Rc::new(Cell::new(0usize));
        let seen = calls.clone();
        let mut source = Fake { after_call: Some(Box::new(move |n| seen.set(n))), ..Fake::default() };
        let out = run_gallery(&mut source, &gallery(&["a", "b", "c"], 1), &|| calls.get() >= 2, &RefCell::new(vec![]));
        // duration + thumbnail of `a` happened; `b` never started
        assert_eq!(items(&out).len(), 1);
        assert_eq!(source.calls.borrow().len(), 2);
    }

    #[test]
    fn an_unreadable_clip_still_yields_an_empty_item_and_later_clips_continue() {
        let mut source = Fake { fail_durations: true, ..Fake::default() };
        let out = run_gallery(&mut source, &gallery(&["bad", "worse"], 3), &|| false, &RefCell::new(vec![]));
        assert_eq!(items(&out), vec![("bad".into(), None, false, 3), ("worse".into(), None, false, 3)]);
        assert!(!source.calls.borrow().iter().any(|c| c.starts_with("thumb")));
    }

    #[test]
    fn a_busy_probe_is_retried_boundedly_and_a_busy_picture_only_loses_the_picture() {
        let waits = RefCell::new(vec![]);
        let mut source = Fake { busy_probes: 2, ..Fake::default() };
        let out = run_gallery(&mut source, &gallery(&["a"], 1), &|| false, &waits);
        assert_eq!(items(&out), vec![("a".into(), Some(20_000), true, 1)]);
        assert_eq!(*waits.borrow(), vec![Duration::from_millis(40), Duration::from_millis(80)]);

        // endless busy: five attempts, then the item degrades (no picture, no duration) and the next clip proceeds
        let waits = RefCell::new(vec![]);
        let mut source = Fake { busy_thumbs: 100, ..Fake::default() };
        let out = run_gallery(&mut source, &gallery(&["a", "b"], 1), &|| false, &waits);
        assert_eq!(items(&out), vec![("a".into(), Some(20_000), false, 1), ("b".into(), Some(20_000), false, 1)]);
        assert_eq!(source.calls.borrow().iter().filter(|c| c.starts_with("thumb")).count(), 10, "five attempts per clip");
        assert_eq!(waits.borrow().len(), 8, "four bounded waits per clip");
    }

    #[test]
    fn overview_density_follows_the_width_and_stays_bounded() {
        use crate::worker::{overview_thumbs, THUMBS_MAX};
        assert_eq!(overview_thumbs(0.0), THUMBS);
        assert_eq!(overview_thumbs(1000.0), 10);
        assert!(overview_thumbs(1920.0) > overview_thumbs(1100.0));
        assert_eq!(overview_thumbs(7680.0), THUMBS_MAX);
        assert!(overview_thumbs(f32::NAN) >= THUMBS);
    }

    #[test]
    fn a_job_takes_exactly_the_requested_number_of_overview_pictures_spread_over_the_clip() {
        let mut source = Fake::default();
        let mut j = job("a.mp4", 1);
        j.thumbs = 14;
        j.waves.clear();
        let mut out = Vec::new();
        run_clip_without_wait(&mut source, &j, &|| false, &mut |u| out.push(u));
        let calls = source.calls.borrow();
        let thumbs: Vec<_> = calls.iter().filter(|c| c.starts_with("thumb")).collect();
        assert_eq!(thumbs.len(), 14);
        assert_eq!(thumbs[0], "thumb a.mp4 285"); // 8000 * 1 / 28
    }
}
