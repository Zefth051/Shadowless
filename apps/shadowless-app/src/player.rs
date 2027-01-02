//! libmpv playback (feature `mpv`). The UI thread never makes a SYNCHRONOUS libmpv call after initialisation: mpv's core thread can be
//! waiting for this very thread to render (hwdec fallback / VO reconfiguration on a clip switch), so a blocking get/set would deadlock
//! the whole app. Setters are asynchronous, state is read from observed properties drained with `pump()` (`mpv_wait_event(0)`). Ported from the validated Slint prototype: GL state isolation
//! around every mpv render, resolver refresh per rendering notification, and the mpv render
//! context freed on leaving the player. GL playback is verified on Linux/NVIDIA only.
use crate::MainWindow;
use libmpv2_sys::*;
use slint::{ComponentHandle, Model as _, ModelRc, VecModel};
use crate::mixer::{MpvMixRoute, SharedMixer, SharedMixerPrefs, TrackDescriptor};
use crate::playback_mix::{Action, MixPrefs, Mixer, Route, Track};
use crate::{ImportedAudioRow, PlayerMixRow, SharedMixerRow};
use shadowless_client::{AudioLayout, ClipInfo};
use shadowless_media::composition::{
    build_full_mix_preview_wav_plan, composition_preview_hash, AudioComposition, ImportedAudioItem,
};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};


thread_local! {
    /// Editor position at the previous player tick (ms), to detect playback crossing the trim's out point.
    static EDITOR_LAST_MS: std::cell::Cell<f64> = const { std::cell::Cell::new(f64::INFINITY) };
    // Trim selection seen by the last editor tick: a change re-checks the playhead (legacy setPlaybackRange).
    static EDITOR_RANGE: std::cell::Cell<(f64, f64)> = const { std::cell::Cell::new((0.0, 0.0)) };
}
thread_local! { static GPA: std::cell::Cell<Option<*const dyn Fn(&CStr) -> *const c_void>> = const { std::cell::Cell::new(None) }; }
unsafe extern "C" fn get_proc(_: *mut c_void, name: *const c_char) -> *mut c_void {
    let p = GPA.with(|g| g.get().map(|f| (*f)(CStr::from_ptr(name)) as *mut c_void).unwrap_or(std::ptr::null_mut()));
    #[cfg(windows)]
    {
        // WGL returns NULL or small sentinel integers (0, 1, 2, 3, -1) for OpenGL 1.1 core functions on some Win10 drivers.
        let addr = p as usize;
        if addr <= 3 || addr == usize::MAX {
            use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
            let opengl: Vec<u16> = "opengl32.dll\0".encode_utf16().collect();
            let module = GetModuleHandleW(opengl.as_ptr());
            if !module.is_null() {
                if let Some(func) = GetProcAddress(module, name as *const u8) {
                    return func as *mut c_void;
                }
            }
            return std::ptr::null_mut();
        }
    }
    p
}
unsafe extern "C" fn on_update(ctx: *mut c_void) {   // called by mpv from any thread
    let weak = &*(ctx as *const slint::Weak<crate::MainWindow>);
    let _ = weak.upgrade_in_event_loop(|w| w.window().request_redraw());
}

// Minimal GL entry points to put the context in "standard defaults" for mpv (render_gl.h contract) and back for femtovg.
struct Gl { get_i: unsafe extern "system" fn(u32, *mut i32), disable: unsafe extern "system" fn(u32), bind_fb: unsafe extern "system" fn(u32, u32), bind_vao: unsafe extern "system" fn(u32),
    bind_buf: unsafe extern "system" fn(u32, u32), use_prog: unsafe extern "system" fn(u32), active_tex: unsafe extern "system" fn(u32), bind_tex: unsafe extern "system" fn(u32, u32),
    pix: unsafe extern "system" fn(u32, i32), viewport: unsafe extern "system" fn(i32, i32, i32, i32), scissor: unsafe extern "system" fn(i32, i32, i32, i32),
    dis_attr: unsafe extern "system" fn(u32), get_err: unsafe extern "system" fn() -> u32 }
impl Gl {
    unsafe fn load() -> Self { let g = |n: &str| { let p = get_proc(std::ptr::null_mut(), cstr(n).as_ptr()); assert!(!p.is_null(), "GL fn {n}"); p };
        Gl { get_i: std::mem::transmute(g("glGetIntegerv")), disable: std::mem::transmute(g("glDisable")), bind_fb: std::mem::transmute(g("glBindFramebuffer")), bind_vao: std::mem::transmute(g("glBindVertexArray")),
            bind_buf: std::mem::transmute(g("glBindBuffer")), use_prog: std::mem::transmute(g("glUseProgram")), active_tex: std::mem::transmute(g("glActiveTexture")), bind_tex: std::mem::transmute(g("glBindTexture")),
            pix: std::mem::transmute(g("glPixelStorei")), viewport: std::mem::transmute(g("glViewport")), scissor: std::mem::transmute(g("glScissor")), dis_attr: std::mem::transmute(g("glDisableVertexAttribArray")), get_err: std::mem::transmute(g("glGetError")) } }
    unsafe fn i(&self, p: u32) -> i32 { let mut v = 0; (self.get_i)(p, &mut v); v }
    unsafe fn iv4(&self, p: u32) -> [i32; 4] { let mut v = [0; 4]; (self.get_i)(p, v.as_mut_ptr()); v }
    /// Render one mpv frame into the currently bound framebuffer, isolated from femtovg's GL state.
    unsafe fn with_mpv_state(&self, f: impl FnOnce(i32, [i32; 4])) {
        let (fb, vp, sc) = (self.i(0x8CA6 /*FRAMEBUFFER_BINDING*/), self.iv4(0x0BA2 /*VIEWPORT*/), self.iv4(0x0C10 /*SCISSOR_BOX*/));
        for cap in [0x0BE2u32 /*BLEND*/, 0x0C11 /*SCISSOR_TEST*/, 0x0B71 /*DEPTH*/, 0x0B90 /*STENCIL*/, 0x0B44 /*CULL*/] { (self.disable)(cap); }
        (self.use_prog)(0); (self.bind_vao)(0); (self.bind_buf)(0x8892, 0); (self.bind_buf)(0x8893, 0);
        for a in 0..8 { (self.dis_attr)(a); }
        (self.active_tex)(0x84C0); (self.bind_tex)(0x0DE1, 0);
        (self.pix)(0x0CF5 /*UNPACK_ALIGNMENT*/, 4); (self.pix)(0x0CF2 /*UNPACK_ROW_LENGTH*/, 0);
        f(fb, vp);
        let err = (self.get_err)(); if err != 0 { eprintln!("GL error after mpv render: 0x{err:x}"); }
        (self.bind_fb)(0x8D40, fb as u32); (self.viewport)(vp[0], vp[1], vp[2], vp[3]); (self.scissor)(sc[0], sc[1], sc[2], sc[3]);
        (self.active_tex)(0x84C0); (self.bind_tex)(0x0DE1, 0); (self.use_prog)(0); (self.bind_vao)(0); (self.bind_buf)(0x8892, 0);
    }
}
thread_local! {
    /// Set while the layer-shell overlay has no surface: nothing will render, so the player must release its GL objects
    /// right away (the GL context is current on the host's pbuffer) instead of at the next frame.
    pub(crate) static OVERLAY_HIDDEN: Cell<bool> = const { Cell::new(false) };
    /// One-shot: the next load starts paused at this position (seconds). Used to restore an editing session after the overlay was hidden.
    pub(crate) static RESUME_AT: Cell<Option<f64>> = const { Cell::new(None) };
    /// The restored position the player has not reached yet; the editor playhead ignores the player until then.
    pub(crate) static RESUME_PENDING: Cell<Option<f64>> = const { Cell::new(None) };
}

#[derive(Default)]
struct ProbeAudio {
    titles: HashMap<u32, String>,
    layout: Option<AudioLayout>,
    validated: bool,
}

impl From<ClipInfo> for ProbeAudio {
    fn from(info: ClipInfo) -> Self {
        Self {
            titles: info.streams.iter().filter(|s| s.kind == shadowless_client::StreamKind::Audio)
                .filter_map(|s| s.title().map(|t| (s.index, t.to_owned()))).collect(),
            layout: info.audio_layout,
            validated: true,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ClipRevision {
    size: u64,
    modified: SystemTime,
}

impl ClipRevision {
    fn read(path: &str) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self { size: metadata.len(), modified: metadata.modified().ok()? })
    }
}

struct Mpv {
    init: c_int,
    h: *mut mpv_handle,
    ctx: *mut mpv_render_context,
    pending: Option<String>,
    release: bool,
    file: String,
    /// Library name of the clip that was opened last.
    clip: String,
    props: RefCell<Props>,
    awaiting_start: Cell<bool>,
    retried_sw: Cell<bool>,
    opened: std::time::Instant,
    player_page: bool,
    opening_pause: Option<bool>,
    probe: Arc<Mutex<Option<ProbeAudio>>>,
    used_probe: bool,
    mixer: Option<Mixer>,
    shared_mixer: Option<SharedMixer>,
    shared_track_ids: Vec<i64>,
    shared_prefs: HashMap<String, (Option<ClipRevision>, SharedMixerPrefs)>,
    composition: AudioComposition,
    preview_wav: Option<PathBuf>,
    preview_gen: u64,
    clip_revision: Option<ClipRevision>,
    mixes: HashMap<String, (Option<ClipRevision>, MixPrefs)>,
    mix_dirty: bool,
    shared_route_dirty: bool,
    mix_filter_failed: Cell<bool>,
    /// One-shot seek+pause issued after mpv finishes applying the initial `lavfi-complex` graph.
    opening_seek: Cell<Option<(f64, bool)>>,
    live_mix_tracks: Option<Vec<i64>>,
    frame_ready_for_file: Cell<bool>,
    route: Route,
    /// `file` is closed in mpv while an export replaces it (see `follow_replace`).
    held: bool,
}

thread_local! {
    /// Audio added in Compose, and the same as it is heard now (master volume applied, muted items left out).
    static ACTIVE_COMPOSITION: RefCell<(AudioComposition, Vec<ImportedAudioItem>)> = RefCell::new((AudioComposition::new(), Vec::new()));
    /// That audio and its clip's name while the overlay is hidden, when the player has let go of the clip.
    static PARKED_COMPOSITION: RefCell<Option<(String, AudioComposition, Vec<ImportedAudioItem>)>> = const { RefCell::new(None) };
    /// The mix the user changed, for that same time.
    static PARKED_MIX: RefCell<Option<crate::editor_dirty::MixGains>> = const { RefCell::new(None) };
    /// Active SharedMixer export gain snapshot `(master_tenths_db, per_ordinal_track_dbs, limiter)`
    /// applied to Quick Editor Trim exports so `track * master` matches live mpv playback.
    static ACTIVE_MIXER_EXPORT: RefCell<Option<(i16, Vec<Option<i16>>, bool)>> =
        RefCell::new(None);
    /// UI-thread hook invoked when `dialogs::pick_audio` returns a chosen file path.
    static IMPORT_AUDIO_HOOK: RefCell<Option<Box<dyn Fn(&MainWindow, String)>>> =
        RefCell::new(None);
    /// UI-thread hook invoked when a background full-mix preview WAV finishes rendering.
    static PREVIEW_WAV_HOOK: RefCell<Option<Box<dyn Fn(&MainWindow, u64, Result<PathBuf, String>)>>> =
        RefCell::new(None);
}

/// Apply the active Quick Editor `SharedMixer` gains (multiplicative `track * master` in dB)
/// and mute states to a `Command::Trim` export's track list and `ExportOptions`.
pub(crate) fn apply_shared_mixer_to_export(
    tracks: Option<Vec<u32>>,
    mut options: shadowless_client::ExportOptions,
    all_stream_indices: &[u32],
) -> (Option<Vec<u32>>, shadowless_client::ExportOptions) {
    let snapshot = ACTIVE_MIXER_EXPORT.with(|cell| cell.borrow().clone());
    let Some((master_db, track_dbs, limiter)) = snapshot else {
        return (tracks, options);
    };
    if all_stream_indices.is_empty() || track_dbs.len() != all_stream_indices.len() {
        return (tracks, options);
    }
    let mut kept_indices = Vec::new();
    let mut kept_dbs = Vec::new();
    for (ord, &stream_index) in all_stream_indices.iter().enumerate() {
        let already_selected = tracks
            .as_ref()
            .is_none_or(|list| list.contains(&stream_index));
        if !already_selected {
            continue;
        }
        if let Some(db) = track_dbs[ord] {
            kept_indices.push(stream_index);
            kept_dbs.push(db);
        }
    }
    if kept_indices.len() < 2 {
        options.merge_audio = false;
    }
    if kept_indices.is_empty() {
        options.master_gain_tenths_db = 0;
        options.track_gain_tenths_db.clear();
        options.limiter = false;
    } else {
        options.master_gain_tenths_db = master_db;
        options.track_gain_tenths_db = if kept_dbs.iter().any(|&db| db != 0) {
            kept_dbs
        } else {
            Vec::new()
        };
        options.limiter = limiter;
    }
    let final_tracks = (kept_indices.len() != all_stream_indices.len()).then_some(kept_indices);
    (final_tracks, options)
}

/// The export gains the user changed, also while the overlay is hidden.
pub(crate) fn changed_mix() -> Option<crate::editor_dirty::MixGains> {
    PARKED_MIX.with(|cell| cell.borrow().clone()).or_else(|| {
        ACTIVE_MIXER_EXPORT.with(|cell| cell.borrow().as_ref().map(|(master, tracks, _)| (*master, tracks.clone())))
    }).filter(|(master, tracks)| *master != 0 || tracks.iter().any(|gain| *gain != Some(0)))
}

/// Keeps the mix and the added audio of the clip being edited until the overlay shows again.
#[cfg(any(feature = "layer", windows))]
pub(crate) fn park_composition(name: &str) {
    let (items, heard) = ACTIVE_COMPOSITION.with(|cell| cell.borrow().clone());
    let mix = changed_mix();
    PARKED_MIX.with(|cell| *cell.borrow_mut() = mix);
    PARKED_COMPOSITION.with(|cell| *cell.borrow_mut() = (!items.is_empty()).then(|| (name.to_owned(), items, heard)));
}

pub(crate) fn forget_parked_composition() {
    PARKED_COMPOSITION.with(|cell| *cell.borrow_mut() = None);
    PARKED_MIX.with(|cell| *cell.borrow_mut() = None);
}

/// What an export would add now, also while the overlay is hidden.
pub(crate) fn added_audio() -> Vec<ImportedAudioItem> {
    PARKED_COMPOSITION.with(|cell| cell.borrow().as_ref().map(|(_, _, heard)| heard.clone()))
        .unwrap_or_else(|| ACTIVE_COMPOSITION.with(|cell| cell.borrow().1.clone()))
}

/// Compose's audio goes with the export: mixed into the single track, or as a track of its own.
pub(crate) fn add_composition_to_export(
    tracks: Option<&[u32]>, options: &mut shadowless_client::ExportOptions, track_count: usize, merge: bool,
) {
    options.added_audio = added_audio();
    options.merge_audio |= merge && !options.added_audio.is_empty() && tracks.map_or(track_count, <[u32]>::len) > 0;
}

/// Diagnostics must not carry personal paths: clip name only, and $HOME hidden in mpv's own messages.
fn base(p: &str) -> String { std::path::Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default() }
fn redact(s: &str) -> String { match std::env::var("HOME") { Ok(h) if h.len() > 1 => s.replace(&h, "~"), _ => s.to_owned() } }
/// Outcome of resolving a library clip name to the file mpv must open.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ClipPath { Ok(PathBuf), Missing(PathBuf), Invalid }
/// `root` is the EFFECTIVE library folder (Core's, after any Settings change), never the launch option and never a display path.
/// `name` is the library name: `clip.mp4` or `Game/clip.mp4` (one game-folder level; no hidden, empty or parent components).
pub(crate) fn resolve_clip(root: &Path, name: &str) -> ClipPath {
    #[cfg(windows)]
    let normalized = name.replace('\\', "/");
    #[cfg(not(windows))]
    let normalized = {
        if name.contains('\\') { return ClipPath::Invalid; }
        name.to_owned()
    };
    if normalized.split('/').count() > 2 || normalized.split('/').any(|c| c.is_empty() || c.starts_with('.')) { return ClipPath::Invalid; }
    // a display abbreviation ("~/Videos") is not a filesystem path: libmpv would look for a folder literally named "~"
    if root.starts_with("~") { return ClipPath::Invalid; }
    let file = root.join(&normalized);
    if file.is_file() { ClipPath::Ok(file) } else { ClipPath::Missing(file) }
}
fn cstr(s: &str) -> CString { CString::new(s).unwrap() }

/// One entry of mpv's `track-list`, copied out of the observed node.
#[derive(Clone, Default, Debug)]
struct TrackInfo { id: i64, audio: bool, video: bool, ff: Option<u32>, title: String }
/// Playback volume as shown (0-100 %, linear amplitude) to mpv's `volume`, which is cubic:
/// 50 % = -6 dB, 10 % = -20 dB. Capped at unity: the monitor level never boosts or clips.
fn mpv_volume(percent: f32) -> f64 { 100.0 * (percent.clamp(0.0, 100.0) as f64 / 100.0).cbrt() }
/// Last values mpv reported for the observed properties (the only source the UI thread reads).
#[derive(Clone, Default, Debug)]
struct Props {
    time_pos: f64,
    duration: f64,
    paused: bool,
    eof: bool,
    seek_from_eof: bool,
    aspect: f64,
    video_w: i64,
    ao: String,
    rate: String,
    tracks: Vec<TrackInfo>,
    layout: Option<AudioLayout>,
    loaded: bool,
    failed: bool,
    restarted: bool,
    fail_reason: String,
}
const TAG_LOAD: u64 = 77;
const TAG_MIX_FILTER: u64 = 78;
const OBS_TIME: u64 = 1; const OBS_DUR: u64 = 2; const OBS_PAUSE: u64 = 3; const OBS_EOF: u64 = 4; const OBS_ASPECT: u64 = 5; const OBS_AO: u64 = 6; const OBS_RATE: u64 = 7; const OBS_TRACKS: u64 = 8; const OBS_VW: u64 = 9;
const OBS_METADATA: u64 = 10;

/// What the picture area should show: the clip, or an opaque cover (never the desktop behind a transparent surface).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Preview { Ready, Loading, Failed }
/// Pure decision (unit-tested): no decoded video yet -> covered; a load error or a load that takes too long -> Failed.
/// `playing`: mpv reported PLAYBACK_RESTART for a clip that has a video track (first frame produced) even if `video-params` is not (yet) reported.
pub(crate) fn preview_state(has_file: bool, video_w: i64, playing: bool, failed: bool, waited: Duration) -> Preview {
    if has_file && (video_w > 0 || playing) && !failed { Preview::Ready }
    else if failed || (has_file && waited > Duration::from_secs(12)) { Preview::Failed }
    else { Preview::Loading }
}

unsafe fn node_str(n: &mpv_node) -> String { if n.format == mpv_format_MPV_FORMAT_STRING && !n.u.string.is_null() { CStr::from_ptr(n.u.string).to_string_lossy().into_owned() } else { String::new() } }
unsafe fn node_i64(n: &mpv_node) -> Option<i64> { (n.format == mpv_format_MPV_FORMAT_INT64).then_some(n.u.int64) }
unsafe fn parse_tracks(n: &mpv_node) -> Vec<TrackInfo> {
    let mut out = Vec::new();
    if n.format != mpv_format_MPV_FORMAT_NODE_ARRAY || n.u.list.is_null() { return out; }
    let list = &*n.u.list;
    for i in 0..list.num.max(0) as usize {
        let e = &*list.values.add(i);
        if e.format != mpv_format_MPV_FORMAT_NODE_MAP || e.u.list.is_null() { continue; }
        let m = &*e.u.list; let mut t = TrackInfo::default();
        for j in 0..m.num.max(0) as usize {
            let key = CStr::from_ptr(*m.keys.add(j)).to_string_lossy(); let v = &*m.values.add(j);
            match key.as_ref() {
                "type" => { let ty = node_str(v); t.audio = ty == "audio"; t.video = ty == "video"; }
                "id" => t.id = node_i64(v).unwrap_or(-1),
                "ff-index" => t.ff = node_i64(v).and_then(|x| u32::try_from(x).ok()),
                "title" => t.title = node_str(v),
                _ => {}
            }
        }
        out.push(t);
    }
    out
}

unsafe fn parse_audio_layout(node: &mpv_node) -> Option<AudioLayout> {
    if node.format != mpv_format_MPV_FORMAT_NODE_MAP || node.u.list.is_null() { return None; }
    let map = &*node.u.list;
    for i in 0..map.num.max(0) as usize {
        if CStr::from_ptr(*map.keys.add(i)).to_bytes().eq_ignore_ascii_case(b"shadowless_audio_layout") {
            return AudioLayout::from_tag(&node_str(&*map.values.add(i)));
        }
    }
    None
}

/// Pure gating decision for running the shared mixer & standalone duration sync in the editor tick.
pub(crate) fn should_run_editor_mixer_tick(
    page: &str,
    pending_none: bool,
    has_file: bool,
    loaded: bool,
) -> bool {
    page == "editor" && pending_none && has_file && loaded
}

/// Pure gating decision: when `SharedMixer` is active in the Quick Editor, the legacy
/// `editor-tracks` monitoring loop must NOT overwrite `aid`/`lavfi-complex` with `Route::Silent`.
pub(crate) fn should_use_legacy_editor_tracks_route(
    has_shared_mixer: bool,
    editor_tracks_len: usize,
) -> bool {
    !has_shared_mixer && editor_tracks_len > 0
}

/// Pure helper (unit-tested): map `MpvMixRoute` from `SharedMixer` onto `Route` so
/// `apply_shared_route` goes through `Mpv::apply_audio`.
pub(crate) fn route_from_shared_mix(route: MpvMixRoute, track_ids: &[i64]) -> Route {
    match route {
        MpvMixRoute::Silent => Route::Silent,
        MpvMixRoute::DirectTrack(aid) => Route::Direct(aid),
        MpvMixRoute::LavfiComplex(graph) => Route::Graph {
            graph,
            fallback: track_ids.first().copied().unwrap_or(1),
        },
    }
}

/// Pure helper (unit-tested): build the static per-clip `(aid, lavfi-complex)` topology
/// that feeds all recorded audio tracks into the live `--af` mixer graph without ever
/// rebuilding `lavfi-complex` on volume/mute/reset changes.
pub(crate) fn build_live_mixer_inputs(track_ids: &[i64], duration_secs: f64) -> (String, String) {
    match track_ids {
        [] => ("no".to_owned(), String::new()),
        [aid] => (aid.to_string(), String::new()),
        ids => {
            let apad = if duration_secs.is_finite() && duration_secs > 0.05 {
                format!(",apad=whole_dur={duration_secs:.3}")
            } else {
                String::new()
            };
            let mut parts = Vec::with_capacity(ids.len() + 1);
            let mut labels = String::new();
            for (i, &aid) in ids.iter().enumerate() {
                parts.push(format!(
                    "[aid{aid}]aresample=48000:async=1:first_pts=0,aformat=sample_fmts=fltp:sample_rates=48000:channel_layouts=stereo{apad}[t{i}]"
                ));
                labels.push_str(&format!("[t{i}]"));
            }
            parts.push(format!("{labels}amerge=inputs={}[ao]", ids.len()));
            ("no".to_owned(), parts.join(";"))
        }
    }
}

/// Pure helper (unit-tested): build the labeled `@mix:lavfi=[...]` audio filter graph with
/// named `volume@v{ord}` and `volume@vmaster` filters controllable live via `af-command`.
pub(crate) fn build_live_mixer_af(mixer: &SharedMixer, track_count: usize) -> String {
    let master = mixer.effective_master_gain();
    match track_count {
        0 => String::new(),
        1 => format!(
            "@mix:lavfi=[volume@v0={:.4},volume@vmaster={master:.4},alimiter=limit=0.95:attack=5:release=50:level=disabled]",
            mixer.track_only_gain(0)
        ),
        n => {
            let mut parts = Vec::with_capacity(n + 2);
            let mut split_out = String::new();
            let mut mix_in = String::new();
            for i in 0..n {
                split_out.push_str(&format!("[b{i}]"));
                mix_in.push_str(&format!("[m{i}]"));
            }
            parts.push(format!("asplit={n}{split_out}"));
            for i in 0..n {
                let g = mixer.track_only_gain(i);
                parts.push(format!(
                    "[b{i}]pan=stereo|c0=c{}|c1=c{},volume@v{i}={g:.4}[m{i}]",
                    2 * i,
                    2 * i + 1
                ));
            }
            parts.push(format!(
                "{mix_in}amix=inputs={n}:duration=longest:dropout_transition=0:normalize=0,volume@vmaster={master:.4},alimiter=limit=0.95:attack=5:release=50:level=disabled"
            ));
            format!("@mix:lavfi=[{}]", parts.join(";"))
        }
    }
}

/// Pure gating decision for `Mpv::update_mixer`:
/// Build the mixer immediately once mpv reports `loaded` + audio tracks (no 3 s stall in standalone
/// mode), do not rebuild on every tick while still waiting for an optional Core/ffprobe result, and
/// upgrade once if a validated probe arrives later.
pub(crate) fn should_update_mixer(
    loaded: bool,
    has_tracks: bool,
    has_mixer: bool,
    has_probe: bool,
    used_probe: bool,
) -> bool {
    if !loaded || !has_tracks || used_probe {
        return false;
    }
    !has_mixer || has_probe
}

impl Mpv {
    unsafe fn new(configure: impl FnOnce(&dyn Fn(&str, &str))) -> Self {
        let h = mpv_create();
        let set = |k: &str, v: &str| { mpv_set_option_string(h, cstr(k).as_ptr(), cstr(v).as_ptr()); };
        set("keep-open", "yes"); set("terminal", "no"); set("audio-display", "no"); set("background", "color"); set("background-color", "#00000000");
        set("volume-max", "200");
        configure(&set);
        let init = mpv_initialize(h);
        if init >= 0 { mpv_request_log_messages(h, c"warn".as_ptr());
            for (id, name, fmt) in [(OBS_TIME, "time-pos", mpv_format_MPV_FORMAT_DOUBLE), (OBS_DUR, "duration", mpv_format_MPV_FORMAT_DOUBLE), (OBS_PAUSE, "pause", mpv_format_MPV_FORMAT_FLAG),
                (OBS_EOF, "eof-reached", mpv_format_MPV_FORMAT_FLAG), (OBS_ASPECT, "video-params/aspect", mpv_format_MPV_FORMAT_DOUBLE), (OBS_AO, "current-ao", mpv_format_MPV_FORMAT_STRING),
                (OBS_RATE, "audio-params/samplerate", mpv_format_MPV_FORMAT_STRING), (OBS_TRACKS, "track-list", mpv_format_MPV_FORMAT_NODE), (OBS_VW, "video-params/w", mpv_format_MPV_FORMAT_INT64),
                (OBS_METADATA, "metadata", mpv_format_MPV_FORMAT_NODE)] {
                mpv_observe_property(h, id, cstr(name).as_ptr(), fmt);
            }
        }
        Mpv {
            init, h, ctx: std::ptr::null_mut(), pending: None, release: false,
            file: String::new(), clip: String::new(), props: RefCell::new(Props::default()),
            awaiting_start: Cell::new(false), retried_sw: Cell::new(false),
            opened: std::time::Instant::now(), player_page: false, opening_pause: None,
            probe: Default::default(), used_probe: false, mixer: None,
            shared_mixer: None, shared_track_ids: Vec::new(), shared_prefs: HashMap::new(),
            composition: AudioComposition::new(),
            preview_wav: None,
            preview_gen: 0,
            clip_revision: None, mixes: HashMap::new(),
            mix_dirty: false, shared_route_dirty: false, mix_filter_failed: Cell::new(false),
            opening_seek: Cell::new(None),
            live_mix_tracks: None, frame_ready_for_file: Cell::new(false),
            route: Route::Silent,
            held: false,
        }
    }
    /// GL context must be current (called from the rendering notifier).
    unsafe fn create_ctx(&mut self, weak_ptr: *mut c_void) -> bool {
        if !self.ctx.is_null() { return true; }
        if self.init < 0 { return false; }
        let mut gl = mpv_opengl_init_params { get_proc_address: Some(get_proc), get_proc_address_ctx: std::ptr::null_mut() };
        let mut adv: c_int = 1;
        let mut p = [mpv_render_param { type_: mpv_render_param_type_MPV_RENDER_PARAM_API_TYPE, data: c"opengl".as_ptr() as *mut c_void },
            mpv_render_param { type_: mpv_render_param_type_MPV_RENDER_PARAM_OPENGL_INIT_PARAMS, data: &mut gl as *mut _ as *mut c_void },
            mpv_render_param { type_: mpv_render_param_type_MPV_RENDER_PARAM_ADVANCED_CONTROL, data: &mut adv as *mut _ as *mut c_void },
            mpv_render_param { type_: mpv_render_param_type_MPV_RENDER_PARAM_INVALID, data: std::ptr::null_mut() }];
        let rc = mpv_render_context_create(&mut self.ctx, self.h, p.as_mut_ptr());
        if rc < 0 { self.ctx = std::ptr::null_mut(); return false; }
        if !self.ctx.is_null() { mpv_render_context_set_update_callback(self.ctx, Some(on_update), weak_ptr); }
        !self.ctx.is_null()
    }
    /// Frees every GL object mpv created (textures, FBOs, hwdec surfaces). GL context must be current.
    unsafe fn free_ctx(&mut self) {
        if self.ctx.is_null() { return; }
        mpv_render_context_set_update_callback(self.ctx, None, std::ptr::null_mut());
        mpv_render_context_free(self.ctx); self.ctx = std::ptr::null_mut(); self.release = false;
        #[cfg(target_os = "linux")] libc::malloc_trim(0);   // hand freed decoder/GL staging memory back to the OS (measured in soak test). Windows: no glibc arena; HeapSetInformation/low-fragmentation heap is the CRT default.
    }
    unsafe fn cmd(&self, args: &[&str]) { let c: Vec<CString> = args.iter().map(|a| cstr(a)).collect(); let mut p: Vec<*const c_char> = c.iter().map(|x| x.as_ptr()).collect(); p.push(std::ptr::null()); mpv_command_async(self.h, 0, p.as_mut_ptr()); }
    /// Asynchronous: never blocks on mpv's core thread (see the module note).
    unsafe fn set_str(&self, k: &str, v: &str) { self.set_str_tagged(k, v, 0); }
    unsafe fn set_str_tagged(&self, k: &str, v: &str, tag: u64) -> c_int {
        let (k, v) = (cstr(k), cstr(v));
        let mut p = v.as_ptr() as *mut c_char;
        mpv_set_property_async(self.h, tag, k.as_ptr(), mpv_format_MPV_FORMAT_STRING, &mut p as *mut *mut c_char as *mut c_void)
    }
    /// Loads `file`, honouring a one-shot resume position (paused there); otherwise starts at the beginning, playing.
    unsafe fn start_load(&mut self, file: &str) {
        let resume = RESUME_AT.with(|r| r.take());
        RESUME_PENDING.with(|r| r.set(resume));
        self.set_str("lavfi-complex", "");
        self.set_str("af", "");
        self.set_str("audio-files", "");
        // Hold the picture at the start until the clip's inclusion defaults are known.
        self.set_str("aid", "no");
        self.set_str("start", &resume.map_or_else(|| "none".to_owned(), |t| format!("{t}")));
        self.file = file.to_owned();
        self.route = Route::Silent;
        self.live_mix_tracks = None;
        self.frame_ready_for_file.set(false);
        self.mix_dirty = self.mixer.is_some();
        self.shared_route_dirty = self.shared_mixer.is_some();
        self.mix_filter_failed.set(false);
        self.opening_seek.set(None);
        { let mut c = self.props.borrow_mut(); let paused = c.paused; *c = Props { paused, ..Props::default() }; }   // nothing of the previous clip may be shown or read
        self.opened = std::time::Instant::now(); self.awaiting_start.set(true);   // property events of the previous clip still in the queue are ignored until START_FILE
        // a clip that needed the software retry must not make every later clip software-decoded
        let default_hwdec = if cfg!(windows) { "auto-copy" } else { "auto-safe" };
        self.retried_sw.set(false); self.set_str("hwdec", &std::env::var("SHADOWLESS_HWDEC").unwrap_or(default_hwdec.into()));
        eprintln!("player: load {}", base(file));
        self.opening_pause = self.player_page.then_some(resume.is_some());
        self.pause(self.player_page || resume.is_some());
        self.held = crate::media_jobs::being_replaced(&self.clip);
        if self.held { self.cmd(&["stop"]); } else { self.load_cmd(file); }
    }
    /// Closes the open clip while an export replaces it. True once that export ended and the clip has to be loaded again.
    unsafe fn follow_replace(&mut self) -> bool {
        if self.file.is_empty() { self.held = false; return false; }
        let replacing = crate::media_jobs::being_replaced(&self.clip);
        if replacing {
            if !self.held {
                self.held = true;
                self.preview_gen = self.preview_gen.wrapping_add(1);   // a preview render in progress is stopped too
                self.cmd(&["stop"]);
                *self.props.borrow_mut() = Props { paused: true, ..Props::default() };
                self.frame_ready_for_file.set(false);
            }
            if !self.is_paused() { self.pause(true); }
            self.opened = std::time::Instant::now();   // still "loading", however long the export takes
        }
        self.held && !replacing
    }
    /// `loadfile` with a reply tag so that a refused command is noticed (COMMAND_REPLY) instead of leaving the preview waiting forever.
    unsafe fn load_cmd(&self, file: &str) { let c = [cstr("loadfile"), cstr(file)]; let mut p: Vec<*const c_char> = c.iter().map(|x| x.as_ptr()).collect(); p.push(std::ptr::null()); mpv_command_async(self.h, TAG_LOAD, p.as_mut_ptr()); }
    unsafe fn pause(&self, p: bool) {
        let mut v: c_int = p as c_int; mpv_set_property_async(self.h, 0, c"pause".as_ptr(), mpv_format_MPV_FORMAT_FLAG, &mut v as *mut c_int as *mut c_void);
        self.props.borrow_mut().paused = p;   // optimistic: the observed value confirms it
    }
    unsafe fn toggle_player_pause(&mut self) -> bool {
        let paused = !self.is_paused();
        if self.opening_pause.is_some() {
            self.opening_pause = Some(paused);
        } else {
            let rewind = {
                let mut props = self.props.borrow_mut();
                !paused && props.eof && !std::mem::take(&mut props.seek_from_eof)
            };
            // keep-open can re-pause at EOF before mpv publishes the unpause.
            if rewind {
                self.seek_player(0.0);
            }
            self.pause(paused);
        }
        paused
    }
    unsafe fn seek_player(&self, seconds: f64) {
        self.seek_to(seconds, "absolute");
    }
    unsafe fn push_live_mixer_gains(&self) {
        if self.live_mix_tracks.is_none() {
            return;
        }
        let Some(mixer) = &self.shared_mixer else { return };
        for ord in 0..self.shared_track_ids.len() {
            let gain = format!("{:.4}", mixer.track_only_gain(ord));
            let target = format!("volume@v{ord}");
            self.cmd(&["af-command", "mix", "volume", &gain, &target]);
        }
        let master = format!("{:.4}", mixer.effective_master_gain());
        self.cmd(&["af-command", "mix", "volume", &master, "volume@vmaster"]);
    }
    /// Refresh the `--af` filter definition before seeking so mpv re-initializes the filter
    /// graph with current gains instead of reverting to the clip's initial gains.
    unsafe fn sync_live_mixer_af_property(&self) {
        if self.live_mix_tracks.is_none() {
            return;
        }
        let Some(mixer) = &self.shared_mixer else { return };
        let af = build_live_mixer_af(mixer, self.shared_track_ids.len());
        self.set_str("af", &af);
    }
    unsafe fn seek_to(&self, seconds: f64, mode: &str) {
        self.sync_live_mixer_af_property();
        let mut props = self.props.borrow_mut();
        let cur = props.time_pos;
        props.seek_from_eof = props.eof && seconds < props.duration;
        eprintln!("player: seek target={seconds:.3}s mode={mode} cur_time_pos={cur:.3}s");
        self.cmd(&["seek", &seconds.to_string(), mode]);
    }
    /// Drains mpv's event queue without blocking and updates the cached properties.
    unsafe fn pump(&self) {
        if self.init < 0 { return; }
        // START_FILE of the current load never came (the load was refused or lost): stop ignoring property events.
        if self.awaiting_start.get() && self.opened.elapsed() > Duration::from_millis(1500) { eprintln!("player: no START_FILE 1.5 s after the load; reading properties anyway"); self.awaiting_start.set(false); }
        loop {
            let ev = &*mpv_wait_event(self.h, 0.0);
            match ev.event_id {
                id if id == mpv_event_id_MPV_EVENT_NONE => break,
                id if id == mpv_event_id_MPV_EVENT_SHUTDOWN => break,
                id if id == mpv_event_id_MPV_EVENT_START_FILE => { eprintln!("player: START_FILE"); self.awaiting_start.set(false); let mut c = self.props.borrow_mut(); let paused = c.paused; *c = Props { paused, ..Props::default() }; }
                id if id == mpv_event_id_MPV_EVENT_END_FILE => {
                    let e = &*(ev.data as *const mpv_event_end_file);
                    let why = if e.error < 0 { CStr::from_ptr(mpv_error_string(e.error)).to_string_lossy().into_owned() } else { String::new() };
                    eprintln!("player: END_FILE reason={} error={:?}", e.reason, why);
                    if e.reason == mpv_end_file_reason_MPV_END_FILE_REASON_ERROR {
                        if !self.held && !self.retried_sw.get() && !self.file.is_empty() && Path::new(&self.file).is_file() {
                            // first failure of this clip: retry once with software decoding (a hardware-decoder failure must not end the preview)
                            self.retried_sw.set(true); eprintln!("player: retrying with hwdec=no");
                            self.set_str("hwdec", "no"); self.awaiting_start.set(true); self.load_cmd(&self.file);
                        } else { let mut c = self.props.borrow_mut(); c.failed = true; c.fail_reason = if Path::new(&self.file).is_file() { format!("end-file error: {why}") } else { "file not found in the library folder".into() }; }
                    }
                }
                id if id == mpv_event_id_MPV_EVENT_FILE_LOADED => {
                    eprintln!("player: FILE_LOADED");
                    if !self.awaiting_start.get() { self.props.borrow_mut().loaded = true; }
                }
                id if id == mpv_event_id_MPV_EVENT_SET_PROPERTY_REPLY && ev.reply_userdata == TAG_MIX_FILTER => {
                    self.mix_filter_failed.set(ev.error < 0);
                    if let Some((start_at, paused)) = self.opening_seek.take() {
                        if ev.error >= 0 {
                            self.cmd(&["seek", &format!("{start_at:.6}"), "absolute+exact"]);
                        }
                        self.pause(paused);
                    }
                }
                id if id == mpv_event_id_MPV_EVENT_PLAYBACK_RESTART => {
                    eprintln!("player: PLAYBACK_RESTART");
                    if !self.awaiting_start.get() {
                        self.props.borrow_mut().restarted = true;
                        self.push_live_mixer_gains();
                    }
                }
                id if id == mpv_event_id_MPV_EVENT_COMMAND_REPLY => {
                    if ev.error < 0 && ev.reply_userdata == TAG_LOAD {
                        let why = CStr::from_ptr(mpv_error_string(ev.error)).to_string_lossy().into_owned();
                        eprintln!("player: loadfile refused: {why}");
                        let mut c = self.props.borrow_mut(); c.failed = true; c.fail_reason = format!("loadfile refused: {why}");
                    }
                }
                id if id == mpv_event_id_MPV_EVENT_LOG_MESSAGE => {
                    static LOGGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                    if LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 200 {
                        let m = &*(ev.data as *const mpv_event_log_message);
                        eprintln!("mpv[{}] {}", CStr::from_ptr(m.prefix).to_string_lossy(), redact(CStr::from_ptr(m.text).to_string_lossy().trim_end()));
                    }
                }
                id if id == mpv_event_id_MPV_EVENT_PROPERTY_CHANGE && !self.awaiting_start.get() => {
                    let pr = &*(ev.data as *const mpv_event_property);
                    let none = pr.format == mpv_format_MPV_FORMAT_NONE || pr.data.is_null();
                    let mut c = self.props.borrow_mut();
                    match ev.reply_userdata {
                        OBS_TIME => c.time_pos = if none { 0.0 } else { *(pr.data as *const f64) },
                        OBS_DUR => c.duration = if none { 0.0 } else { *(pr.data as *const f64) },
                        OBS_PAUSE => if !none { c.paused = *(pr.data as *const c_int) != 0 },
                        OBS_EOF => {
                            c.eof = !none && *(pr.data as *const c_int) != 0;
                            c.seek_from_eof = false;
                        }
                        OBS_ASPECT => c.aspect = if none { 0.0 } else { *(pr.data as *const f64) },
                        OBS_VW => c.video_w = if none { 0 } else { *(pr.data as *const i64) },
                        OBS_AO => c.ao = if none { String::new() } else { let p = *(pr.data as *const *const c_char); if p.is_null() { String::new() } else { CStr::from_ptr(p).to_string_lossy().into_owned() } },
                        OBS_RATE => c.rate = if none { String::new() } else { let p = *(pr.data as *const *const c_char); if p.is_null() { String::new() } else { CStr::from_ptr(p).to_string_lossy().into_owned() } },
                        OBS_TRACKS => c.tracks = if none { Vec::new() } else { parse_tracks(&*(pr.data as *const mpv_node)) },
                        OBS_METADATA => c.layout = if none { None } else { parse_audio_layout(&*(pr.data as *const mpv_node)) },
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }
    fn time_pos(&self) -> f64 { self.props.borrow().time_pos }
    fn duration(&self) -> f64 { self.props.borrow().duration }
    fn preview(&self) -> Preview {
        let c = self.props.borrow();
        let has_video = c.video_w > 0 || (c.restarted && c.tracks.iter().any(|t| t.video));
        if !self.file.is_empty() && !c.failed && has_video {
            self.frame_ready_for_file.set(true);
        }
        preview_state(
            !self.file.is_empty(),
            c.video_w,
            has_video || self.frame_ready_for_file.get(),
            c.failed,
            self.opened.elapsed(),
        )
    }
    fn update_mixer(&mut self, ui: &MainWindow) {
        // A fresh slot per clip prevents a late probe from modifying a later clip.
        // Try-lock keeps even the metadata handoff non-blocking on the UI thread.
        let Ok(probe) = self.probe.try_lock() else { return };
        let props = self.props.borrow();
        if !should_update_mixer(
            props.loaded,
            !props.tracks.is_empty(),
            self.mixer.is_some(),
            probe.is_some(),
            self.used_probe,
        ) {
            return;
        }
        let mut tracks = props.tracks.iter().filter(|t| t.audio && t.id > 0).collect::<Vec<_>>();
        if tracks.iter().all(|t| t.ff.is_some()) {
            tracks.sort_by_key(|t| t.ff);
        }
        // Core validates the map against actual stream titles. The observed clip tag covers standalone playback.
        let layout = match probe.as_ref() {
            Some(p) if p.validated => p.layout.as_ref(),
            _ => props.layout.as_ref(),
        };
        let tracks: Vec<Track> = tracks.into_iter().map(|t| {
            let title = t.ff.and_then(|ff| probe.as_ref()?.titles.get(&ff))
                .cloned().unwrap_or_else(|| t.title.clone());
            Track { id: t.id, title }
        }).collect();
        let descriptors: Vec<TrackDescriptor> = tracks
            .iter()
            .enumerate()
            .map(|(ordinal, t)| TrackDescriptor { ordinal, title: t.title.clone() })
            .collect();
        self.shared_track_ids = tracks.iter().map(|t| t.id).collect();
        let mut shared = SharedMixer::from_tracks(
            &descriptors,
            layout.map(|l| l as &dyn crate::mixer::AudioLayoutSource),
        );
        if let Some((_, saved)) = self
            .shared_prefs
            .get(&self.file)
            .filter(|(rev, _)| *rev == self.clip_revision)
        {
            shared.apply_prefs(saved);
        }
        sync_shared_mixer_ui(ui, &shared);
        sync_imported_audio_ui(ui, &self.composition, Some(&shared), self.shared_track_ids.len());
        self.shared_mixer = Some(shared);
        // A replacement export can reassign physical track ordinals under the same filename.
        let prefs = self.mixes.get(&self.file).filter(|(revision, _)| *revision == self.clip_revision)
            .map(|(_, prefs)| prefs.clone()).unwrap_or_default();
        let mixer = Mixer::new(tracks, layout, prefs);
        show_mixer(ui, &mixer);
        self.mixer = Some(mixer);
        self.used_probe = probe.is_some();
        self.mix_dirty = true;
        self.shared_route_dirty = true;
    }

    /// Switch audio routing live without stopping or reloading the video pipeline.
    unsafe fn apply_audio(&mut self, next: Route) {
        if self.file.is_empty() { return; }
        let opening_pause = self.opening_pause.take();
        if next == self.route {
            if let Some(paused) = opening_pause { self.pause(paused); }
            return;
        }
        let aid = match next { Route::Direct(id) => id.to_string(), _ => "no".into() };
        // keep-open leaves a finished clip paused at its end: a track change then replays it.
        let ended = self.props.borrow().eof;
        self.mix_filter_failed.set(false);
        self.opening_seek.set(None);
        match &next {
            Route::Graph { graph, .. } => {
                if let Some(paused) = opening_pause {
                    let start_at = RESUME_PENDING.with(|r| r.get()).unwrap_or(0.0);
                    self.opening_seek.set(Some((start_at, paused)));
                }
                let rc = self.set_str_tagged("lavfi-complex", graph, TAG_MIX_FILTER);
                if rc < 0 {
                    self.opening_seek.set(None);
                    self.mix_filter_failed.set(true);
                }
            }
            _ => self.set_str("lavfi-complex", ""),
        }
        self.set_str("aid", &aid);
        if let Some(paused) = opening_pause {
            if !matches!(&next, Route::Graph { .. }) {
                self.pause(paused);
            }
        } else if ended {
            self.cmd(&["seek", "0", "absolute"]);
            self.pause(false);
        }
        self.route = next;
    }
    fn is_paused(&self) -> bool { self.opening_pause.unwrap_or_else(|| self.props.borrow().paused) }
}

fn show_mixer(ui: &MainWindow, mixer: &Mixer) {
    let rows = mixer.rows().into_iter().map(|r| PlayerMixRow {
        label: r.label.into(),
        ordinal: r.ordinal.map_or(0, |n| (n + 1) as i32),
        group: r.ordinal.is_none(),
        grouped: r.ordinal.is_none() || mixer.grouped(),
        enabled: r.enabled,
        open: r.level.open,
        muted: r.level.mute,
        solo: r.level.solo,
        gain: r.level.gain,
    }).collect::<Vec<_>>();
    ui.set_player_mix_rows(ModelRc::new(VecModel::from(rows)));
    ui.set_player_overlap(mixer.overlapping());
}

fn sync_shared_mixer_ui(ui: &MainWindow, mixer: &SharedMixer) {
    let rows = mixer
        .visible_rows()
        .into_iter()
        .map(|r| SharedMixerRow {
            id: r.id.into(),
            label: r.label.into(),
            detail: r.detail.into(),
            is_group: r.is_group,
            indented: r.indented,
            expandable: r.expandable,
            expanded: r.expanded,
            volume: r.volume,
            muted: r.muted,
            effectively_muted: r.effectively_muted,
            stream_ordinal: r.stream_ordinal,
        })
        .collect::<Vec<_>>();
    // Update the existing VecModel in-place whenever row IDs match so Slint never
    // tears down active AccentSlider TouchAreas mid-drag.
    let current = ui.get_shared_mixer_rows();
    let same_layout = current.row_count() == rows.len()
        && rows
            .iter()
            .enumerate()
            .all(|(i, r)| current.row_data(i).is_some_and(|c| c.id == r.id));
    if same_layout {
        if let Some(model) = current.as_any().downcast_ref::<VecModel<SharedMixerRow>>() {
            for (i, row) in rows.into_iter().enumerate() {
                if current.row_data(i).as_ref() != Some(&row) {
                    model.set_row_data(i, row);
                }
            }
        } else {
            ui.set_shared_mixer_rows(ModelRc::new(VecModel::from(rows)));
        }
    } else {
        ui.set_shared_mixer_rows(ModelRc::new(VecModel::from(rows)));
    }
    ui.set_shared_mixer_master_volume(mixer.master_volume);
    ui.set_shared_mixer_master_muted(mixer.master_muted);
    ui.set_shared_mixer_limiter_active(mixer.needs_limiter());
}

fn sync_active_export_snapshots(comp: &AudioComposition, mixer: Option<&SharedMixer>, track_count: usize) {
    let heard = comp.scaled_by_master(mixer.map_or(1.0, SharedMixer::effective_master_gain));
    ACTIVE_COMPOSITION.with(|cell| {
        *cell.borrow_mut() = (comp.clone(), heard.items().iter().filter(|item| item.is_audible()).cloned().collect());
    });
    ACTIVE_MIXER_EXPORT.with(|cell| {
        *cell.borrow_mut() = mixer.map(|m| m.export_db_gains(track_count));
    });
}

fn sync_imported_audio_ui(ui: &MainWindow, comp: &AudioComposition, mixer: Option<&SharedMixer>, track_count: usize) {
    let rows = comp
        .items()
        .iter()
        .map(|item| {
            let label = item
                .source_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "Audio".to_string());
            let dur = item.trimmed_duration_ms().unwrap_or(2_000) as f32;
            ImportedAudioRow {
                id: item.id as i32,
                label: label.into(),
                start_ms: item.timeline_start_ms as f32,
                duration_ms: dur,
                in_trim_ms: item.in_trim_ms as f32,
                out_trim_ms: item.out_trim_ms.unwrap_or(0) as f32,
                volume: item.volume,
                muted: item.muted,
                fade_in_ms: item.fade_in_ms as f32,
                fade_out_ms: item.fade_out_ms as f32,
            }
        })
        .collect::<Vec<_>>();
    ui.set_editor_added_audio(comp.items().iter().any(ImportedAudioItem::is_audible));
    let current = ui.get_imported_audio();
    let same_layout = current.row_count() == rows.len()
        && rows
            .iter()
            .enumerate()
            .all(|(i, r)| current.row_data(i).is_some_and(|c| c.id == r.id));
    if same_layout {
        if let Some(model) = current.as_any().downcast_ref::<VecModel<ImportedAudioRow>>() {
            for (i, row) in rows.into_iter().enumerate() {
                if current.row_data(i).as_ref() != Some(&row) {
                    model.set_row_data(i, row);
                }
            }
        } else {
            ui.set_imported_audio(ModelRc::new(VecModel::from(rows)));
        }
    } else {
        ui.set_imported_audio(ModelRc::new(VecModel::from(rows)));
    }
    sync_active_export_snapshots(comp, mixer, track_count);
    crate::refresh_editor_audio(ui);
}

/// Probe an imported audio file's duration in milliseconds via `ffprobe` (best-effort).
fn probe_audio_duration_ms(path: &str) -> Option<u64> {
    let out = std::process::Command::new("ffprobe")
        .args([
            "-v", "error", "-show_entries", "format=duration",
            "-of", "default=noprint_wrappers=1:nokey=1", path,
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let secs: f64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    if secs.is_finite() && secs > 0.0 {
        Some((secs * 1000.0).round() as u64)
    } else {
        None
    }
}

/// Pure helper (unit-tested): choose the mpv seek mode for Quick Editor seeks.
/// When a Compose preview WAV (`audio-files` + `lavfi-complex`) is active, use `"absolute"`
/// (matching mpv IPC `seek <t> absolute`) so mpv flushes and re-aligns the external audio track
/// cleanly instead of hr-seeking with stale lavfi audio buffers.
pub(crate) fn editor_seek_mode(has_compose_preview: bool) -> &'static str {
    if has_compose_preview {
        "absolute"
    } else {
        "absolute+exact"
    }
}

/// Pure helper (unit-tested): build an mpv `lavfi-complex` filtergraph combining recorded
/// `SharedMixer` streams (`recorded_aids`) with a single pre-rendered timeline-aligned preview WAV
/// (`aid` = `max(recorded_aids) + 1`). No `atrim`/`adelay` is applied on the external track because
/// the pre-rendered WAV already has time 0 == clip time 0, so seeks stay in sync automatically.
pub(crate) fn build_compose_lavfi(
    mixer: &SharedMixer,
    recorded_aids: &[i64],
    has_preview_wav: bool,
) -> Option<String> {
    if !has_preview_wav {
        return None;
    }

    let mut chains = Vec::new();
    let mut labels = Vec::new();
    for (ord, &aid) in recorded_aids.iter().enumerate() {
        let g = mixer.effective_stream_gain(ord);
        if g > 0.0001 {
            let lbl = format!("[rec{ord}]");
            chains.push(format!("[aid{aid}]volume={g:.4}{lbl}"));
            labels.push(lbl);
        }
    }
    let preview_aid = recorded_aids.iter().copied().max().unwrap_or(0) + 1;
    chains.push(format!("[aid{preview_aid}]anull[imp0]"));
    labels.push("[imp0]".to_string());

    if labels.len() == 1 {
        chains.push(format!("{}alimiter=limit=0.95:attack=5:release=50[ao]", labels[0]));
    } else {
        chains.push(format!(
            "{}amix=inputs={}:duration=longest:dropout_transition=0:normalize=0,alimiter=limit=0.95:attack=5:release=50[ao]",
            labels.concat(),
            labels.len()
        ));
    }
    Some(chains.join(";"))
}

fn preview_wav_path_for_hash(hash: u64) -> PathBuf {
    let dir = std::env::temp_dir().join("shadowless-compose-preview");
    let _ = std::fs::create_dir_all(&dir);
    dir.join(format!("compose-{hash:016x}.wav"))
}

fn cleanup_stale_preview_wavs(keep: Option<&Path>) {
    let dir = std::env::temp_dir().join("shadowless-compose-preview");
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if keep.is_some_and(|k| k == path) {
            continue;
        }
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("compose-") && n.ends_with(".wav"))
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Apply `SharedMixer::mpv_route` (or, when audible Compose imported items exist, reuse or
/// off-thread pre-render a content-hashed full-mix preview WAV and play it as `aid=<external>`
/// with NO `lavfi-complex` so seek, pause, and speed stay natively synchronized in mpv).
unsafe fn apply_shared_route(m: &mut Mpv, ui: Option<&MainWindow>) {
    if m.held { m.shared_route_dirty = true; return; }   // applied when the clip is loaded again
    let Some(mixer) = &m.shared_mixer else { return };
    let dur_ms = (m.duration().max(0.0) * 1000.0).round() as u64;
    let recorded_gains: Vec<(usize, f32)> = (0..m.shared_track_ids.len())
        .map(|ord| (ord, mixer.effective_stream_gain(ord)))
        .collect();

    if !m.file.is_empty() {
        let scaled_comp = m.composition.scaled_by_master(mixer.effective_master_gain());
        let hash = composition_preview_hash(&scaled_comp, Path::new(&m.file), dur_ms, &recorded_gains);
        let next_wav = preview_wav_path_for_hash(hash);
        if let Some(args) = build_full_mix_preview_wav_plan(
            &scaled_comp,
            Path::new(&m.file),
            dur_ms,
            &recorded_gains,
            &next_wav,
        ) {
            m.preview_gen = m.preview_gen.wrapping_add(1);
            let gen = m.preview_gen;
            let weak = ui.map(|u| u.as_weak());
            // G2 cache hit: reuse identical content-hashed WAV without re-rendering.
            if next_wav.is_file() {
                eprintln!("player: reusing cached compose preview wav: {}", next_wav.display());
                cleanup_stale_preview_wavs(Some(&next_wav));
                if let Some(weak) = weak {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(u) = weak.upgrade() {
                            PREVIEW_WAV_HOOK.with(|hook| {
                                if let Some(f) = hook.borrow().as_ref() {
                                    f(&u, gen, Ok(next_wav));
                                }
                            });
                        }
                    });
                }
                return;
            }
            // Keep the previous WAV playing while the new full-mix WAV renders off the UI thread.
            let clip = m.clip.clone();
            std::thread::spawn(move || {
                let started = std::time::Instant::now();
                let status = std::process::Command::new("ffmpeg").args(&args).spawn().and_then(|mut child| loop {
                    if let Some(status) = child.try_wait()? { break Ok(status); }
                    // It reads the clip, so it would block the replacement.
                    if crate::media_jobs::being_replaced(&clip) { let _ = child.kill(); break child.wait(); }
                    std::thread::sleep(Duration::from_millis(20));
                });
                let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                let result = match status {
                    Ok(s) if s.success() => {
                        eprintln!(
                            "player: full-mix preview wav rendered in {elapsed_ms:.1} ms: {}",
                            next_wav.display()
                        );
                        cleanup_stale_preview_wavs(Some(&next_wav));
                        Ok(next_wav)
                    }
                    other => {
                        let _ = std::fs::remove_file(&next_wav);
                        Err(format!("ffmpeg full-mix preview failed after {elapsed_ms:.1} ms: {other:?}"))
                    }
                };
                if let Some(weak) = weak {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(u) = weak.upgrade() {
                            PREVIEW_WAV_HOOK.with(|hook| {
                                if let Some(f) = hook.borrow().as_ref() {
                                    f(&u, gen, result);
                                }
                            });
                        }
                    });
                }
            });
            return;
        }
    }

    m.preview_gen = m.preview_gen.wrapping_add(1);
    m.preview_wav = None;
    cleanup_stale_preview_wavs(None);
    m.set_str("audio-files", "");
    if m.live_mix_tracks.as_deref() != Some(&m.shared_track_ids) {
        let Some(mixer) = &m.shared_mixer else { return };
        let (aid, lc) = build_live_mixer_inputs(&m.shared_track_ids, m.duration());
        let af = build_live_mixer_af(mixer, m.shared_track_ids.len());
        m.mix_filter_failed.set(false);
        m.set_str("af", &af);
        let paused_after = m.opening_pause.take();
        if !lc.is_empty() && (paused_after.is_some() || (m.opened.elapsed() < Duration::from_secs(2) && m.time_pos() < 0.5)) {
            let start_at = RESUME_PENDING.with(|r| r.get()).unwrap_or(0.0);
            m.opening_seek.set(Some((start_at, paused_after.unwrap_or_else(|| m.is_paused()))));
        }
        let rc = m.set_str_tagged("lavfi-complex", &lc, TAG_MIX_FILTER);
        if rc < 0 {
            m.opening_seek.set(None);
            m.mix_filter_failed.set(true);
        }
        m.set_str("aid", &aid);
        m.live_mix_tracks = Some(m.shared_track_ids.clone());
        m.route = if lc.is_empty() {
            m.shared_track_ids.first().copied().map_or(Route::Silent, Route::Direct)
        } else {
            Route::Graph {
                graph: lc,
                fallback: m.shared_track_ids.first().copied().unwrap_or(1),
            }
        };
        if let Some(paused) = paused_after {
            if !matches!(m.route, Route::Graph { .. }) {
                m.pause(paused);
            }
        }
    } else {
        m.push_live_mixer_gains();
    }
}

/// Whether libmpv and everything it imports can be loaded. Windows delay-loads libmpv-2.dll (see build.rs), so this
/// must succeed before the first libmpv call; elsewhere libmpv is a normal dependency and always present.
pub fn available() -> Result<(), String> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::LibraryLoader::{
            LoadLibraryExW, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
        };
        // Prefer libmpv-2.dll bundled next to the executable so PATH conflicts cannot break playback.
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let bundled = dir.join("libmpv-2.dll");
                if bundled.is_file() {
                    let wide: Vec<u16> = bundled.to_string_lossy().encode_utf16().chain([0]).collect();
                    let module = unsafe {
                        LoadLibraryExW(
                            wide.as_ptr(),
                            std::ptr::null_mut(),
                            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
                        )
                    };
                    if !module.is_null() {
                        return Ok(());
                    }
                }
            }
        }
        let name: Vec<u16> = "libmpv-2.dll\0".encode_utf16().collect();
        // SAFETY: a NUL-terminated wide string; the module stays loaded for the delay-load helper to reuse.
        let module = unsafe { LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_DEFAULT_DIRS) };
        if module.is_null() {
            return Err(format!("libmpv-2.dll could not be loaded ({})", std::io::Error::last_os_error()));
        }
    }
    Ok(())
}

/// Wires the player page: open (by clip file name in `clips_dir`), pause, seek, leave.
pub fn attach(ui: &MainWindow, clips_dir: Option<PathBuf>, core: Option<PathBuf>) -> slint::Timer {
    unsafe { libc::setlocale(libc::LC_NUMERIC, c"C".as_ptr()) }; // libmpv refuses other numeric locales
    let mpv = Rc::new(RefCell::new(unsafe { Mpv::new(|set| {
        set("vo", "libmpv");
        // Recordings exclude the player by this name (Linux); Windows excludes it by process.
        set("audio-client-name", shadowless_client::OWN_PLAYER_AUDIO_NAME);
        if let Ok(path) = std::env::var("SHADOWLESS_MPV_LOG") {
            set("msg-level", "all=v");
            set("log-file", &path);
        }
        let default_hwdec = if cfg!(windows) { "auto-copy" } else { "auto-safe" };
        set("hwdec", &std::env::var("SHADOWLESS_HWDEC").unwrap_or(default_hwdec.into()));
        set("ao", &std::env::var("SHADOWLESS_AO").unwrap_or(if cfg!(windows) { "wasapi,null" } else { "pipewire,null" }.into()));
    }) }));
    let weak_ptr = Box::into_raw(Box::new(ui.as_weak())) as *mut c_void;
    {
        let mpv = mpv.clone();
        let last_size = Cell::new((0u32, 0u32, false));
        // Editor video hole reported by the page (window logical px); None until the page reports it or after leaving the editor.
        let video_rect: Rc<Cell<Option<crate::video_geometry::Rect>>> = Rc::new(Cell::new(None));
        { let rect = video_rect.clone(); let w = ui.as_weak(); ui.on_editor_video_rect(move |x, y, ww, h| {
            let next = Some((x, y, ww, h));
            if rect.get() != next { rect.set(next); if let Some(u) = w.upgrade() { u.window().request_redraw(); } }
        }); }
        let last_rect: Cell<Option<crate::video_geometry::Rect>> = Cell::new(None);
        let gl_holder: RefCell<Option<Gl>> = RefCell::new(None);
        let w = ui.as_weak();
        ui.window().set_rendering_notifier(move |state, api| {
            // The resolver reference is only valid during this call: refresh it on every notification.
            if let slint::GraphicsAPI::NativeOpenGL { get_proc_address } = api {
                GPA.with(|g| g.set(Some(unsafe { std::mem::transmute::<&dyn Fn(&CStr) -> *const c_void, *const dyn Fn(&CStr) -> *const c_void>(get_proc_address) })));
            }
            #[cfg(windows)]
            if let Some(ui) = w.upgrade() { crate::on_windows_frame(&ui, &state); }
            match state {
                slint::RenderingState::RenderingSetup => unsafe { *gl_holder.borrow_mut() = Some(Gl::load()); },
                slint::RenderingState::BeforeRendering => unsafe {
                    let Some(ui) = w.upgrade() else { return };
                    let page = ui.get_page(); let on_editor = page == "editor"; let on_player = page == "player" || on_editor;
                    {
                        let mut m = mpv.borrow_mut();
                        if m.ctx.is_null() {
                            // A load requested before the user left must not start (and play) on a page that has no player.
                            if !on_player { m.pending = None; }
                            if let Some(f) = m.pending.take() {
                                if m.create_ctx(weak_ptr) {
                                    // Reset cached margin geometry so a recreated mpv context always applies margins on frame 0.
                                    last_size.set((0, 0, false));
                                    m.start_load(&f);
                                    ui.set_player_error("".into());
                                }
                                else { ui.set_player_error("Playback is unavailable: libmpv could not start its OpenGL renderer.".into()); }
                            }
                        } else if m.release && !on_player { m.free_ctx(); }
                    }
                    let m = mpv.borrow();
                    let glb = gl_holder.borrow();
                    if let (Some(gl), false, true) = (glb.as_ref(), m.ctx.is_null(), on_player) {
                        let size = ui.window().size();
                        let scale = ui.window().scale_factor();
                        let hole = video_rect.get();
                        if last_size.get() != (size.width, size.height, on_editor) || last_rect.get() != hole {
                            last_size.set((size.width, size.height, on_editor));
                            last_rect.set(hole);
                            let logical = (size.width as f32 / scale, size.height as f32 / scale);
                            m.set_str("video-margin-ratio-left", "0");
                            m.set_str("video-margin-ratio-right", "0");
                            if on_editor || hole.is_some() {
                                // Editor / player: the page reports its transparent video hole; until the first report keep the old strip (80 px header + 220 px).
                                let fallback = (0.0, 124.0, logical.0, (logical.1 - 124.0 - 242.0).max(60.0));
                                if let Some([l, r, t, b]) = crate::video_geometry::margins(hole.unwrap_or(fallback), logical) {
                                    m.set_str("video-margin-ratio-left", &format!("{l}"));
                                    m.set_str("video-margin-ratio-right", &format!("{r}"));
                                    m.set_str("video-margin-ratio-top", &format!("{t}"));
                                    m.set_str("video-margin-ratio-bottom", &format!("{b}"));
                                }
                            } else {
                                // Shell geometry: 80 px header + 44 px player header on top, 190 px transport + 52 px footer below; no sidebar.
                                m.set_str("video-margin-ratio-top", &format!("{}", (80.0 + 44.0) / size.height as f64));
                                m.set_str("video-margin-ratio-bottom", &format!("{}", (190.0 + 52.0) / size.height as f64));
                            }
                        }
                        gl.with_mpv_state(|cur_fb, _vp| {
                            let mut fbo = mpv_opengl_fbo { fbo: cur_fb, w: size.width as c_int, h: size.height as c_int, internal_format: 0 };
                            let mut flip: c_int = if cur_fb == 0 { 1 } else { 0 };
                            let mut p = [mpv_render_param { type_: mpv_render_param_type_MPV_RENDER_PARAM_OPENGL_FBO, data: &mut fbo as *mut _ as *mut c_void },
                                mpv_render_param { type_: mpv_render_param_type_MPV_RENDER_PARAM_FLIP_Y, data: &mut flip as *mut _ as *mut c_void },
                                mpv_render_param { type_: mpv_render_param_type_MPV_RENDER_PARAM_INVALID, data: std::ptr::null_mut() }];
                            // ADVANCED_CONTROL contract: process pending update flags before every render.
                            let _ = mpv_render_context_update(m.ctx);
                            mpv_render_context_render(m.ctx, p.as_mut_ptr());
                        });
                    }
                },
                slint::RenderingState::RenderingTeardown => unsafe { mpv.borrow_mut().free_ctx(); },
                _ => {}
            }
        }).expect("OpenGL rendering notifier (femtovg renderer required for libmpv)");
    }
    {
        let (mpv, w) = (mpv.clone(), ui.as_weak());
        ui.on_open_clip(move |name| {
            let Some(u) = w.upgrade() else { return };
            // The library folder can change while the app runs (Settings > Storage): use Core's effective folder, the launch option is only the fallback.
            let Some(dir) = crate::clips_root().or_else(|| clips_dir.clone()) else { return };
            u.set_player_mix_rows(ModelRc::default());
            u.set_player_mix_error(false);
            u.set_player_overlap(false);
            u.set_position(0.0);
            u.set_editor_playhead_ms(0.0);
            let mut m = mpv.borrow_mut();
            m.player_page = u.get_page() == "player";
            m.opening_pause = None;
            m.held = false;
            m.clip = name.to_string();
            m.mixer = None;
            m.shared_mixer = None;
            m.shared_route_dirty = false;
            m.live_mix_tracks = None;
            m.frame_ready_for_file.set(false);
            m.used_probe = false;
            m.mix_dirty = false;
            m.clip_revision = None;
            m.preview_gen = m.preview_gen.wrapping_add(1);
            m.preview_wav = None;
            cleanup_stale_preview_wavs(None);
            PARKED_MIX.with(|cell| *cell.borrow_mut() = None);
            m.composition = PARKED_COMPOSITION.with(|cell| cell.borrow_mut().take())
                .filter(|(clip, ..)| clip == name.as_str()).map_or_else(AudioComposition::new, |(_, items, _)| items);
            sync_imported_audio_ui(&u, &m.composition, None, 0);
            // Names come from the library list; never let one escape the clips folder.
            let file = match resolve_clip(&dir, name.as_str()) {
                ClipPath::Invalid => { crate::input_playback::open(&u, None); return }
                ClipPath::Missing(path) => {
                    crate::input_playback::open(&u, None);
                    eprintln!("player: clip not found: {} (library folder {})", base(&path.to_string_lossy()), base(&dir.to_string_lossy()));
                    unsafe {
                        m.cmd(&["stop"]); m.pending = None; m.release = false;
                        m.file = path.to_string_lossy().into_owned(); m.opened = std::time::Instant::now(); m.awaiting_start.set(false);
                        *m.props.borrow_mut() = Props { failed: true, fail_reason: "file not found in the library folder".into(), ..Props::default() };
                    }
                    if let Some(u) = w.upgrade() { u.set_player_error(crate::localize_message(&u, crate::missing_clip_message())); u.set_paused(true); u.window().request_redraw(); }
                    if let Some(actions) = crate::staging::current_actions() {
                        let _ = actions.try_send(crate::worker::Command::RefreshLibrary);
                    }
                    return;
                }
                ClipPath::Ok(path) => path.to_string_lossy().into_owned(),
            };
            crate::input_playback::open(&u, Some(std::path::Path::new(&file)));
            m.clip_revision = ClipRevision::read(&file);
            u.set_player_error("".into());
            unsafe {
                if m.player_page {
                    let slot = Arc::new(Mutex::new(None));
                    m.probe = slot.clone();
                    let (core, clip) = (core.clone(), name.to_string());
                    std::thread::spawn(move || {
                        let found = core.and_then(|core| shadowless_client::Client::connect(&core)
                            .and_then(|mut c| c.probe(&clip)).ok())
                            .or_else(|| {
                                // mpv can omit MP4 handler names, including the legacy exclusion markers.
                                use shadowless_media::{CancellationToken, MediaService, ToolPaths};
                                MediaService::new(&dir, ToolPaths::default()).ok()?
                                    .probe(Path::new(&clip), &CancellationToken::new()).ok()
                            }).map(ProbeAudio::from).unwrap_or_default();
                        if let Ok(mut slot) = slot.lock() { *slot = Some(found); }
                    });
                } else {
                    m.probe = Default::default();
                }
                m.release = false;
                if m.ctx.is_null() { m.pending = Some(file); } else { m.start_load(&file); }
            }
            u.set_paused(false);
            u.window().request_redraw();
        });
    }
    {
        let (mpv, w) = (mpv.clone(), ui.as_weak());
        ui.on_toggle_pause(move || unsafe {
            let paused = mpv.borrow_mut().toggle_player_pause();
            if let Some(u) = w.upgrade() { u.set_paused(paused); }
        });
    }
    { let mpv = mpv.clone(); ui.on_seek(move |f| unsafe { let m = mpv.borrow(); m.seek_player(f as f64 * m.duration()); }); }
    {
        let (mpv, w) = (mpv.clone(), ui.as_weak());
        ui.on_leave_player(move || unsafe {
            let mut m = mpv.borrow_mut();
            m.cmd(&["stop"]);
            m.pending = None;
            m.release = true;
            m.file.clear();
            m.mixer = None;
            m.shared_mixer = None;
            m.shared_route_dirty = false;
            m.live_mix_tracks = None;
            m.frame_ready_for_file.set(false);
            m.preview_gen = m.preview_gen.wrapping_add(1);
            m.preview_wav = None;
            cleanup_stale_preview_wavs(None);
            m.composition = AudioComposition::new();
            m.set_str("af", "");
            m.set_str("audio-files", "");
            if OVERLAY_HIDDEN.with(|h| h.get()) { m.free_ctx(); } else { forget_parked_composition(); }
            if let Some(u) = w.upgrade() {
                sync_imported_audio_ui(&u, &m.composition, None, 0);
                u.window().request_redraw();
            } else {
                sync_active_export_snapshots(&AudioComposition::new(), None, 0);
            }
        });
    }
    // Playback speed: the original editor's steps, 1x by default. The button cycles faster and wraps to the slowest.
    {
        const SPEEDS: [f64; 7] = [0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 2.0];
        let (mpv, w) = (mpv.clone(), ui.as_weak());
        let index = Rc::new(Cell::new(3usize));
        let hide = Rc::new(slint::Timer::default());
        ui.on_change_speed(move |dir| unsafe {
            let Some(u) = w.upgrade() else { return };
            let next = (index.get() as i32 + dir).rem_euclid(SPEEDS.len() as i32) as usize;
            index.set(next);
            let text = format!("{}x", SPEEDS[next]);
            mpv.borrow().set_str("speed", &format!("{}", SPEEDS[next]));
            u.set_speed_text(text.into());
            u.set_speed_shown(true);
            let w = w.clone();
            hide.start(slint::TimerMode::SingleShot, Duration::from_millis(1250), move || { if let Some(u) = w.upgrade() { u.set_speed_shown(false); } });
        });
    }
    // Previous/next replay follow the library order shown on the dashboard.
    {
        let step = |w: &slint::Weak<MainWindow>, delta: i32| {
            let Some(u) = w.upgrade() else { return };
            let clips = u.get_clips();
            let names: Vec<String> = clips.iter().map(|c| c.name.to_string()).collect();
            let Some(at) = names.iter().position(|n| *n == u.get_current_name().as_str()) else { return };
            let Some(name) = usize::try_from(at as i32 + delta).ok().and_then(|i| names.get(i)) else { return };
            u.set_current_name(name.as_str().into());
            u.invoke_open_clip(name.as_str().into());
        };
        let w = ui.as_weak();
        ui.on_previous_replay(move || step(&w, -1));
        let w = ui.as_weak();
        ui.on_next_replay(move || step(&w, 1));
    }
    // The timer applies at most one audio change at a time, after mpv confirms the file loaded.
    {
        let (mpv, w) = (mpv.clone(), ui.as_weak());
        ui.on_player_mix_action(move |i, action| {
            let Some(u) = w.upgrade() else { return };
            let action = match action.as_str() {
                "open" => Action::Expand,
                "mute" => Action::Mute,
                "solo" => Action::Solo,
                "gain-" => Action::Gain(-10),
                "gain+" => Action::Gain(10),
                _ => return,
            };
            let mut m = mpv.borrow_mut();
            let Some(mixer) = m.mixer.as_mut() else { return };
            let Some(row) = mixer.rows().into_iter().nth(i as usize).filter(|r| r.enabled) else { return };
            mixer.edit(&row.target, action);
            show_mixer(&u, mixer);
            let prefs = mixer.prefs.clone();
            let file = m.file.clone();
            let revision = m.clip_revision;
            m.mixes.insert(file, (revision, prefs));
            if !matches!(action, Action::Expand) {
                m.mix_dirty = true;
                u.set_player_mix_error(false);
            }
        });
    }
    { let mpv = mpv.clone(); ui.on_set_player_volume(move |v| unsafe { mpv.borrow().set_str("volume", &format!("{}", mpv_volume(v))); }); }
    { let (mpv, w) = (mpv.clone(), ui.as_weak()); ui.on_toggle_player_mute(move || unsafe { if let Some(u) = w.upgrade() { let on = !u.get_player_muted(); u.set_player_muted(on); mpv.borrow().set_str("mute", if on { "yes" } else { "no" }); } }); }
    // 0.4.1 Shared Audio Mixer callbacks (used by both Main Player and Quick Editor)
    {
        {
            let mpv = mpv.clone();
            PREVIEW_WAV_HOOK.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |u: &MainWindow, gen: u64, res: Result<PathBuf, String>| {
                    let mut m = mpv.borrow_mut();
                    if gen != m.preview_gen {
                        if let Ok(stale) = res {
                            let _ = std::fs::remove_file(stale);
                        }
                        return;
                    }
                    match res {
                        Ok(wav) => {
                            if let Some(old) = m.preview_wav.replace(wav.clone()) {
                                let _ = std::fs::remove_file(old);
                            }
                            let audio_files = wav.to_string_lossy().into_owned();
                            let external_aid = m.shared_track_ids.iter().copied().max().unwrap_or(0) + 1;
                            let pos = m.time_pos().max(0.0);
                            let paused = m.is_paused();
                            eprintln!("player: loading full-mix compose wav={audio_files:?} aid={external_aid} start={pos:.3}s paused={paused}");
                            unsafe {
                                m.live_mix_tracks = None;
                                m.set_str("af", "");
                                m.set_str("lavfi-complex", "");
                                if !m.file.is_empty() {
                                    m.opened = std::time::Instant::now();
                                    m.cmd(&[
                                        "loadfile",
                                        &m.file,
                                        "replace",
                                        "-1",
                                        &format!(
                                            "start={pos:.3},pause={},audio-files=%{}%{},aid={external_aid},lavfi-complex=",
                                            if paused { "yes" } else { "no" },
                                            audio_files.len(),
                                            audio_files
                                        ),
                                    ]);
                                }
                            }
                            u.set_editor_monitor_error(false);
                        }
                        Err(why) => {
                            eprintln!("player: {why}");
                            u.set_editor_monitor_error(true);
                        }
                    }
                }));
            });
        }
        let debounce = Rc::new(slint::Timer::default());
        let route_pending = Rc::new(Cell::new(false));
        let schedule_route = {
            let (mpv, debounce, route_pending, w) = (mpv.clone(), debounce.clone(), route_pending.clone(), ui.as_weak());
            Rc::new(move || {
                route_pending.set(true);
                let (mpv, route_pending, w) = (mpv.clone(), route_pending.clone(), w.clone());
                debounce.start(slint::TimerMode::SingleShot, Duration::from_millis(160), move || unsafe {
                    route_pending.set(false);
                    let u = w.upgrade();
                    apply_shared_route(&mut mpv.borrow_mut(), u.as_ref());
                });
            })
        };
        let apply_route_now = {
            let (mpv, debounce, route_pending, w) = (mpv.clone(), debounce.clone(), route_pending.clone(), ui.as_weak());
            Rc::new(move || unsafe {
                debounce.stop();
                route_pending.set(false);
                let u = w.upgrade();
                apply_shared_route(&mut mpv.borrow_mut(), u.as_ref());
            })
        };
        let commit_mixer = {
            let (mpv, w, schedule_route, apply_route_now) = (mpv.clone(), ui.as_weak(), schedule_route.clone(), apply_route_now.clone());
            Rc::new(move |apply: bool, immediate: bool, edit: &dyn Fn(&mut SharedMixer)| {
                let Some(u) = w.upgrade() else { return };
                let mut m = mpv.borrow_mut();
                let Some(mixer) = m.shared_mixer.as_mut() else { return };
                edit(mixer);
                sync_shared_mixer_ui(&u, mixer);
                let prefs = mixer.snapshot_prefs();
                let file = m.file.clone();
                let rev = m.clip_revision;
                let track_count = m.shared_track_ids.len();
                let comp = m.composition.clone();
                let live_fast_path = m.composition.is_empty()
                    && m.live_mix_tracks.as_deref() == Some(&m.shared_track_ids);
                m.shared_prefs.insert(file, (rev, prefs));
                sync_active_export_snapshots(&comp, m.shared_mixer.as_ref(), track_count);
                if apply && live_fast_path {
                    unsafe { m.push_live_mixer_gains(); }
                    return;
                }
                drop(m);
                if apply {
                    if immediate {
                        apply_route_now();
                    } else {
                        schedule_route();
                    }
                }
            })
        };
        { let c = commit_mixer.clone(); ui.on_shared_mixer_toggle_expand(move |i| c(false, false, &|m| m.toggle_row_expand(i as usize))); }
        { let c = commit_mixer.clone(); ui.on_shared_mixer_toggle_mute(move |i| c(true, true, &|m| m.toggle_row_mute(i as usize))); }
        { let c = commit_mixer.clone(); ui.on_shared_mixer_set_volume(move |i, v| c(true, false, &|m| m.set_row_volume(i as usize, v))); }
        { let c = commit_mixer.clone(); ui.on_shared_mixer_toggle_master_mute(move || c(true, true, &|m| m.toggle_master_mute())); }
        { let c = commit_mixer.clone(); ui.on_shared_mixer_set_master_volume(move |v| c(true, false, &|m| m.set_master_volume(v))); }
        { let c = commit_mixer.clone(); ui.on_shared_mixer_reset_master(move || c(true, true, &|m| m.reset_master())); }
        { let c = commit_mixer.clone(); ui.on_shared_mixer_reset_row(move |i| c(true, true, &|m| m.reset_row(i as usize))); }
        {
            let (route_pending, apply_route_now) = (route_pending.clone(), apply_route_now.clone());
            ui.on_shared_mixer_commit(move || {
                if route_pending.get() {
                    apply_route_now();
                }
            });
        }

        // 0.4.1 Quick Editor Compose callbacks (non-destructive imported audio + debounced mpv sync)
        {
            let (mpv, schedule_route) = (mpv.clone(), schedule_route.clone());
            IMPORT_AUDIO_HOOK.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |u: &MainWindow, path: String| {
                    let start_ms = u.get_editor_playhead_ms().max(0.0) as u64;
                    let mut item = ImportedAudioItem::new(&path, start_ms);
                    item.out_trim_ms = probe_audio_duration_ms(&path);
                    let mut m = mpv.borrow_mut();
                    if m.composition.add(item).is_ok() {
                        let track_count = m.shared_track_ids.len();
                        sync_imported_audio_ui(u, &m.composition, m.shared_mixer.as_ref(), track_count);
                        drop(m);
                        schedule_route();
                    }
                }));
            });
            let w = ui.as_weak();
            ui.on_request_import_audio(move || {
                let Some(u) = w.upgrade() else { return };
                #[cfg(debug_assertions)]
                if let Ok(dev_path) = std::env::var("SHADOWLESS_DEV_IMPORT_AUDIO") {
                    if !dev_path.is_empty() {
                        IMPORT_AUDIO_HOOK.with(|hook| {
                            if let Some(f) = hook.borrow().as_ref() {
                                f(&u, dev_path);
                            }
                        });
                        return;
                    }
                }
                crate::dialogs::pick_audio(&u, move |u, picked| {
                    if let Ok(Some(path)) = picked {
                        IMPORT_AUDIO_HOOK.with(|hook| {
                            if let Some(f) = hook.borrow().as_ref() {
                                f(u, path);
                            }
                        });
                    }
                });
            });
        }
        let edit_comp = {
            let (mpv, w, schedule_route) = (mpv.clone(), ui.as_weak(), schedule_route.clone());
            Rc::new(move |edit: &dyn Fn(&mut AudioComposition)| {
                let Some(u) = w.upgrade() else { return };
                let mut m = mpv.borrow_mut();
                edit(&mut m.composition);
                let track_count = m.shared_track_ids.len();
                sync_imported_audio_ui(&u, &m.composition, m.shared_mixer.as_ref(), track_count);
                drop(m);
                schedule_route();
            })
        };
        // G1: move updates visual position immediately without re-rendering preview WAV;
        // commit_imported_audio_move triggers the debounced preview render once on release.
        {
            let (mpv, w) = (mpv.clone(), ui.as_weak());
            ui.on_move_imported_audio(move |id, ms| {
                let Some(u) = w.upgrade() else { return };
                let mut m = mpv.borrow_mut();
                m.composition.move_item(id as u64, ms.max(0.0) as u64);
                let track_count = m.shared_track_ids.len();
                sync_imported_audio_ui(&u, &m.composition, m.shared_mixer.as_ref(), track_count);
            });
        }
        { let e = edit_comp.clone(); ui.on_commit_imported_audio_move(move |id, ms| e(&|c| { c.move_item(id as u64, ms.max(0.0) as u64); })); }
        { let e = edit_comp.clone(); ui.on_trim_imported_audio(move |id, a, b| e(&|c| { let _ = c.trim_item(id as u64, a.max(0.0) as u64, (b > a).then_some(b as u64)); })); }
        { let e = edit_comp.clone(); ui.on_set_imported_audio_volume(move |id, v| e(&|c| { c.set_volume(id as u64, v); })); }
        { let e = edit_comp.clone(); ui.on_set_imported_audio_fades(move |id, fi, fo| e(&|c| { c.set_fades(id as u64, fi.max(0.0) as u64, fo.max(0.0) as u64); })); }
        { let e = edit_comp.clone(); ui.on_toggle_imported_audio_mute(move |id| e(&|c| {
            if let Some(cur) = c.items().iter().find(|i| i.id == id as u64).map(|i| i.muted) {
                c.set_muted(id as u64, !cur);
            }
        })); }
        { let e = edit_comp.clone(); ui.on_remove_imported_audio(move |id| e(&|c| { c.remove(id as u64); })); }
        {
            let (mpv, w, apply_route_now) = (mpv.clone(), ui.as_weak(), apply_route_now.clone());
            ui.on_reset_imported_audio(move |id| {
                let Some(u) = w.upgrade() else { return };
                let mut m = mpv.borrow_mut();
                m.composition.set_volume(id as u64, 1.0);
                m.composition.set_muted(id as u64, false);
                let track_count = m.shared_track_ids.len();
                sync_imported_audio_ui(&u, &m.composition, m.shared_mixer.as_ref(), track_count);
                drop(m);
                apply_route_now();
            });
        }
    }
    // Position/duration refresh only while the player page is visible.
    // Editor preview: the same mpv, seek by milliseconds, play/pause and 5 s steps from the editor's keyboard map.
    {
        let (m1, w1) = (mpv.clone(), ui.as_weak());
        // Seek coalescing: a drag emits a seek per mouse event; mpv gets at most one per 40 ms, always the latest target.
        let pending: Rc<Cell<Option<f64>>> = Rc::new(Cell::new(None));
        let gate = Rc::new(slint::Timer::default());
        let send: Rc<dyn Fn()> = {
            let (pending, m1, wk) = (pending.clone(), m1.clone(), w1.clone());
            Rc::new(move || { if let Some(t) = pending.take() {
                // Clamp at dispatch: the trim may have changed while this seek waited for the 40 ms gate (review).
                let t = wk.upgrade().map_or(t, |u| crate::editor_session::clamp_seek(t * 1000.0, u.get_editor_start_ms() as f64, u.get_editor_end_ms() as f64) / 1000.0);
                unsafe {
                    let m = m1.borrow();
                    let mode = editor_seek_mode(m.preview_wav.is_some());
                    m.seek_to(t, mode);
                }
            } })
        };
        ui.on_seek_editor(move |ms| {
            let Some(u) = w1.upgrade() else { return };
            // Legacy parity: a seek (bar, timeline) never leaves the trim selection.
            let to = crate::editor_session::clamp_seek(ms as f64, u.get_editor_start_ms() as f64, u.get_editor_end_ms() as f64);
            if to != ms as f64 { u.set_editor_playhead_ms(to as f32); }
            pending.set(Some(to / 1000.0));
            if gate.running() { return; } // the trailing seek is issued by the timer
            send();
            let again = send.clone();
            gate.start(slint::TimerMode::SingleShot, Duration::from_millis(40), move || again());
        });
        // F3: trim handle drag pauses playback and does an exact seek on release.
        {
            let (mpv, w) = (mpv.clone(), ui.as_weak());
            ui.on_pause_for_trim(move || unsafe {
                mpv.borrow().pause(true);
                if let Some(u) = w.upgrade() { u.set_paused(true); }
            });
        }
        {
            let mpv = mpv.clone();
            ui.on_seek_editor_exact(move |ms| unsafe {
                let m = mpv.borrow();
                let mode = editor_seek_mode(m.preview_wav.is_some());
                m.seek_to(ms as f64 / 1000.0, mode);
            });
        }
        let (m2, w2) = (mpv.clone(), ui.as_weak());
        ui.on_toggle_play(move || unsafe {
            // Quick Editor: Play from outside the trim selection starts at its in point.
            if let Some(u) = w2.upgrade().filter(|u| u.get_page() == "editor" && m2.borrow().is_paused()) {
                let at = u.get_editor_playhead_ms() as f64;
                if let Some(ms) = crate::editor_session::play_from(at, u.get_editor_start_ms() as f64, u.get_editor_end_ms() as f64) {
                    u.set_editor_playhead_ms(ms as f32);
                    let m = m2.borrow();
                    let mode = editor_seek_mode(m.preview_wav.is_some());
                    m.seek_to(ms / 1000.0, mode);
                }
            }
            let paused = m2.borrow_mut().toggle_player_pause();
            if let Some(u) = w2.upgrade() { u.set_paused(paused); }
        });
        let (mpv, w) = (mpv.clone(), ui.as_weak());
        ui.on_step_seek(move |delta| unsafe {
            let Some(u) = w.upgrade() else { return };
            let end = u.get_editor_duration_ms() as f32;
            let to = crate::editor_session::clamp_seek((u.get_editor_playhead_ms() + delta).clamp(0.0, end) as f64,
                u.get_editor_start_ms() as f64, u.get_editor_end_ms() as f64) as f32;
            u.set_editor_playhead_ms(to);
            let m = mpv.borrow();
            m.sync_live_mixer_af_property();
            m.cmd(&["seek", &format!("{}", to as f64 / 1000.0), "absolute+exact"]);
        });
    }
    let tick = slint::Timer::default();
    { let (mpv, w) = (mpv, ui.as_weak()); tick.start(slint::TimerMode::Repeated, Duration::from_millis(100), move || if let Some(u) = w.upgrade() {
        // Playback belongs to the editor/player pages: any other page (Back, Esc, header close, settings...) must not keep
        // audio running. Done here, not in each exit path, so no navigation route can forget it.
        unsafe { mpv.borrow().pump(); }
        if matches!(u.get_page().as_str(), "editor" | "player") {
            let reload = unsafe { mpv.borrow_mut().follow_replace() };
            if reload && u.get_page() == "player" {
                u.invoke_open_clip(u.get_current_name());
            } else if reload {
                // The replace failed: the same clip comes back where it was, paused, with every edit kept.
                RESUME_AT.with(|r| r.set(Some(u.get_editor_playhead_ms().max(0.0) as f64 / 1000.0)));
                let mut m = mpv.borrow_mut();
                let file = m.file.clone();
                m.held = false;
                if m.ctx.is_null() { m.pending = Some(file); u.window().request_redraw(); } else { unsafe { m.start_load(&file); } }
            }
            unsafe {
                let mut m = mpv.borrow_mut();
                // The picture area is covered (opaque) until the CURRENT clip has produced video; a failed or very slow load says so.
                let state = match m.preview() { Preview::Ready => "ready", Preview::Loading => "loading", Preview::Failed => "failed" };
                if u.get_preview_state() != state {
                    u.set_preview_state(state.into());
                    { let c = m.props.borrow(); eprintln!("player: preview {} (file={} duration={:.2} video_w={} restarted={} awaiting_start={} tracks={} waited={:?} reason={:?})", state, base(&m.file), c.duration, c.video_w, c.restarted, m.awaiting_start.get(), c.tracks.len(), m.opened.elapsed(), c.fail_reason); }
                }
                // Self-heal: the render context was torn down (surface recreated) while a clip is open and nothing is pending: reload it where it was, paused.
                if m.ctx.is_null() && m.pending.is_none() && !m.file.is_empty() && !m.release && !m.props.borrow().failed && !OVERLAY_HIDDEN.with(|h| h.get()) {
                    RESUME_AT.with(|r| r.set(Some(m.time_pos().max(0.0)))); m.pending = Some(m.file.clone()); u.window().request_redraw();
                }
            }
        }
        if !matches!(u.get_page().as_str(), "editor" | "player") {
            unsafe {
                let mut m = mpv.borrow_mut();
                m.pending = None;
                if !m.file.is_empty() {
                    m.cmd(&["stop"]);
                    m.set_str("af", "");
                    m.release = true;
                    m.file.clear();
                    m.mixer = None;
                    m.shared_mixer = None;
                    m.shared_route_dirty = false;
                    m.live_mix_tracks = None;
                    m.frame_ready_for_file.set(false);
                    u.window().request_redraw();
                }
            }
        }
        if std::env::var_os("SHADOWLESS_TRACE_PLAYER").is_some() {
            thread_local! { static N: std::cell::Cell<u32> = const { std::cell::Cell::new(0) }; }
            let n = N.with(|c| { c.set(c.get() + 1); c.get() });
            if n % 10 == 0 { unsafe { let m = mpv.borrow(); eprintln!("player-trace playhead={} page={} file={:?} paused={} time-pos={:.2} preview={:?}", u.get_editor_playhead_ms(), u.get_page(), m.file, m.is_paused(), m.time_pos(), m.preview()); } }
        }
        if u.get_page() == "editor" { unsafe {
            let mut m = mpv.borrow_mut();
            let t = m.time_pos();
            let adopt = RESUME_PENDING.with(|p| { let mut pending = p.get(); let r = crate::editor_session::follow_player(!m.file.is_empty() && !m.held, m.is_paused(), t, &mut pending, m.opened.elapsed().as_millis() as u64); p.set(pending); r });
            if let Some(ms) = adopt { u.set_editor_playhead_ms(ms); }
            // A trim handle moved past the playhead: bring it back inside the selection (pausing at the out point).
            let range = (u.get_editor_start_ms() as f64, u.get_editor_end_ms() as f64);
            if EDITOR_RANGE.with(|r| r.replace(range)) != range {
                if let Some((to, pause)) = crate::editor_session::range_changed(u.get_editor_playhead_ms() as f64, range.0, range.1, !m.is_paused()) {
                    if pause { m.pause(true); }
                    m.seek_to(to / 1000.0, "absolute+exact");
                    u.set_editor_playhead_ms(to as f32);
                }
            }
            // ...and pauses at its out point.
            let (now_ms, end_ms) = (t * 1000.0, u.get_editor_end_ms() as f64);
            let prev_ms = EDITOR_LAST_MS.with(|last| last.replace(now_ms));
            if !m.is_paused() && crate::editor_session::crossed_out_point(prev_ms, now_ms, u.get_editor_start_ms() as f64, end_ms) {
                m.pause(true);
                m.seek_to(end_ms / 1000.0, "absolute+exact");
                u.set_editor_playhead_ms(end_ms as f32);
            }
            u.set_paused(m.is_paused());
            // In standalone Quick Editor (no Core probe), populate timeline duration & end from mpv.
            if u.get_editor_duration_ms() == 0 && m.duration() > 0.0 {
                let dur_ms = (m.duration() * 1000.0).round() as i32;
                u.set_editor_duration_ms(dur_ms);
                u.set_editor_end_ms(dur_ms as f32);
            }
            if should_run_editor_mixer_tick("editor", m.pending.is_none(), !m.file.is_empty(), m.props.borrow().loaded) {
                m.update_mixer(&u);
                if m.shared_route_dirty && m.shared_mixer.is_some() {
                    m.shared_route_dirty = false;
                    apply_shared_route(&mut m, Some(&u));
                }
            }
            let selection: Vec<_> = u.get_editor_tracks().iter().collect();
            if should_use_legacy_editor_tracks_route(m.shared_mixer.is_some(), selection.len()) {
                let next = {
                    let props = m.props.borrow();
                    let aspect = props.aspect as f32;
                    if aspect.is_finite() && aspect > 0.1 && aspect < 10.0 && (u.get_video_aspect() - aspect).abs() > 0.001 {
                        u.set_video_aspect(aspect);
                    }
                    props.loaded.then(|| {
                        let audio: Vec<_> = props.tracks.iter().filter(|track| track.audio && track.id > 0).collect();
                        let by_index = audio.iter().all(|track| track.ff.is_some());
                        let audible: Vec<_> = audio.iter().enumerate().filter_map(|(ordinal, track)| {
                            let row = if by_index {
                                selection.iter().find(|row| track.ff == Some(row.index as u32))
                            } else if audio.len() == selection.len() {
                                selection.get(ordinal)
                            } else { None };
                            row.filter(|row| row.on).map(|_| (track.id, 0))
                        }).collect();
                        Route::from_tracks(&audible)
                    })
                };
                if m.mix_filter_failed.replace(false) {
                    u.set_editor_monitor_error(true);
                    m.apply_audio(Route::Silent);
                } else if !u.get_editor_monitor_error() && next.as_ref().is_some_and(|next| *next != m.route) {
                    m.apply_audio(next.unwrap());
                }
            } else {
                if m.mix_filter_failed.replace(false) {
                    eprintln!("player: compose lavfi-complex failed in mpv");
                    u.set_editor_monitor_error(true);
                    if let Route::Graph { fallback, .. } = m.route {
                        m.apply_audio(Route::Direct(fallback));
                    }
                }
                let aspect = m.props.borrow().aspect as f32;
                if aspect.is_finite() && aspect > 0.1 && aspect < 10.0 && (u.get_video_aspect() - aspect).abs() > 0.001 {
                    u.set_video_aspect(aspect);
                }
            }
        } }
        if u.get_page() == "player" { unsafe {
        let mut m = mpv.borrow_mut();
        {
            let names: Vec<String> = u.get_clips().iter().map(|c| c.name.to_string()).collect();
            let at = names.iter().position(|n| *n == u.get_current_name().as_str());
            u.set_has_previous(at.is_some_and(|i| i > 0));
            u.set_has_next(at.is_some_and(|i| i + 1 < names.len()));
        }
        { let a = m.props.borrow().aspect as f32; let a = if a.is_finite() && a > 0.1 && a < 10.0 { a } else { 0.0 }; if (u.get_video_aspect() - a).abs() > 0.001 { u.set_video_aspect(a); } }
        u.set_position(m.time_pos() as f32); u.set_duration(m.duration() as f32); u.set_paused(m.is_paused());
        crate::input_playback::tick(&u, m.time_pos());
        if m.pending.is_none() && !m.file.is_empty() && m.props.borrow().loaded {
            m.update_mixer(&u);
            if let Route::Graph { fallback, .. } = m.route {
                if m.mix_filter_failed.replace(false) {
                    u.set_player_mix_error(true);
                    m.mix_dirty = false;
                    m.apply_audio(Route::Direct(fallback));
                }
            }
            if m.mix_dirty {
                m.mix_dirty = false;
                if let Some(mixer) = &m.mixer {
                    let next = Route::from_tracks(&mixer.audible());
                    m.apply_audio(next);
                }
            }
        }
        // What libmpv really uses: an empty/`null` output means silence by design, not by capture.
        let (ao, rate) = { let c = m.props.borrow(); (c.ao.clone(), c.rate.clone()) };
        let info = if m.file.is_empty() { String::new() } else if ao.is_empty() { "Audio output: none (no sound device opened)".to_owned() } else if ao == "null" { "Audio output: null (silent fallback)".to_owned() } else { format!("Audio output: {ao}{}", if rate.is_empty() { String::new() } else { format!(" · {rate} Hz") }) };
        u.set_player_audio_info(info.into());
    } } }); }
    ui.set_player_available(true);
    tick
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn playback_volume_is_linear_amplitude_capped_at_unity() {
        let db = |p: f32| 20.0 * ((mpv_volume(p) / 100.0).powi(3)).log10();
        assert!((db(100.0)).abs() < 1e-9);
        assert!((db(50.0) + 6.02).abs() < 0.01);
        assert!((db(29.0) + 10.75).abs() < 0.01, "29 % was -32 dB with the raw cubic value");
        assert_eq!(mpv_volume(130.0), 100.0);
        assert_eq!(mpv_volume(-5.0), 0.0);
    }

    #[test]
    #[cfg(windows)]
    fn an_open_clip_is_released_for_its_replacement_and_loaded_again() {
        use std::os::windows::ffi::OsStrExt;
        use std::time::Instant;
        // What Core replaces a clip with. `std::fs::rename` has other semantics and would not show the problem.
        #[link(name = "kernel32")]
        extern "system" { fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32; }
        let replace = |from: &Path, to: &Path| {
            let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<u16>>();
            unsafe { MoveFileExW(wide(from).as_ptr(), wide(to).as_ptr(), 1 | 8) != 0 }
        };
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("held by the player.mp4");
        let status = std::process::Command::new("ffmpeg")
            .args(["-y", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30:duration=20", "-c:v", "mpeg4", "-q:v", "2"])
            .arg(&clip).status().expect("ffmpeg available");
        assert!(status.success());
        let staged = dir.path().join("staged.mp4");
        std::fs::copy(&clip, &staged).unwrap();

        struct Terminate(*mut mpv_handle);
        impl Drop for Terminate {
            fn drop(&mut self) { unsafe { mpv_terminate_destroy(self.0) } }
        }
        unsafe {
            let mut m = Mpv::new(|set| { set("ao", "null"); set("vo", "null"); set("hwdec", "no"); });
            let _terminate = Terminate(m.h);
            let file = clip.to_str().unwrap().to_owned();
            m.clip = "held by the player.mp4".into();
            let loaded = |m: &mut Mpv| {
                let deadline = Instant::now() + Duration::from_secs(4);
                while !m.props.borrow().loaded && Instant::now() < deadline { m.pump(); std::thread::sleep(Duration::from_millis(20)); }
                m.props.borrow().loaded
            };
            m.start_load(&file);
            assert!(loaded(&mut m));
            m.pause(true);   // a clip read to its end is closed by mpv itself
            assert!(!replace(&staged, &clip), "the premise: an open clip cannot be replaced");
            assert!(!m.follow_replace());

            crate::media_jobs::replace_started(77, "held by the player.mp4");
            assert!(!m.follow_replace() && m.held);
            let deadline = Instant::now() + Duration::from_secs(3);
            while !replace(&staged, &clip) {
                assert!(Instant::now() < deadline, "mpv kept the clip open");
                std::thread::sleep(Duration::from_millis(10));
            }
            // The overlay shown again meanwhile must not reopen it.
            m.start_load(&file);
            m.pump();
            assert!(m.held && !m.follow_replace());

            crate::media_jobs::replace_ended(77);
            assert!(m.follow_replace());
            m.start_load(&file);
            assert!(!m.held && loaded(&mut m));
        }
    }

    #[test]
    fn volume_then_play_at_eof_and_seek_resumes_the_clock() {
        use std::io::Write;
        use std::time::Instant;

        // Two seconds of mono 8 kHz PCM. A local, seekable WAV needs no external generator.
        let mut clip = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
        let samples = [0u8; 32_000];
        let length = samples.len() as u32;
        clip.write_all(b"RIFF").unwrap();
        clip.write_all(&(36 + length).to_le_bytes()).unwrap();
        clip.write_all(b"WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data").unwrap();
        clip.write_all(&length.to_le_bytes()).unwrap();
        clip.write_all(&samples).unwrap();
        let clip = clip.into_temp_path();

        struct Terminate(*mut mpv_handle);
        impl Drop for Terminate {
            fn drop(&mut self) { unsafe { mpv_terminate_destroy(self.0) } }
        }

        unsafe {
            let mut m = Mpv::new(|set| {
                set("ao", "null");
                set("vo", "null");
                set("hwdec", "no");
            });
            let _terminate = Terminate(m.h);
            assert!(m.init >= 0);
            let wait = |m: &Mpv, condition: fn(&Mpv) -> bool| {
                let deadline = Instant::now() + Duration::from_secs(4);
                loop {
                    m.pump();
                    if condition(m) { return true; }
                    if Instant::now() >= deadline { return false; }
                    std::thread::sleep(Duration::from_millis(20));
                }
            };
            m.load_cmd(clip.to_str().unwrap());
            assert!(wait(&m, |m| m.props.borrow().eof && m.is_paused()), "clip must reach keep-open EOF");

            m.set_str("volume", "29");
            m.toggle_player_pause();
            assert!(wait(&m, |m| (0.05..0.5).contains(&m.time_pos()) && !m.is_paused()),
                "Play at EOF did not restart the clock: time-pos={:.3}, paused={}", m.time_pos(), m.is_paused());

            m.seek_player(0.17);
            assert!(wait(&m, |m| (0.5..1.5).contains(&m.time_pos()) && !m.is_paused()),
                "clock did not resume after Play and seek: time-pos={:.3}, paused={}", m.time_pos(), m.is_paused());

            assert!(wait(&m, |m| m.props.borrow().eof && m.is_paused()));
            m.seek_player(0.8);
            m.toggle_player_pause();
            assert!(wait(&m, |m| m.time_pos() < 1.5));
            assert!(m.time_pos() >= 0.75, "Play replaced the user's seek with a rewind");
            assert!(wait(&m, |m| (1.4..1.95).contains(&m.time_pos()) && !m.is_paused()));
        }
    }

    #[test]
    fn a_picture_is_only_ready_when_the_current_clip_has_video() {
        assert_eq!(preview_state(true, 2560, false, false, Duration::ZERO), Preview::Ready);
        // switching clips: nothing decoded yet -> covered, never the previous frame or the desktop behind the surface
        assert_eq!(preview_state(true, 0, false, false, Duration::from_millis(300)), Preview::Loading);
        assert_eq!(preview_state(false, 0, false, false, Duration::ZERO), Preview::Loading);
        // a decode/open error or an endless load says so instead of staying blank
        assert_eq!(preview_state(true, 0, false, true, Duration::ZERO), Preview::Failed);
        // first frame produced but video-params not reported: still shown
        assert_eq!(preview_state(true, 0, true, false, Duration::from_secs(1)), Preview::Ready);
        assert_eq!(preview_state(true, 0, false, false, Duration::from_secs(13)), Preview::Failed);
        assert_eq!(preview_state(true, 1920, true, true, Duration::ZERO), Preview::Failed);
    }
    /// Regression (RC5 physical test): a blocking libmpv call on the UI thread deadlocks with mpv's core thread when a clip switch
    /// falls back from hardware to software decoding. After `Mpv::new` only asynchronous calls and the observed-property cache may be used.
    #[test]
    fn clip_names_resolve_against_the_effective_library_folder() {
        let t = std::env::temp_dir().join(format!("sl-resolve-{}", std::process::id()));
        let lib = t.join("Bibliotheca nueva ñ 日本");           // spaces and Unicode
        std::fs::create_dir_all(lib.join("Game One")).unwrap();  // a nested game folder with a space
        std::fs::write(lib.join("Replay a.mp4"), b"x").unwrap();
        std::fs::write(lib.join("Game One").join("Replay b ü.mp4"), b"x").unwrap();
        assert_eq!(resolve_clip(&lib, "Replay a.mp4"), ClipPath::Ok(lib.join("Replay a.mp4")));
        assert_eq!(resolve_clip(&lib, "Game One/Replay b ü.mp4"), ClipPath::Ok(lib.join("Game One").join("Replay b ü.mp4")));
        // a clip that is not in THIS folder (e.g. it stayed in the previous library) is Missing, not guessed elsewhere
        let old = t.join("old library"); std::fs::create_dir_all(&old).unwrap(); std::fs::write(old.join("Replay c.mp4"), b"x").unwrap();
        assert_eq!(resolve_clip(&lib, "Replay c.mp4"), ClipPath::Missing(lib.join("Replay c.mp4")));
        assert_eq!(resolve_clip(&old, "Replay c.mp4"), ClipPath::Ok(old.join("Replay c.mp4")));
        // never a display abbreviation, never an escape
        assert_eq!(resolve_clip(Path::new("~/Videos"), "Replay a.mp4"), ClipPath::Invalid);
        for bad in ["../x.mp4", "a/b/c.mp4", ".hidden.mp4", "/abs.mp4", "..\\x.mp4", "a\\b\\c.mp4", ""] { assert_eq!(resolve_clip(&lib, bad), ClipPath::Invalid, "{bad}"); }
        // a backslash separates folders on Windows only
        let nested = resolve_clip(&lib, "Game One\\Replay b ü.mp4");
        if cfg!(windows) { assert_eq!(nested, ClipPath::Ok(lib.join("Game One").join("Replay b ü.mp4"))); } else { assert_eq!(nested, ClipPath::Invalid); }
        let _ = std::fs::remove_dir_all(&t);
    }
    /// Read-only compatibility probe against an existing (legacy) library: `SHADOWLESS_LEGACY_LIB=/path cargo test legacy_library -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn legacy_library_names_all_resolve() {
        let Ok(root) = std::env::var("SHADOWLESS_LEGACY_LIB") else { return };
        let root = PathBuf::from(root); let (mut ok, mut other) = (0, Vec::new());
        for e in std::fs::read_dir(&root).unwrap().flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            let mut names = Vec::new();
            if e.path().is_dir() { if let Ok(rd) = std::fs::read_dir(e.path()) { for f in rd.flatten() { names.push(format!("{n}/{}", f.file_name().to_string_lossy())); } } } else { names.push(n); }
            for name in names.into_iter().filter(|n| n.to_lowercase().ends_with(".mp4") || n.to_lowercase().ends_with(".mkv")) {
                match resolve_clip(&root, &name) { ClipPath::Ok(p) => { assert!(p.is_file()); ok += 1; } r => other.push((name, r)) }
            }
        }
        println!("resolved {ok}, not resolved {}: {:?}", other.len(), other);
        assert!(other.is_empty());
    }
    #[test]
    fn editor_seek_uses_absolute_mode_when_compose_preview_is_active() {
        assert_eq!(editor_seek_mode(true), "absolute");
        assert_eq!(editor_seek_mode(false), "absolute+exact");
    }

    #[test]
    fn compose_lavfi_two_tracks_plus_imported_item_at_35s() {
        let tracks = vec![
            TrackDescriptor { ordinal: 0, title: "PC (other)".into() },
            TrackDescriptor { ordinal: 1, title: "Microphone".into() },
        ];
        let mixer = SharedMixer::from_tracks(&tracks, None);
        let fg = build_compose_lavfi(&mixer, &[1, 2], true).expect("compose lavfi graph");
        assert!(fg.contains("[aid1]volume=1.0000[rec0]"));
        assert!(fg.contains("[aid2]volume=1.0000[rec1]"));
        assert!(fg.contains("[aid3]anull[imp0]"));
        assert!(fg.contains("amix=inputs=3:duration=longest:dropout_transition=0:normalize=0,alimiter=limit=0.95"));
    }

    #[test]
    fn editor_two_track_pc_muted_keeps_microphone_audible_and_disables_legacy_route() {
        assert!(!should_use_legacy_editor_tracks_route(true, 0));
        assert!(!should_use_legacy_editor_tracks_route(true, 2));
        assert!(!should_use_legacy_editor_tracks_route(false, 0));
        assert!(should_use_legacy_editor_tracks_route(false, 2));

        let tracks = vec![
            TrackDescriptor { ordinal: 0, title: "PC (other)".into() },
            TrackDescriptor { ordinal: 1, title: "Microphone".into() },
        ];
        let mut mixer = SharedMixer::from_tracks(&tracks, None);
        // Mute row 0 (PC); row 1 (Microphone, aid=2) must remain audible via DirectTrack(2).
        mixer.toggle_row_mute(0);
        assert_eq!(mixer.mpv_route(&[1, 2]), MpvMixRoute::DirectTrack(2));
    }

    #[test]
    fn editor_mixer_tick_gate_requires_editor_page_and_loaded_file() {
        assert!(!should_run_editor_mixer_tick("player", true, true, true));
        assert!(!should_run_editor_mixer_tick("editor", false, true, true));
        assert!(!should_run_editor_mixer_tick("editor", true, false, true));
        assert!(!should_run_editor_mixer_tick("editor", true, true, false));
        assert!(should_run_editor_mixer_tick("editor", true, true, true));
    }

    #[test]
    fn route_from_shared_mix_maps_direct_graph_and_silent() {
        assert_eq!(route_from_shared_mix(MpvMixRoute::Silent, &[1, 2]), Route::Silent);
        assert_eq!(route_from_shared_mix(MpvMixRoute::DirectTrack(2), &[1, 2]), Route::Direct(2));
        assert_eq!(
            route_from_shared_mix(MpvMixRoute::LavfiComplex("[aid1]anull[ao]".into()), &[1, 2]),
            Route::Graph {
                graph: "[aid1]anull[ao]".into(),
                fallback: 1,
            }
        );
        assert_eq!(
            route_from_shared_mix(MpvMixRoute::LavfiComplex("[aid5]anull[ao]".into()), &[]),
            Route::Graph {
                graph: "[aid5]anull[ao]".into(),
                fallback: 1,
            }
        );
    }

    #[test]
    fn live_mixer_builds_static_inputs_and_named_volume_filters() {
        assert_eq!(build_live_mixer_inputs(&[], 5.0), ("no".into(), String::new()));
        assert_eq!(build_live_mixer_inputs(&[1], 5.0), ("1".into(), String::new()));
        let (aid, lc) = build_live_mixer_inputs(&[1, 2], 8.5);
        assert_eq!(aid, "no");
        assert!(lc.contains("[aid1]aresample=48000:async=1:first_pts=0"));
        assert!(lc.contains("apad=whole_dur=8.500[t0]"));
        assert!(lc.contains("[t0][t1]amerge=inputs=2[ao]"));

        let tracks = vec![
            TrackDescriptor { ordinal: 0, title: "PC".into() },
            TrackDescriptor { ordinal: 1, title: "Microphone".into() },
        ];
        let mut mixer = SharedMixer::from_tracks(&tracks, None);
        mixer.set_row_volume(0, 0.35);
        mixer.set_row_volume(1, 1.40);
        mixer.set_master_volume(0.80);
        let af = build_live_mixer_af(&mixer, 2);
        assert!(af.starts_with("@mix:lavfi=[asplit=2[b0][b1];"));
        assert!(af.contains("volume@v0=0.3500[m0]"));
        assert!(af.contains("volume@v1=1.4000[m1]"));
        assert!(af.contains("volume@vmaster=0.8000,alimiter=limit=0.95:attack=5:release=50:level=disabled]"));
    }

    #[test]
    fn live_mixer_volume_updates_and_seek_do_not_reload_or_blackout_video() {
        use std::process::Command;
        use std::time::Instant;

        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("two-track.mp4");
        let status = Command::new("ffmpeg")
            .args([
                "-y", "-loglevel", "error",
                "-f", "lavfi", "-i", "testsrc=size=160x90:rate=30:duration=3",
                "-f", "lavfi", "-i", "sine=frequency=440:duration=3",
                "-f", "lavfi", "-i", "sine=frequency=880:duration=3",
                "-map", "0:v", "-map", "1:a", "-map", "2:a",
                "-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac",
                clip.to_str().unwrap(),
            ])
            .status()
            .expect("ffmpeg available");
        assert!(status.success());

        struct Terminate(*mut mpv_handle);
        impl Drop for Terminate {
            fn drop(&mut self) { unsafe { mpv_terminate_destroy(self.0) } }
        }

        unsafe {
            let mut m = Mpv::new(|set| {
                set("ao", "null");
                set("vo", "null");
                set("hwdec", "no");
            });
            let _terminate = Terminate(m.h);
            assert!(m.init >= 0);

            let file = clip.to_str().unwrap().to_owned();
            m.start_load(&file);
            let deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < deadline {
                m.pump();
                if m.props.borrow().loaded && m.preview() == Preview::Ready {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(m.preview(), Preview::Ready);

            let tracks = vec![
                TrackDescriptor { ordinal: 0, title: "PC".into() },
                TrackDescriptor { ordinal: 1, title: "Microphone".into() },
            ];
            m.shared_track_ids = vec![1, 2];
            m.shared_mixer = Some(SharedMixer::from_tracks(&tracks, None));
            apply_shared_route(&mut m, None);
            assert_eq!(m.live_mix_tracks.as_deref(), Some(&[1, 2][..]));

            for (pc, mic, master) in [(0.2, 1.0, 1.0), (0.8, 0.3, 0.5), (0.0, 1.5, 1.2)] {
                if let Some(mixer) = m.shared_mixer.as_mut() {
                    mixer.set_row_volume(0, pc);
                    mixer.set_row_volume(1, mic);
                    mixer.set_master_volume(master);
                }
                m.push_live_mixer_gains();
                m.pump();
                assert_eq!(m.preview(), Preview::Ready, "video must stay ready on live gain update");
                assert!(!m.awaiting_start.get(), "live gain update must not reload file");
            }

            m.seek_to(0.5, "absolute+exact");
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                m.pump();
                assert_eq!(m.preview(), Preview::Ready, "video must stay ready across seek");
                if m.time_pos() >= 0.4 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(m.preview(), Preview::Ready);
        }
    }

    #[test]
    fn mixer_updates_immediately_without_probe_and_upgrades_when_probe_arrives() {
        // Before FILE_LOADED or tracks: wait.
        assert!(!should_update_mixer(false, true, false, false, false));
        assert!(!should_update_mixer(true, false, false, false, false));
        // Standalone / editor (no probe): build immediately on FILE_LOADED + tracks!
        assert!(should_update_mixer(true, true, false, false, false));
        // Already built from mpv tracks, still no probe: do not rebuild every tick.
        assert!(!should_update_mixer(true, true, true, false, false));
        // Validated probe arrives later: upgrade once.
        assert!(should_update_mixer(true, true, true, true, false));
        // After probe applied: done.
        assert!(!should_update_mixer(true, true, true, true, true));
    }

    #[test]
    fn the_ui_thread_makes_no_blocking_libmpv_calls() {
        let src = include_str!("player.rs");
        let body = src.split("#[cfg(test)]").next().unwrap();
        for banned in ["mpv_get_property(", "mpv_get_property_string(", "mpv_set_property(", "mpv_set_property_string(", "mpv_command(", "mpv_command_string(", "mpv_command_node(", "mpv_wait_event(self.h, 1", "mpv_wait_event(self.h, 0.1"] {
            assert!(!body.contains(banned), "blocking libmpv call `{banned}` on the UI thread");
        }
        assert!(body.contains("mpv_wait_event(self.h, 0.0)"), "events must be drained without waiting");
    }
    #[test]
    fn the_background_stays_transparent_only_by_design_and_the_cover_exists() {
        // the picture hole is see-through by design; the Slint pages must therefore cover it whenever the preview is not ready
        for page in [include_str!("../ui/pages/player.slint"), include_str!("../ui/pages/editor.slint")] {
            assert!(page.contains("root.preview-state != \"ready\""), "page lacks the opaque preview cover");
        }
    }

    #[test]
    fn player_back_header_stays_above_focus_scope_and_wakes_on_top_hover() {
        let page = include_str!("../ui/pages/player.slint");
        assert!(page.contains("if !root.fullscreen : Rectangle {"), "player header must be omitted in fullscreen");
        assert!(page.contains("z: 5;"), "player header must sit above drawers and overlays");
        assert!(
            page.contains("root.mixer-open = false; root.fullscreen = false; root.leave-player(); root.page = root.prev-page == \"library\" ? \"library\" : \"dashboard\";"),
            "Back button must clear transient player state and exit deterministically on one click"
        );
    }

    #[test]
    fn player_lavfi_open_starts_at_zero_on_two_second_gop_clip() {
        use std::time::Instant;

        let dir = tempfile::tempdir().unwrap();
        let mp4 = dir.path().join("gop2s.mp4");
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-y", "-loglevel", "error",
                "-f", "lavfi", "-i", "color=c=blue:s=320x180:r=30:d=6",
                "-f", "lavfi", "-i", "sine=frequency=440:duration=6",
                "-f", "lavfi", "-i", "sine=frequency=880:duration=6",
                "-map", "0:v", "-map", "1:a", "-map", "2:a",
                "-c:v", "libx264", "-preset", "ultrafast", "-g", "60", "-keyint_min", "60", "-sc_threshold", "0",
                "-c:a", "aac", "-b:a", "96k",
                mp4.to_str().unwrap(),
            ])
            .status()
            .expect("ffmpeg required for 2s GOP test");
        assert!(status.success());

        struct Terminate(*mut mpv_handle);
        impl Drop for Terminate {
            fn drop(&mut self) { unsafe { mpv_terminate_destroy(self.0) } }
        }

        unsafe {
            let mut m = Mpv::new(|set| {
                set("ao", "null");
                set("vo", "null");
                set("hwdec", "no");
            });
            let _terminate = Terminate(m.h);
            assert!(m.init >= 0);
            m.player_page = true;
            m.start_load(mp4.to_str().unwrap());

            let deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < deadline {
                m.pump();
                let p = m.props.borrow();
                if p.loaded && p.tracks.iter().filter(|t| t.audio).count() >= 2 {
                    break;
                }
                drop(p);
                std::thread::sleep(Duration::from_millis(20));
            }
            let ids: Vec<(i64, i32)> = m.props.borrow().tracks.iter()
                .filter(|t| t.audio)
                .map(|t| (t.id, 0))
                .collect();
            assert!(ids.len() >= 2, "expected 2 audio tracks");
            m.apply_audio(Route::from_tracks(&ids));

            let settle = Instant::now() + Duration::from_millis(600);
            while Instant::now() < settle {
                m.pump();
                std::thread::sleep(Duration::from_millis(20));
            }
            let pos = m.time_pos();
            assert!(
                pos < 0.85,
                "Player jumped forward on open with lavfi-complex! time_pos={pos:.3}s (expected ~0.55-0.65s after 600ms playback from 0.000s)"
            );
        }
    }
}
