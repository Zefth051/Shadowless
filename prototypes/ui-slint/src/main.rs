use libmpv2_sys::*;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::rc::Rc;
use std::time::{Duration, Instant};

slint::include_modules!();

thread_local! { static GPA: std::cell::Cell<Option<*const dyn Fn(&CStr) -> *const c_void>> = const { std::cell::Cell::new(None) }; }
unsafe extern "C" fn get_proc(_: *mut c_void, name: *const c_char) -> *mut c_void {
    GPA.with(|g| g.get().map(|f| (*f)(CStr::from_ptr(name)) as *mut c_void).unwrap_or(std::ptr::null_mut()))
}
unsafe extern "C" fn on_update(ctx: *mut c_void) {   // called by mpv from any thread
    let weak = &*(ctx as *const slint::Weak<MainWindow>);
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
struct Mpv { h: *mut mpv_handle, ctx: *mut mpv_render_context, pending: Option<String>, release: bool }
fn cstr(s: &str) -> CString { CString::new(s).unwrap() }
impl Mpv {
    unsafe fn new() -> Self {
        let h = mpv_create();
        let set = |k: &str, v: &str| { mpv_set_option_string(h, cstr(k).as_ptr(), cstr(v).as_ptr()); };
        set("vo", "libmpv"); set("keep-open", "yes"); set("terminal", "no"); if let Ok(p) = std::env::var("SHADOWLESS_MPV_LOG") { set("msg-level", "all=v"); set("log-file", &p); } set("audio-display", "no");
        set("hwdec", &std::env::var("SHADOWLESS_HWDEC").unwrap_or("auto-safe".into()));
        set("ao", &std::env::var("SHADOWLESS_AO").unwrap_or(if cfg!(windows) { "wasapi,null" } else { "pipewire,null" }.into()));
        mpv_initialize(h);
        Mpv { h, ctx: std::ptr::null_mut(), pending: None, release: false }
    }
    /// GL context must be current (called from the rendering notifier).
    unsafe fn create_ctx(&mut self, weak_ptr: *mut c_void) {
        if !self.ctx.is_null() { return; }
        let mut gl = mpv_opengl_init_params { get_proc_address: Some(get_proc), get_proc_address_ctx: std::ptr::null_mut() };
        let mut adv: c_int = 1;
        let mut p = [mpv_render_param { type_: mpv_render_param_type_MPV_RENDER_PARAM_API_TYPE, data: c"opengl".as_ptr() as *mut c_void },
            mpv_render_param { type_: mpv_render_param_type_MPV_RENDER_PARAM_OPENGL_INIT_PARAMS, data: &mut gl as *mut _ as *mut c_void },
            mpv_render_param { type_: mpv_render_param_type_MPV_RENDER_PARAM_ADVANCED_CONTROL, data: &mut adv as *mut _ as *mut c_void },
            mpv_render_param { type_: mpv_render_param_type_MPV_RENDER_PARAM_INVALID, data: std::ptr::null_mut() }];
        mpv_render_context_create(&mut self.ctx, self.h, p.as_mut_ptr());
        if !self.ctx.is_null() { mpv_render_context_set_update_callback(self.ctx, Some(on_update), weak_ptr); }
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
    unsafe fn get_str(&self, k: &str) -> String { let p = mpv_get_property_string(self.h, cstr(k).as_ptr()); if p.is_null() { String::new() } else { let r = CStr::from_ptr(p).to_string_lossy().into_owned(); mpv_free(p as *mut c_void); r } }
    unsafe fn dbl(&self, k: &str) -> f64 { let mut v = 0f64; mpv_get_property(self.h, cstr(k).as_ptr(), mpv_format_MPV_FORMAT_DOUBLE, &mut v as *mut f64 as *mut c_void); v }
    unsafe fn pause(&self, p: bool) { let mut v: c_int = p as c_int; mpv_set_property(self.h, cstr("pause").as_ptr(), mpv_format_MPV_FORMAT_FLAG, &mut v as *mut c_int as *mut c_void); }
    unsafe fn is_paused(&self) -> bool { let mut v: c_int = 0; mpv_get_property(self.h, cstr("pause").as_ptr(), mpv_format_MPV_FORMAT_FLAG, &mut v as *mut c_int as *mut c_void); v != 0 }
}

#[cfg(target_os = "linux")]
fn proc_kb(file: &str, key: &str) -> u64 { std::fs::read_to_string(file).ok().and_then(|t| t.lines().find(|l| l.starts_with(key)).and_then(|l| l.split_whitespace().nth(1).and_then(|v| v.parse().ok()))).unwrap_or(0) }
/// (cpu_ms, rss_kb, hwm_kb, pss_kb). Linux: /proc. Windows: TODO GetProcessMemoryInfo (WorkingSetSize/PeakWorkingSetSize) + GetProcessTimes via windows-sys; zeros until the Windows kit measures it.
#[cfg(target_os = "linux")]
fn proc_stats() -> (i64, u64, u64, u64) {
    let mut t: libc::tms = unsafe { std::mem::zeroed() }; unsafe { libc::times(&mut t) };
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as i64;
    ((t.tms_utime + t.tms_stime) as i64 * 1000 / hz, proc_kb("/proc/self/status", "VmRSS:"), proc_kb("/proc/self/status", "VmHWM:"), proc_kb("/proc/self/smaps_rollup", "Pss:"))
}
#[cfg(not(target_os = "linux"))]
fn proc_stats() -> (i64, u64, u64, u64) { (0, 0, 0, 0) }
fn bench_report(first: i64, wall: u128) {
    let (cpu, rss, hwm, pss) = proc_stats();
    println!("BENCH {{\"first_frame_ms\":{},\"wall_ms\":{},\"cpu_ms\":{},\"rss_kb\":{},\"hwm_kb\":{},\"pss_kb\":{}}}", first, wall, cpu, rss, hwm, pss);
}

fn main() {
    let start = Instant::now();
    let scroll_secs: f64 = std::env::var("SHADOWLESS_SCROLL").ok().and_then(|v| v.parse().ok()).unwrap_or(0.0);
    unsafe { libc::setlocale(libc::LC_NUMERIC, c"C".as_ptr()) };   // libmpv refuses any other numeric locale
    let args: Vec<String> = std::env::args().collect();
    let dir = args.get(1).cloned().unwrap_or(".".into());
    let bench: u64 = if args.get(2).map(|s| s.as_str()) == Some("--bench") { args.get(3).and_then(|s| s.parse().ok()).unwrap_or(0) } else { 0 };

    // SHADOWLESS_SYNTH=N: N synthetic clips in memory (8 shared generated thumbnails), instead of $dir/library.tsv
    let synth: usize = std::env::var("SHADOWLESS_SYNTH").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let game_names = ["Valorant", "Apex", "Counter-Strike 2", "Overwatch", "Minecraft", "Fortnite"];
    let synth_thumbs: Vec<slint::Image> = (0..8u8).map(|k| { let mut b = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(216, 122);
        for (i, px) in b.make_mut_slice().iter_mut().enumerate() { let (x, y) = ((i % 216) as u32, (i / 216) as u32); *px = slint::Rgba8Pixel { r: (x as u8).wrapping_add(k * 30), g: (y * 2) as u8, b: 90 + k * 20, a: 255 }; }
        slint::Image::from_rgba8(b) }).collect();
    let all: Vec<(String, String, String, String)> = if synth > 0 {
        (0..synth).map(|i| (format!("clip-{i:04}"), game_names[i % game_names.len()].into(), format!("{} s", 15 + (i * 7) % 105), (i % 8).to_string())).collect()
    } else { std::fs::read_to_string(format!("{dir}/library.tsv")).unwrap_or_default().lines()
        .filter_map(|l| { let c: Vec<&str> = l.split('\t').collect(); (c.len() >= 4).then(|| (c[0].into(), c[1].into(), c[2].into(), c[3].into())) }).collect() };
    let to_clip = { let st = synth_thumbs.clone(); move |c: &(String, String, String, String)| Clip { name: c.0.clone().into(), game: c.1.clone().into(), len: c.2.clone().into(),
        thumb: if synth > 0 { st[c.3.parse::<usize>().unwrap_or(0) % 8].clone() } else { slint::Image::load_from_path(std::path::Path::new(&c.3)).unwrap_or_default() } } };
    let model = Rc::new(VecModel::from(all.iter().map(&to_clip).collect::<Vec<_>>()));
    let rows_model: Rc<VecModel<ModelRc<Clip>>> = Rc::new(VecModel::default());
    let cols = Rc::new(std::cell::Cell::new(4usize)); let cur_filter = Rc::new(std::cell::RefCell::new(String::new()));
    let rebuild: Rc<dyn Fn()> = { let (all, rows_model, cols, cur_filter, to_clip) = (all.clone(), rows_model.clone(), cols.clone(), cur_filter.clone(), to_clip.clone());
        Rc::new(move || { let f = cur_filter.borrow(); let clips: Vec<Clip> = all.iter().filter(|c| f.is_empty() || c.1 == f.as_str()).map(&to_clip).collect();
            rows_model.set_vec(clips.chunks(cols.get().max(1)).map(|r| ModelRc::new(VecModel::from(r.to_vec()))).collect::<Vec<_>>()); }) };

    let ui = MainWindow::new().unwrap();
    ui.set_clips(ModelRc::from(model.clone())); ui.set_rows(ModelRc::from(rows_model.clone()));
    ui.set_virtualized(std::env::var("SHADOWLESS_FLAT_LIST").is_err());
    { let (cols, rebuild) = (cols.clone(), rebuild.clone()); ui.on_relayout(move |c| { if cols.get() != c as usize { cols.set(c as usize); rebuild(); } }); }
    rebuild();
    let games: Vec<SharedString> = ["", "Valorant", "Apex", "Counter-Strike 2", "Overwatch", "Minecraft", "Fortnite"].iter().map(|g| (*g).into()).collect();
    ui.set_games(ModelRc::new(VecModel::from(games)));
    { let m = model.clone(); let all = all.clone(); let (cur_filter, rebuild) = (cur_filter.clone(), rebuild.clone()); let to_clip = to_clip.clone(); ui.on_filter_changed(move |g| { *cur_filter.borrow_mut() = g.to_string(); let rows: Vec<Clip> = all.iter().filter(|c| g.is_empty() || c.1 == g.as_str()).map(&to_clip).collect(); m.set_vec(rows); rebuild(); }); }

    let mpv = Rc::new(std::cell::RefCell::new(unsafe { Mpv::new() }));
    let first_frame = Rc::new(std::cell::Cell::new(-1i64));
    let frame_times: Rc<std::cell::RefCell<Vec<f64>>> = Rc::new(std::cell::RefCell::new(Vec::new()));
    let weak_box: Box<slint::Weak<MainWindow>> = Box::new(ui.as_weak());
    let weak_ptr = Box::into_raw(weak_box) as *mut c_void;
    {
        let (mpv, ff, frames) = (mpv.clone(), first_frame.clone(), frame_times.clone());
        let last_size = Rc::new(std::cell::Cell::new((0u32, 0u32)));
        let gl_holder: Rc<std::cell::RefCell<Option<Gl>>> = Rc::new(std::cell::RefCell::new(None));
        let w = ui.as_weak();
        ui.window().set_rendering_notifier(move |state, api| {
            // The resolver reference is only valid during this call: refresh it on EVERY notification (mpv resolves GL symbols whenever its context is created).
            if let slint::GraphicsAPI::NativeOpenGL { get_proc_address } = api {
                GPA.with(|g| g.set(Some(unsafe { std::mem::transmute::<&dyn Fn(&CStr) -> *const c_void, *const dyn Fn(&CStr) -> *const c_void>(get_proc_address) })));
            }
            match state {
            slint::RenderingState::RenderingSetup => {
                unsafe {
                    *gl_holder.borrow_mut() = Some(Gl::load());
                    if std::env::var_os("SHADOWLESS_PRELOAD").is_some() { mpv.borrow_mut().create_ctx(weak_ptr); }   // keep-warm strategy (measured separately)
                }
            },
            slint::RenderingState::BeforeRendering => unsafe {
                let on_player = w.upgrade().map(|u| u.get_page() == "player").unwrap_or(false);
                {
                    let mut mm = mpv.borrow_mut();
                    if mm.ctx.is_null() { if let Some(f) = mm.pending.take() { mm.create_ctx(weak_ptr); mm.cmd(&["loadfile", &f]); mm.pause(false); } }
                    else if mm.release && !on_player && std::env::var_os("SHADOWLESS_PRELOAD").is_none() { mm.free_ctx(); }
                }
                let m = mpv.borrow();
                let glb = gl_holder.borrow(); let gl = glb.as_ref();
                if let (Some(gl), false) = (gl, m.ctx.is_null()) { if w.upgrade().map(|u| u.get_page() == "player").unwrap_or(false) {
                    let size = w.upgrade().unwrap().window().size();
                    if last_size.get() != (size.width, size.height) { last_size.set((size.width, size.height)); m.set_str("video-margin-ratio-left", &format!("{}", 200.0 / size.width as f64)); m.set_str("video-margin-ratio-bottom", &format!("{}", 96.0 / size.height as f64)); }
                    gl.with_mpv_state(|cur_fb, _vp| {
                        let mut fbo = mpv_opengl_fbo { fbo: cur_fb, w: size.width as c_int, h: size.height as c_int, internal_format: 0 };
                        let mut flip: c_int = if cur_fb == 0 { 1 } else { 0 };
                        let mut p = [mpv_render_param { type_: mpv_render_param_type_MPV_RENDER_PARAM_OPENGL_FBO, data: &mut fbo as *mut _ as *mut c_void },
                            mpv_render_param { type_: mpv_render_param_type_MPV_RENDER_PARAM_FLIP_Y, data: &mut flip as *mut _ as *mut c_void },
                            mpv_render_param { type_: mpv_render_param_type_MPV_RENDER_PARAM_INVALID, data: std::ptr::null_mut() }];
                        mpv_render_context_render(m.ctx, p.as_mut_ptr());
                    });
                } }
            },
            slint::RenderingState::AfterRendering => { if ff.get() < 0 { ff.set(start.elapsed().as_millis() as i64); } frames.borrow_mut().push(start.elapsed().as_secs_f64() * 1000.0); },
            slint::RenderingState::RenderingTeardown => unsafe { mpv.borrow_mut().free_ctx(); },
            _ => {}
            }
        }).expect("OpenGL rendering notifier (femtovg)");
    }
    let clip_idx = std::cell::Cell::new(0usize);
    { let mpv = mpv.clone(); let d = dir.clone(); let w_open = ui.as_weak(); ui.on_open_clip(move |_| { let i = clip_idx.get(); clip_idx.set(i + 1); unsafe { let mut m = mpv.borrow_mut(); let f = format!("{d}/clips/clip-0{}.mp4", 1 + i % 3); m.release = false; if m.ctx.is_null() { m.pending = Some(f); } else { m.cmd(&["loadfile", &f]); m.pause(false); } } if let Some(u) = w_open.upgrade() { u.window().request_redraw(); } }); }
    { let mpv = mpv.clone(); let w = ui.as_weak(); ui.on_toggle_pause(move || unsafe { let m = mpv.borrow(); m.pause(!m.is_paused()); if let Some(u) = w.upgrade() { u.set_paused(m.is_paused()); } }); }
    { let mpv = mpv.clone(); ui.on_seek(move |f| unsafe { let m = mpv.borrow(); let d = m.dbl("duration"); m.cmd(&["seek", &format!("{}", f as f64 * d), "absolute"]); }); }
    { let mpv = mpv.clone(); let w_l = ui.as_weak(); ui.on_leave_player(move || unsafe { let mut m = mpv.borrow_mut(); m.cmd(&["stop"]); m.pending = None; m.release = true; if let Some(u) = w_l.upgrade() { u.window().request_redraw(); } }); }

    // position/duration refresh only while the player page is visible (same 100 ms cadence as the Qt prototype)
    let tick = slint::Timer::default();
    { let (mpv, w) = (mpv.clone(), ui.as_weak()); tick.start(slint::TimerMode::Repeated, Duration::from_millis(100), move || if let Some(u) = w.upgrade() { if u.get_page() == "player" { unsafe { let m = mpv.borrow(); u.set_position(m.dbl("time-pos") as f32); u.set_duration(m.dbl("duration") as f32); } } }); }
    // overlay window (separate, frameless, transparent)
    let overlay = OverlayWindow::new().unwrap(); if std::env::var_os("SHADOWLESS_NO_OVERLAY").is_none() { overlay.show().unwrap(); }
    // scripted scenario for --bench, identical to the Qt prototype
    let cycles: u32 = std::env::var("SHADOWLESS_CYCLES").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let cyc_timer = slint::Timer::default();
    if cycles > 0 {   // open/close stress: open (0.9 s) -> leave (0.6 s) x N, then quit
        let w = ui.as_weak(); let n = std::cell::Cell::new(0u32);
        cyc_timer.start(slint::TimerMode::Repeated, Duration::from_millis(750), move || if let Some(u) = w.upgrade() {
            let k = n.get(); n.set(k + 1);
            if k >= cycles * 2 { eprintln!("CYCLES_DONE {cycles}"); let _ = slint::quit_event_loop(); }
            else if k % 2 == 0 { u.set_current_name("clip-04".into()); u.set_page("player".into()); u.invoke_open_clip("c".into()); }
            else { u.invoke_leave_player(); u.set_page("library".into()); }
        });
    }
    let _timers: Vec<slint::Timer> = if bench > 0 && scroll_secs == 0.0 {  // (the scripted --bench scenario leaves the library page; not combined with the scroll bench)
        let mk = |ms: u64, f: Box<dyn Fn()>| { let t = slint::Timer::default(); t.start(slint::TimerMode::SingleShot, Duration::from_millis(ms), move || f()); t };
        let w = ui.as_weak(); let w2 = w.clone(); let w3 = w.clone(); let mpv2 = mpv.clone(); let mpv3 = mpv.clone();
        vec![mk(2000, Box::new(move || if let Some(u) = w.upgrade() { u.set_current_name("clip-04".into()); u.set_page("player".into()); u.invoke_open_clip("clip-04".into()); })),
             mk(5000, Box::new(move || if let Some(u) = w2.upgrade() { u.set_toast_on(true); })),
             mk(7000, Box::new(move || if let Some(u) = w3.upgrade() { u.invoke_leave_player(); u.set_page("settings".into()); })),
             mk(6000, Box::new(move || unsafe { let m = mpv3.borrow(); eprintln!("MPVSTATS hwdec={} drop={} dec_drop={} vo_delayed={} fps={}", m.get_str("hwdec-current"), m.get_str("frame-drop-count"), m.get_str("decoder-frame-drop-count"), m.get_str("vo-delayed-frame-count"), m.get_str("estimated-vf-fps")); })),
             mk(bench * 1000, Box::new(|| { let _ = slint::quit_event_loop(); }))]
    } else { vec![] };
    // SHADOWLESS_SCROLL=secs: scripted triangle-wave scroll over the whole library after 1.5 s; frame-interval percentiles printed as SCROLLBENCH
    let scroll_timer = slint::Timer::default(); let scroll_window = Rc::new(std::cell::Cell::new((0.0f64, 0.0f64)));
    if scroll_secs > 0.0 {
        let (w, cols, n, ft, sw) = (ui.as_weak(), cols.clone(), all.len(), frame_times.clone(), scroll_window.clone());
        let t0 = Instant::now();
        scroll_timer.start(slint::TimerMode::Repeated, Duration::from_millis(4), move || if let Some(u) = w.upgrade() {
            let t = t0.elapsed().as_secs_f64(); if t < 1.5 { return; }
            if sw.get().0 == 0.0 { sw.set((ft.borrow().len() as f64, t * 1000.0)); }
            let view_h = u.window().size().height as f32 / u.window().scale_factor() - 80.0;
            let max = ((n as f32 / cols.get() as f32).ceil() * 172.0 - view_h).max(0.0);
            let ph = ((t - 1.5) / 4.0) % 2.0; let tri = if ph < 1.0 { ph } else { 2.0 - ph };       // 4 s per sweep, full library each way
            u.set_scroll_y(max * tri as f32); u.window().request_redraw(); if std::env::var_os("SHADOWLESS_SCROLL_DEBUG").is_some() && (t * 4.0) as i64 % 4 == 0 { eprintln!("scroll t={t:.2} max={max} view_h={view_h} cols={} y={}", cols.get(), u.get_scroll_y()); }
            if t > 1.5 + scroll_secs { let _ = slint::quit_event_loop(); } });
    }
    ui.run().unwrap();
    if scroll_secs > 0.0 {
        let fr = frame_times.borrow(); let from = scroll_window.get().0 as usize; let mut d: Vec<f64> = fr[from.min(fr.len())..].windows(2).map(|w| w[1] - w[0]).collect();
        if !d.is_empty() { d.sort_by(|a, b| a.partial_cmp(b).unwrap()); let p = |q: f64| d[((d.len() as f64 - 1.0) * q) as usize];
            let over = d.iter().filter(|x| **x > 25.0).count();
            println!("SCROLLBENCH {{\"clips\":{},\"virtualized\":{},\"frames\":{},\"p50_ms\":{:.2},\"p95_ms\":{:.2},\"p99_ms\":{:.2},\"max_ms\":{:.2},\"frames_over_25ms\":{}}}", all.len(), std::env::var("SHADOWLESS_FLAT_LIST").is_err(), d.len() + 1, p(0.5), p(0.95), p(0.99), d[d.len() - 1], over); }
    }
    if bench > 0 || scroll_secs > 0.0 { bench_report(first_frame.get(), start.elapsed().as_millis()); }
}
