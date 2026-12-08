//! libmpv playback (feature `mpv`). Ported from the validated Slint prototype: GL state isolation
//! around every mpv render, resolver refresh per rendering notification, and the mpv render
//! context freed on leaving the player. GL playback is verified on Linux/NVIDIA only.
use crate::MainWindow;
use libmpv2_sys::*;
use slint::ComponentHandle;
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
struct Mpv { init: c_int, h: *mut mpv_handle, ctx: *mut mpv_render_context, pending: Option<String>, release: bool }
fn cstr(s: &str) -> CString { CString::new(s).unwrap() }
impl Mpv {
    unsafe fn new() -> Self {
        let h = mpv_create();
        let set = |k: &str, v: &str| { mpv_set_option_string(h, cstr(k).as_ptr(), cstr(v).as_ptr()); };
        set("vo", "libmpv"); set("keep-open", "yes"); set("terminal", "no"); if let Ok(p) = std::env::var("SHADOWLESS_MPV_LOG") { set("msg-level", "all=v"); set("log-file", &p); } set("audio-display", "no");
        set("hwdec", &std::env::var("SHADOWLESS_HWDEC").unwrap_or("auto-safe".into()));
        set("ao", &std::env::var("SHADOWLESS_AO").unwrap_or(if cfg!(windows) { "wasapi,null" } else { "pipewire,null" }.into()));
        let init = mpv_initialize(h);
        Mpv { init, h, ctx: std::ptr::null_mut(), pending: None, release: false }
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
    unsafe fn pause(&self, p: bool) { let mut v: c_int = p as c_int; mpv_set_property(self.h, cstr("pause").as_ptr(), mpv_format_MPV_FORMAT_FLAG, &mut v as *mut c_int as *mut c_void); }
    unsafe fn is_paused(&self) -> bool { let mut v: c_int = 0; mpv_get_property(self.h, cstr("pause").as_ptr(), mpv_format_MPV_FORMAT_FLAG, &mut v as *mut c_int as *mut c_void); v != 0 }
}

/// Wires the player page: open (by clip file name in `clips_dir`), pause, seek, leave.
pub fn attach(ui: &MainWindow, clips_dir: Option<PathBuf>) -> slint::Timer {
    unsafe { libc::setlocale(libc::LC_NUMERIC, c"C".as_ptr()) }; // libmpv refuses other numeric locales
    let mpv = Rc::new(RefCell::new(unsafe { Mpv::new() }));
    let weak_ptr = Box::into_raw(Box::new(ui.as_weak())) as *mut c_void;
    {
        let mpv = mpv.clone();
        let last_size = Cell::new((0u32, 0u32));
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
                    let on_player = ui.get_page() == "player";
                    {
                        let mut m = mpv.borrow_mut();
                        if m.ctx.is_null() {
                            if let Some(f) = m.pending.take() {
                                if m.create_ctx(weak_ptr) { m.cmd(&["loadfile", &f]); m.pause(false); ui.set_player_error("".into()); }
                                else { ui.set_player_error("Playback is unavailable: libmpv could not start its OpenGL renderer.".into()); }
                            }
                        } else if m.release && !on_player { m.free_ctx(); }
                    }
                    let m = mpv.borrow();
                    let glb = gl_holder.borrow();
                    if let (Some(gl), false, true) = (glb.as_ref(), m.ctx.is_null(), on_player) {
                        let size = ui.window().size();
                        if last_size.get() != (size.width, size.height) {
                            last_size.set((size.width, size.height));
                            m.set_str("video-margin-ratio-left", &format!("{}", 200.0 / size.width as f64));
                            m.set_str("video-margin-ratio-bottom", &format!("{}", 96.0 / size.height as f64));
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
            if name.contains(['/', '\\']) || name.starts_with('.') { return; }
            let file = dir.join(name.as_str()).to_string_lossy().into_owned();
            unsafe {
                let mut m = mpv.borrow_mut();
                m.release = false;
                if m.ctx.is_null() { m.pending = Some(file); } else { m.cmd(&["loadfile", &file]); m.pause(false); }
            }
            if let Some(u) = w.upgrade() { u.set_paused(false); u.window().request_redraw(); }
        });
    }
    { let (mpv, w) = (mpv.clone(), ui.as_weak()); ui.on_toggle_pause(move || unsafe { let m = mpv.borrow(); m.pause(!m.is_paused()); if let Some(u) = w.upgrade() { u.set_paused(m.is_paused()); } }); }
    { let mpv = mpv.clone(); ui.on_seek(move |f| unsafe { let m = mpv.borrow(); let d = m.dbl("duration"); m.cmd(&["seek", &format!("{}", f as f64 * d), "absolute"]); }); }
    { let (mpv, w) = (mpv.clone(), ui.as_weak()); ui.on_leave_player(move || unsafe { let mut m = mpv.borrow_mut(); m.cmd(&["stop"]); m.pending = None; m.release = true; if let Some(u) = w.upgrade() { u.window().request_redraw(); } }); }
    // Position/duration refresh only while the player page is visible.
    let tick = slint::Timer::default();
    { let (mpv, w) = (mpv, ui.as_weak()); tick.start(slint::TimerMode::Repeated, Duration::from_millis(100), move || if let Some(u) = w.upgrade() { if u.get_page() == "player" { unsafe { let m = mpv.borrow(); u.set_position(m.dbl("time-pos") as f32); u.set_duration(m.dbl("duration") as f32); } } }); }
    ui.set_player_available(true);
    tick
}
