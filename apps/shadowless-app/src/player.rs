//! libmpv playback (feature `mpv`). Ported from the validated Slint prototype: GL state isolation
//! around every mpv render, resolver refresh per rendering notification, and the mpv render
//! context freed on leaving the player. GL playback is verified on Linux/NVIDIA only.
use crate::MainWindow;
use libmpv2_sys::*;
use slint::{ComponentHandle, Model as _, ModelRc, VecModel};
use crate::TrackRow;
use std::cell::{Cell, RefCell};
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;


thread_local! { static GPA: std::cell::Cell<Option<*const dyn Fn(&CStr) -> *const c_void>> = const { std::cell::Cell::new(None) }; }
unsafe extern "C" fn get_proc(_: *mut c_void, name: *const c_char) -> *mut c_void {
    GPA.with(|g| g.get().map(|f| (*f)(CStr::from_ptr(name)) as *mut c_void).unwrap_or(std::ptr::null_mut()))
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

struct Mpv { init: c_int, h: *mut mpv_handle, ctx: *mut mpv_render_context, pending: Option<String>, release: bool, file: String, tracks_loaded: bool, titles: std::sync::Arc<std::sync::Mutex<Option<Vec<(u32, String)>>>>, opened: std::time::Instant }
fn cstr(s: &str) -> CString { CString::new(s).unwrap() }
impl Mpv {
    unsafe fn new() -> Self {
        let h = mpv_create();
        let set = |k: &str, v: &str| { mpv_set_option_string(h, cstr(k).as_ptr(), cstr(v).as_ptr()); };
        set("vo", "libmpv"); set("keep-open", "yes"); set("terminal", "no"); if let Ok(p) = std::env::var("SHADOWLESS_MPV_LOG") { set("msg-level", "all=v"); set("log-file", &p); } set("audio-display", "no");
        set("volume-max", "200");
        set("hwdec", &std::env::var("SHADOWLESS_HWDEC").unwrap_or("auto-safe".into()));
        set("ao", &std::env::var("SHADOWLESS_AO").unwrap_or(if cfg!(windows) { "wasapi,null" } else { "pipewire,null" }.into()));
        let init = mpv_initialize(h);
        Mpv { init, h, ctx: std::ptr::null_mut(), pending: None, release: false, file: String::new(), tracks_loaded: false, titles: Default::default(), opened: std::time::Instant::now() }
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
    unsafe fn set_str(&self, k: &str, v: &str) { mpv_set_property_string(self.h, cstr(k).as_ptr(), cstr(v).as_ptr()); }
    #[allow(dead_code)]
    unsafe fn get_str(&self, k: &str) -> String { let p = mpv_get_property_string(self.h, cstr(k).as_ptr()); if p.is_null() { String::new() } else { let r = CStr::from_ptr(p).to_string_lossy().into_owned(); mpv_free(p as *mut c_void); r } }
    unsafe fn dbl(&self, k: &str) -> f64 { let mut v = 0f64; mpv_get_property(self.h, cstr(k).as_ptr(), mpv_format_MPV_FORMAT_DOUBLE, &mut v as *mut f64 as *mut c_void); v }
    /// Loads `file`, honouring a one-shot resume position (paused there); otherwise starts at the beginning, playing.
    unsafe fn start_load(&mut self, file: &str) {
        let resume = RESUME_AT.with(|r| r.take());
        RESUME_PENDING.with(|r| r.set(resume));
        self.set_str("lavfi-complex", ""); self.set_str("aid", "auto");
        self.set_str("start", &resume.map_or_else(|| "none".to_owned(), |t| format!("{t}")));
        self.file = file.to_owned(); self.tracks_loaded = false;
        self.cmd(&["loadfile", file]); self.pause(resume.is_some());
    }
    unsafe fn pause(&self, p: bool) { let mut v: c_int = p as c_int; mpv_set_property(self.h, cstr("pause").as_ptr(), mpv_format_MPV_FORMAT_FLAG, &mut v as *mut c_int as *mut c_void); }
    /// Audio tracks of the loaded file: `(mpv track id, label)`.
    unsafe fn audio_tracks(&self) -> Vec<(i64, String)> {
        let count: usize = self.get_str("track-list/count").parse().unwrap_or(0);
        let mut out = Vec::new();
        for i in 0..count {
            if self.get_str(&format!("track-list/{i}/type")) != "audio" { continue; }
            let Ok(id) = self.get_str(&format!("track-list/{i}/id")).parse::<i64>() else { continue };
            let codec = self.get_str(&format!("track-list/{i}/codec"));
            let ch = self.get_str(&format!("track-list/{i}/demux-channel-count"));
            let ff: Option<u32> = self.get_str(&format!("track-list/{i}/ff-index")).parse().ok();
            let named = ff.and_then(|ff| self.titles.lock().ok()?.as_ref()?.iter().find(|t| t.0 == ff).map(|t| t.1.clone()));
            let title = named.unwrap_or_else(|| self.get_str(&format!("track-list/{i}/title")));
            let mut label = format!("{}", out.len() + 1);
            if !title.is_empty() { label.push_str(&format!(" {title}")); }
            if !codec.is_empty() { label.push_str(&format!(" · {codec}")); }
            if !ch.is_empty() { label.push_str(&format!(" · {ch} ch")); }
            out.push((id, label));
        }
        out
    }
    /// Plays exactly `ids` at the same time (several tracks are mixed with amix, like the previous
    /// Shadowless player; the clip file is never modified). Reloads at the current position because
    /// libmpv can lose the picture when the audio graph changes in place.
    unsafe fn apply_audio(&self, ids: &[i64]) {
        if self.file.is_empty() { return; }
        // keep-open leaves a finished clip paused at its end: a track change then replays it.
        let ended = self.get_str("eof-reached") == "yes";
        let pos = if ended { 0.0 } else { self.dbl("time-pos").max(0.0) };
        let paused = !ended && self.is_paused();
        let mut graph = String::new();
        if ids.len() > 1 {
            for id in ids { graph.push_str(&format!("[aid{id}]aresample=async=1:first_pts=0[a{id}];")); }
            for id in ids { graph.push_str(&format!("[a{id}]")); }
            graph.push_str(&format!("amix=inputs={}:normalize=0:dropout_transition=0,alimiter=limit=0.95:level=disabled[ao]", ids.len()));
        }
        self.cmd(&["stop"]);
        self.set_str("lavfi-complex", &graph);
        self.set_str("aid", &if ids.len() == 1 { ids[0].to_string() } else { "no".into() });
        self.cmd(&["loadfile", &self.file, "replace", "-1", &format!("start={pos:.3},pause={}", if paused { "yes" } else { "no" })]);
    }
    unsafe fn is_paused(&self) -> bool { let mut v: c_int = 0; mpv_get_property(self.h, cstr("pause").as_ptr(), mpv_format_MPV_FORMAT_FLAG, &mut v as *mut c_int as *mut c_void); v != 0 }
}

/// Wires the player page: open (by clip file name in `clips_dir`), pause, seek, leave.
/// True when the selection plays an "(all audio)" track together with "(app)" tracks.
fn overlapping(labels: impl Iterator<Item = String>) -> bool {
    let labels: Vec<String> = labels.collect();
    labels.iter().any(|l| l.contains("(all audio)")) && labels.iter().any(|l| l.contains("(app)"))
}

pub fn attach(ui: &MainWindow, clips_dir: Option<PathBuf>, core: Option<PathBuf>) -> slint::Timer {
    unsafe { libc::setlocale(libc::LC_NUMERIC, c"C".as_ptr()) }; // libmpv refuses other numeric locales
    let mpv = Rc::new(RefCell::new(unsafe { Mpv::new() }));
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
                                if m.create_ctx(weak_ptr) { m.start_load(&f); ui.set_player_error("".into()); }
                                else { ui.set_player_error("Playback is unavailable: libmpv could not start its OpenGL renderer.".into()); }
                            }
                        } else if m.release && !on_player { m.free_ctx(); }
                    }
                    let m = mpv.borrow();
                    let glb = gl_holder.borrow();
                    if let (Some(gl), false, true) = (glb.as_ref(), m.ctx.is_null(), on_player) {
                        let size = ui.window().size();
                        let scale = ui.window().scale_factor();
                        let hole = if on_editor { video_rect.get() } else { video_rect.set(None); None };
                        if last_size.get() != (size.width, size.height, on_editor) || last_rect.get() != hole {
                            last_size.set((size.width, size.height, on_editor));
                            last_rect.set(hole);
                            let logical = (size.width as f32 / scale, size.height as f32 / scale);
                            m.set_str("video-margin-ratio-left", "0");
                            m.set_str("video-margin-ratio-right", "0");
                            if on_editor {
                                // Editor: the page reports its transparent video hole; until the first report keep the old strip (80 px header + 220 px).
                                let fallback = (0.0, 80.0, logical.0, 220.0);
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
            let Some(dir) = clips_dir.as_ref() else { return };
            // Names come from the library list; never let one escape the clips folder.
            // At most one game-folder level (`Game/clip.mp4`, as Core lists it); no hidden, empty or parent components.
            if name.contains('\\') || name.split('/').count() > 2 || name.split('/').any(|c| c.is_empty() || c.starts_with('.')) { return; }
            let file = dir.join(name.as_str()).to_string_lossy().into_owned();
            unsafe {
                let mut m = mpv.borrow_mut();
                // Track names written by the recorder live in the file's tags; Core's probe reads them.
                *m.titles.lock().unwrap() = None;
                m.opened = std::time::Instant::now();
                if let Some(core) = core.clone() {
                    let (slot, clip) = (m.titles.clone(), name.to_string());
                    std::thread::spawn(move || {
                        let found = shadowless_client::Client::connect(&core).and_then(|mut c| c.probe(&clip)).map(|info| {
                            info.streams.iter().filter(|s| s.kind == shadowless_client::StreamKind::Audio)
                                .filter_map(|s| s.title().map(|t| (s.index, t.to_owned()))).collect::<Vec<_>>()
                        }).unwrap_or_default();
                        if let Ok(mut slot) = slot.lock() { *slot = Some(found); }
                    });
                } else { *m.titles.lock().unwrap() = Some(Vec::new()); }
                m.release = false;
                m.tracks_loaded = false;
                if m.ctx.is_null() { m.pending = Some(file); } else { m.start_load(&file); }
            }
            if let Some(u) = w.upgrade() { u.set_paused(false); u.window().request_redraw(); }
        });
    }
    { let (mpv, w) = (mpv.clone(), ui.as_weak()); ui.on_toggle_pause(move || unsafe { let m = mpv.borrow(); m.pause(!m.is_paused()); if let Some(u) = w.upgrade() { u.set_paused(m.is_paused()); } }); }
    { let mpv = mpv.clone(); ui.on_seek(move |f| unsafe { let m = mpv.borrow(); let d = m.dbl("duration"); m.cmd(&["seek", &format!("{}", f as f64 * d), "absolute"]); }); }
    { let (mpv, w) = (mpv.clone(), ui.as_weak()); ui.on_leave_player(move || unsafe { let mut m = mpv.borrow_mut(); m.cmd(&["stop"]); m.pending = None; m.release = true; m.file.clear(); m.tracks_loaded = false; if OVERLAY_HIDDEN.with(|h| h.get()) { m.free_ctx(); } if let Some(u) = w.upgrade() { u.window().request_redraw(); } }); }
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
    // Volume, mute and per-track selection (several tracks play together).
    {
        let (mpv, w) = (mpv.clone(), ui.as_weak());
        ui.on_toggle_player_track(move |i| unsafe {
            let Some(u) = w.upgrade() else { return };
            let model = u.get_player_tracks();
            let Some(mut row) = model.row_data(i as usize) else { return };
            row.on = !row.on;
            model.set_row_data(i as usize, row);
            let ids: Vec<i64> = model.iter().filter(|r| r.on).map(|r| r.index as i64).collect();
            u.set_player_overlap(overlapping(model.iter().filter(|r| r.on).map(|r| r.label.to_string())));
            mpv.borrow().apply_audio(&ids);
        });
    }
    { let mpv = mpv.clone(); ui.on_set_player_volume(move |v| unsafe { mpv.borrow().set_str("volume", &format!("{}", v.clamp(0.0, 200.0))); }); }
    { let (mpv, w) = (mpv.clone(), ui.as_weak()); ui.on_toggle_player_mute(move || unsafe { if let Some(u) = w.upgrade() { let on = !u.get_player_muted(); u.set_player_muted(on); mpv.borrow().set_str("mute", if on { "yes" } else { "no" }); } }); }
    // Position/duration refresh only while the player page is visible.
    // Editor preview: the same mpv, seek by milliseconds, play/pause and 5 s steps from the editor's keyboard map.
    {
        let (m1, w1) = (mpv.clone(), ui.as_weak());
        // Seek coalescing: a drag emits a seek per mouse event; mpv gets at most one per 40 ms, always the latest target.
        let pending: Rc<Cell<Option<f64>>> = Rc::new(Cell::new(None));
        let gate = Rc::new(slint::Timer::default());
        let send: Rc<dyn Fn()> = {
            let (pending, m1) = (pending.clone(), m1.clone());
            Rc::new(move || { if let Some(t) = pending.take() { unsafe { m1.borrow().cmd(&["seek", &format!("{t}"), "absolute+exact"]); } } })
        };
        ui.on_seek_editor(move |ms| {
            if w1.upgrade().is_none() { return; }
            pending.set(Some(ms as f64 / 1000.0));
            if gate.running() { return; } // the trailing seek is issued by the timer
            send();
            let again = send.clone();
            gate.start(slint::TimerMode::SingleShot, Duration::from_millis(40), move || again());
        });
        let (m2, w2) = (mpv.clone(), ui.as_weak());
        ui.on_toggle_play(move || unsafe { let m = m2.borrow(); m.pause(!m.is_paused()); if let Some(u) = w2.upgrade() { u.set_paused(m.is_paused()); } });
        let (mpv, w) = (mpv.clone(), ui.as_weak());
        ui.on_step_seek(move |delta| unsafe {
            let Some(u) = w.upgrade() else { return };
            let end = u.get_editor_duration_ms() as f32;
            let to = (u.get_editor_playhead_ms() + delta).clamp(0.0, end);
            u.set_editor_playhead_ms(to);
            mpv.borrow().cmd(&["seek", &format!("{}", to as f64 / 1000.0), "absolute+exact"]);
        });
    }
    let tick = slint::Timer::default();
    { let (mpv, w) = (mpv, ui.as_weak()); tick.start(slint::TimerMode::Repeated, Duration::from_millis(100), move || if let Some(u) = w.upgrade() {
        // Playback belongs to the editor/player pages: any other page (Back, Esc, header close, settings...) must not keep
        // audio running. Done here, not in each exit path, so no navigation route can forget it.
        if !matches!(u.get_page().as_str(), "editor" | "player") {
            unsafe { let mut m = mpv.borrow_mut(); m.pending = None; if !m.file.is_empty() { m.cmd(&["stop"]); m.pending = None; m.release = true; m.file.clear(); m.tracks_loaded = false; u.window().request_redraw(); } }
        }
        if std::env::var_os("SHADOWLESS_TRACE_PLAYER").is_some() {
            thread_local! { static N: std::cell::Cell<u32> = const { std::cell::Cell::new(0) }; }
            let n = N.with(|c| { c.set(c.get() + 1); c.get() });
            if n % 10 == 0 { unsafe { let m = mpv.borrow(); eprintln!("player-trace playhead={} page={} file={:?} paused={} time-pos={:.2} osd={}x{} margins l{} r{} t{} b{}", u.get_editor_playhead_ms(), u.get_page(), m.file, m.is_paused(), m.dbl("time-pos"), m.dbl("osd-dimensions/w"), m.dbl("osd-dimensions/h"), m.dbl("osd-dimensions/ml"), m.dbl("osd-dimensions/mr"), m.dbl("osd-dimensions/mt"), m.dbl("osd-dimensions/mb")); } }
        }
        if u.get_page() == "editor" { unsafe { let m = mpv.borrow(); let t = m.dbl("time-pos");
            let adopt = RESUME_PENDING.with(|p| { let mut pending = p.get(); let r = crate::editor_session::follow_player(!m.file.is_empty(), m.is_paused(), t, &mut pending, m.opened.elapsed().as_millis() as u64); p.set(pending); r });
            if let Some(ms) = adopt { u.set_editor_playhead_ms(ms); } u.set_paused(m.is_paused()); } }
        if u.get_page() == "player" { unsafe {
        let mut m = mpv.borrow_mut();
        {
            let names: Vec<String> = u.get_clips().iter().map(|c| c.name.to_string()).collect();
            let at = names.iter().position(|n| *n == u.get_current_name().as_str());
            u.set_has_previous(at.is_some_and(|i| i > 0));
            u.set_has_next(at.is_some_and(|i| i + 1 < names.len()));
        }
        u.set_position(m.dbl("time-pos") as f32); u.set_duration(m.dbl("duration") as f32); u.set_paused(m.is_paused());
        let titles_ready = m.titles.lock().map(|t| t.is_some()).unwrap_or(true) || m.opened.elapsed() > Duration::from_secs(3);
        if !m.file.is_empty() && !m.tracks_loaded && m.dbl("duration") > 0.0 && titles_ready {
            m.tracks_loaded = true;
            let tracks = m.audio_tracks();
            u.set_player_tracks(ModelRc::new(VecModel::from(tracks.iter().map(|(id, label)| TrackRow { label: label.as_str().into(), index: *id as i32, on: true, wave: slint::Image::default(), gain: 0 }).collect::<Vec<_>>())));
            // Everything the clip recorded is audible by default (system + microphone + apps).
            // A "(all audio)" track already contains the "(app)" tracks: playing both would double them.
            let all_audio = tracks.iter().any(|t| t.1.contains("(all audio)"));
            u.set_player_overlap(false);
            if all_audio {
                let model = u.get_player_tracks();
                for (i, t) in tracks.iter().enumerate() { if t.1.contains("(app)") { if let Some(mut r) = model.row_data(i) { r.on = false; model.set_row_data(i, r); } } }
            }
            if tracks.len() > 1 { let ids: Vec<i64> = tracks.iter().filter(|t| !(all_audio && t.1.contains("(app)"))).map(|t| t.0).collect(); m.tracks_loaded = false; m.set_str("lavfi-complex", ""); m.apply_audio(&ids); m.tracks_loaded = true; }
        }
        // What libmpv really uses: an empty/`null` output means silence by design, not by capture.
        let ao = m.get_str("current-ao");
        let rate = m.get_str("audio-params/samplerate");
        let info = if m.file.is_empty() { String::new() } else if ao.is_empty() { "Audio output: none (no sound device opened)".to_owned() } else if ao == "null" { "Audio output: null (silent fallback)".to_owned() } else { format!("Audio output: {ao}{}", if rate.is_empty() { String::new() } else { format!(" · {rate} Hz") }) };
        u.set_player_audio_info(info.into());
    } } }); }
    ui.set_player_available(true);
    tick
}
