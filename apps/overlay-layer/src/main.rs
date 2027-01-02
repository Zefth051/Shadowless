//! Standalone overlay process: wlr-layer-shell surfaces (smithay-client-toolkit) + Slint SOFTWARE renderer into wl_shm,
//! driven by JSON-lines IPC from the Core. Three independent surfaces, each created only while needed:
//!   - indicator (30x30, passive, only while replay/recording/feedback is active and enabled),
//!   - toasts (passive, only while a notification is alive),
//!   - menu (fullscreen, interactive, only while open; destroyed on close).
//! Idle cost target: zero wakeups (poll without timeout) when nothing exists or animates.
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, ModelRc, PhysicalSize, SharedString, VecModel};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, Region},
    delegate_compositor, delegate_keyboard, delegate_layer, delegate_output, delegate_pointer, delegate_registry, delegate_seat, delegate_shm,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers}, pointer::{PointerEvent, PointerEventKind, PointerHandler}, Capability, SeatHandler, SeatState},
    shell::{wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface, LayerSurfaceConfigure}, WaylandSurface},
    shm::{slot::SlotPool, Shm, ShmHandler},
};
use std::{cell::RefCell, io::{Read, Write}, os::fd::AsRawFd, os::unix::net::UnixStream, rc::Rc, time::{Duration, Instant}};
use wayland_client::{globals::registry_queue_init, protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface}, Connection, QueueHandle};

slint::include_modules!();
thread_local! { static FRAMES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) }; }

#[path = "../../overlay-common/state.rs"]
mod state;
#[path = "../../overlay-common/view.rs"]
mod view;
use state::{corner_axes, jbool, jnum, jstr, Sound, State, INDICATOR_SIZE, MARGIN};
use view::{update_indicator, update_toasts, SoftwarePlatform};

#[allow(dead_code)]
enum Ui { Indicator(IndicatorView), Toasts(ToastView), Menu(MenuView), Input(InputHudView) }
#[derive(PartialEq, Clone, Copy)]
enum Kind { Indicator, Toasts, Menu, Input }

/// Uniform shrink of the quick menu (design minimum 1100 x 600 logical px) on small or highly scaled screens.
/// Applied through the window scale factor, which the software renderer honours (it ignores `transform-scale`,
/// Slint #6068): the menu then lays out at `size / k` and is drawn `k` times smaller, exactly like a scale transform.
fn menu_fit(w: u32, h: u32) -> f32 {
    if w == 0 || h == 0 {
        return 1.0;
    }
    (w as f32 * 0.94 / 1100.0).min(h as f32 * 0.9 / 600.0).min(1.0)
}

struct Surf {
    kind: Kind, layer: LayerSurface, configured: bool, win: Rc<MinimalSoftwareWindow>, ui: Ui,
    w: u32, h: u32, scale: i32, pix: Vec<PremultipliedRgbaColor>, dirty: bool,
    // layout this surface was created for; a changed layout recreates it
    key: String,
}

/// Live input HUD settings and geometry from Core's config frame (`hud`, `hkeys`, ...).
#[derive(Clone, PartialEq)]
struct Hud { layout: String, corner: String, scale: i64, opacity: i64, w: f32, h: f32, keys: Vec<(String, HudKey)> }

fn parse_hud(line: &str) -> Option<Hud> {
    let layout = jstr(line, "hud").filter(|l| l != "none" && !l.is_empty())?;
    let keys = jstr(line, "hkeys")?.split(';').filter_map(|row| {
        let f: Vec<&str> = row.split('|').collect();
        let [id, label, shape, x, y, w, h] = f.as_slice() else { return None };
        let n = |v: &str| v.parse::<f32>().ok().filter(|v| v.is_finite() && *v >= 0.0 && *v < 1000.0);
        Some((id.to_string(), HudKey { label: (*label).into(), shape: (*shape).into(), x: n(x)?, y: n(y)?, w: n(w)?, h: n(h)?, decoration: id.is_empty(), down: false }))
    }).collect::<Vec<_>>();
    let dim = |key: &str| jnum(line, key).map(|v| v as f32 / 100.0).filter(|v| *v > 0.0 && *v < 200.0);
    Some(Hud {
        layout, keys,
        corner: jstr(line, "hcorner").unwrap_or_else(|| "bottom-left".into()),
        scale: jnum(line, "hscale").unwrap_or(100).clamp(50, 200),
        opacity: jnum(line, "hopacity").unwrap_or(85).clamp(20, 100),
        w: dim("hw")?, h: dim("hh")?,
    })
}

struct App {
    registry: RegistryState, seat: SeatState, output: OutputState, shm: Shm, pool: SlotPool, compositor: CompositorState, layer_shell: LayerShell,
    surfaces: Vec<Surf>, platform: SoftwarePlatform,
    keyboard: Option<wl_keyboard::WlKeyboard>, pointer: Option<wl_pointer::WlPointer>,
    out_events: Rc<RefCell<Vec<String>>>, exit: bool,
    // state mirrored from Core
    state: State, interactive: bool, dialog: u64, dialog_ack: Option<u64>, no_menu: bool, icon: String, buffer: i32,
    gallery: Rc<VecModel<GalleryItem>>, gallery_total: i32, sound_path: Option<std::path::PathBuf>, menu_icon: String,
    parked_menu: Option<(SharedString, i32)>,
    hud: Option<Hud>, held: std::collections::BTreeSet<String>, hud_dirty: bool,
}

fn corner(name: &str) -> (Anchor, bool, bool) {
    let (bottom, left) = corner_axes(name);
    let vertical = if bottom { Anchor::BOTTOM } else { Anchor::TOP };
    let horizontal = if left { Anchor::LEFT } else { Anchor::RIGHT };
    (vertical | horizontal, bottom, left)
}

impl Surf {
    /// Logical-to-Slint factor: 1 except for a quick menu that must shrink to fit.
    fn fit(&self) -> f32 {
        if self.kind == Kind::Menu { menu_fit(self.w, self.h) } else { 1.0 }
    }
    fn apply_scale(&self) {
        self.win.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: self.scale as f32 * self.fit() });
        self.win.set_size(PhysicalSize::new((self.w as i32 * self.scale) as u32, (self.h as i32 * self.scale) as u32));
    }
}

impl App {
    fn create(&mut self, qh: &QueueHandle<Self>, kind: Kind, anchor: Anchor, margin: (i32, i32, i32, i32), size: (u32, u32), key: String) {
        let ui = match kind {
            Kind::Indicator => Ui::Indicator(IndicatorView::new().unwrap()),
            Kind::Toasts => Ui::Toasts(ToastView::new().unwrap()),
            Kind::Menu => Ui::Menu(MenuView::new().unwrap()),
            Kind::Input => Ui::Input(InputHudView::new().unwrap()),
        };
        match &ui { Ui::Indicator(u) => u.show().unwrap(), Ui::Toasts(u) => u.show().unwrap(), Ui::Menu(u) => u.show().unwrap(), Ui::Input(u) => u.show().unwrap() }
        let win = self.platform.take_window();
        let surface = self.compositor.create_surface(qh);
        let layer = self.layer_shell.create_layer_surface(qh, surface, Layer::Overlay, Some("shadowless-overlay"), None);
        layer.set_anchor(anchor);
        layer.set_margin(margin.0, margin.1, margin.2, margin.3);
        layer.set_size(size.0, size.1);
        layer.set_exclusive_zone(-1);
        if kind == Kind::Menu {
            layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        } else {
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            let region = Region::new(&self.compositor).expect("region");
            layer.set_input_region(Some(region.wl_region())); // empty region = click-through
        }
        layer.commit();
        win.set_size(PhysicalSize::new(size.0.max(1), size.1.max(1)));
        self.surfaces.push(Surf { kind, layer, configured: false, win, ui, w: size.0, h: size.1, scale: 1, pix: vec![], dirty: true, key });
    }

    fn remove(&mut self, kind: Kind) { self.surfaces.retain(|s| s.kind != kind); }
    fn has(&self, kind: Kind, key: &str) -> bool { self.surfaces.iter().any(|s| s.kind == kind && s.key == key) }

    /// Creates/destroys surfaces to match the state and pushes properties into the live components.
    fn sync(&mut self, qh: &QueueHandle<Self>) {
        if self.dialog != 0 {
            if let Some(menu) = self.surfaces.iter().find_map(|surface| match &surface.ui {
                Ui::Menu(menu) => Some(menu),
                _ => None,
            }) {
                self.parked_menu = Some((menu.get_view(), menu.get_fi()));
            }
            self.surfaces.clear();
            return;
        }
        // indicator
        let want = self.state.indicator_visible();
        let key = self.state.cfg.ipos.clone();
        if !want || !self.has(Kind::Indicator, &key) { self.remove(Kind::Indicator); }
        if want && !self.has(Kind::Indicator, &key) {
            let (anchor, _, _) = corner(&self.state.cfg.ipos);
            let margin = MARGIN as i32;
            self.create(qh, Kind::Indicator, anchor, (margin, margin, margin, margin), (INDICATOR_SIZE, INDICATOR_SIZE), key);
        }

        // toasts
        let large = self.state.large_toasts();
        let pos = &self.state.cfg.npos;
        let key = format!("{pos}-{large}");
        if self.state.toasts.is_empty() || !self.has(Kind::Toasts, &key) { self.remove(Kind::Toasts); }
        if !self.state.toasts.is_empty() && !self.has(Kind::Toasts, &key) {
            let (anchor, bottom, _) = corner(&self.state.cfg.npos);
            let shift = self.state.toast_margin() as i32;
            let margin = MARGIN as i32;
            let margins = if bottom { (margin, margin, shift, margin) } else { (shift, margin, margin, margin) };
            self.create(qh, Kind::Toasts, anchor, margins, self.state.toast_size(), key);
        }
        for s in &self.surfaces {
            match &s.ui {
                Ui::Indicator(u) => update_indicator(u, &self.state),
                Ui::Toasts(u) => update_toasts(u, &self.state),
                _ => {}
            }
        }

        // live input HUD: only while capture runs and the quick menu is closed
        let want = self.hud.is_some() && (self.state.replay || self.state.recording) && !self.interactive;
        let key = self.hud.as_ref().map(|h| format!("{}-{}-{}", h.layout, h.corner, h.scale)).unwrap_or_default();
        if !want || !self.has(Kind::Input, &key) { self.remove(Kind::Input); }
        if !want { self.held.clear(); }
        if let (true, false, Some(hud)) = (want, self.has(Kind::Input, &key), self.hud.clone()) {
            let (anchor, bottom, _) = corner(&hud.corner);
            let unit = 28.0 * hud.scale as f32 / 100.0;
            let shift = if self.state.cfg.indicator && self.state.cfg.ipos == hud.corner { 12 + 30 + 4 } else { 12 };
            let margin = if bottom { (12, 12, shift, 12) } else { (shift, 12, 12, 12) };
            self.create(qh, Kind::Input, anchor, margin, ((hud.w * unit).ceil() as u32 + 2, (hud.h * unit).ceil() as u32 + 2), key);
            self.hud_dirty = true;
            if let Some(Ui::Input(u)) = self.surfaces.last().map(|s| &s.ui) {
                u.set_unit(unit);
                u.set_alpha(hud.opacity as f32 / 100.0);
            }
        }
        if let (true, Some(hud)) = (std::mem::take(&mut self.hud_dirty), &self.hud) {
            for s in &self.surfaces {
                if let Ui::Input(u) = &s.ui {
                    let model: Vec<HudKey> = hud.keys.iter().map(|(id, k)| HudKey { down: !id.is_empty() && self.held.contains(id), ..k.clone() }).collect();
                    u.set_keys(ModelRc::new(VecModel::from(model)));
                    u.set_alpha(hud.opacity as f32 / 100.0); // opacity is not in the surface key: apply it to a live HUD too
                }
            }
        }

        // menu
        if !self.interactive { self.remove(Kind::Menu); }
        if self.interactive && !self.surfaces.iter().any(|s| s.kind == Kind::Menu) {
            self.menu_icon.clear();
            self.create(qh, Kind::Menu, Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT, (0, 0, 0, 0), (0, 0), "menu".into());
            let out = self.out_events.clone();
            if let Some(Ui::Menu(u)) = self.surfaces.last().map(|s| &s.ui) {
                if let Some((view, focus)) = self.parked_menu.take() {
                    u.set_view(view);
                    u.set_fi(focus);
                }
                u.set_gallery(ModelRc::from(self.gallery.clone()));
                let o = out.clone();
                u.on_action(move |a| {
                    let line = if a == "gallery-request" { "{\"ev\":\"gallery-request\"}".to_owned() } else { format!("{{\"ev\":\"overlay-action\",\"action\":\"{a}\"}}") };
                    o.borrow_mut().push(line);
                    // views that live in the main app: hand over and close
                    if a.starts_with("open-") { o.borrow_mut().push("{\"ev\":\"overlay-closed\"}".into()); }
                });
                let o = out.clone();
                u.on_closed(move || o.borrow_mut().push("{\"ev\":\"overlay-closed\"}".into()));
            }
        }
        for s in &self.surfaces {
            if let Ui::Menu(u) = &s.ui {
                u.set_replay(self.state.replay); u.set_recording(self.state.recording); u.set_paused(self.state.paused);
                u.set_buffer(self.buffer); u.set_sound(self.state.cfg.sound); u.set_indicator(self.state.cfg.indicator);
                if self.menu_icon != self.icon { self.menu_icon = self.icon.clone(); } u.set_gallery_total(self.gallery_total);
            }
        }
    }

    fn play(&self, sound: Sound) {
        let Some(path) = &self.sound_path else { return };
        // A player that is still reading the last sound keeps the old file.
        let _ = std::fs::remove_file(path);
        if std::fs::write(path, sound.wav()).is_err() { return; }
        for player in ["pw-play", "paplay", "aplay"] {
            if std::process::Command::new(player).arg(path).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().is_ok() { return; }
        }
    }

    fn ipc(&mut self, line: &str) {
        let event = jstr(line, "ev").unwrap_or_default();
        if let Some(sound) = self.state.apply_event(&event, line, Instant::now()) { self.play(sound); }
        match event.as_str() {
            "dialog" => {
                if let Some(serial) = jstr(line, "serial").and_then(|s| s.parse::<u64>().ok()) {
                    self.dialog = serial;
                    self.dialog_ack = (serial != 0).then_some(serial);
                }
            }
            "interactive" => {
                // With the dashboard hosted by the app (`--no-menu`), this process never shows the quick menu.
                let on = jbool(line, "on").unwrap_or(false) && !self.no_menu;
                if on && !self.interactive { self.out_events.borrow_mut().push("{\"ev\":\"gallery-request\"}".into()); }
                self.interactive = on;
            }
            "config" => {
                if let Some(v) = jstr(line, "icon") { self.icon = v; }
                if let Some(v) = jnum(line, "buffer") { self.buffer = v as i32; }
                let hud = parse_hud(line);
                if hud.as_ref().map(|h| &h.layout) != self.hud.as_ref().map(|h| &h.layout) { self.held.clear(); }
                self.hud = hud;
                self.hud_dirty = true;
            }
            "input" => {
                // Core only forwards ids of the chosen layout; anything else is ignored by the model lookup.
                if let Some(id) = jstr(line, "id") {
                    if jbool(line, "down").unwrap_or(false) { self.held.insert(id); } else { self.held.remove(&id); }
                    self.hud_dirty = true;
                }
            }
            "gallery" => {
                self.gallery_total = jnum(line, "total").unwrap_or(0) as i32;
                self.gallery.set_vec(parse_gallery(line));
            }
            "quit" => self.exit = true,
            _ => {}
        }
    }

    fn render(&mut self) {
        let App { surfaces, pool, .. } = self;
        for s in surfaces.iter_mut() {
            if !s.configured { continue; }
            let (pw, ph) = ((s.w as i32 * s.scale) as usize, (s.h as i32 * s.scale) as usize);
            if pw == 0 || ph == 0 { continue; }
            let clear = PremultipliedRgbaColor { red: 0, green: 0, blue: 0, alpha: 0 };
            if s.pix.len() != pw * ph { s.pix = vec![clear; pw * ph]; s.dirty = true; }
            let win = s.win.clone();
            let pix = &mut s.pix;
            let drew = win.draw_if_needed(|r| { pix.fill(clear); r.render(pix, pw); });
            if !drew && !s.dirty { continue; }
            s.dirty = false;
            FRAMES.with(|f| f.set(f.get() + 1));
            let (buf, canvas) = pool.create_buffer(pw as i32, ph as i32, (pw * 4) as i32, wl_shm::Format::Argb8888).expect("buffer");
            for (i, p) in s.pix.iter().enumerate() { canvas[i * 4..i * 4 + 4].copy_from_slice(&[p.blue, p.green, p.red, p.alpha]); }
            let _ = s.layer.wl_surface().set_buffer_scale(s.scale);
            s.layer.wl_surface().damage_buffer(0, 0, pw as i32, ph as i32);
            buf.attach_to(s.layer.wl_surface()).expect("attach");
            s.layer.commit();
        }
    }
}

fn parse_gallery(line: &str) -> Vec<GalleryItem> {
    let mut out = vec![];
    let Some(i) = line.find("\"items\":[") else { return out };
    let mut rest = &line[i + 9..];
    while let Some(open) = rest.find("[\"") {
        let body = &rest[open + 2..];
        let mut name = String::new();
        let mut chars = body.char_indices();
        let mut end = None;
        while let Some((idx, c)) = chars.next() {
            match c { '"' => { end = Some(idx); break; } '\\' => { if let Some((_, n)) = chars.next() { name.push(n); } } c => name.push(c) }
        }
        let Some(end) = end else { break };
        let tail = &body[end + 1..];
        let close = tail.find(']').unwrap_or(tail.len());
        let nums: Vec<u64> = tail[..close].split(',').filter_map(|n| n.trim().parse().ok()).collect();
        let info = nums.first().map(|b| format!("{:.1} MB", *b as f64 / 1_048_576.0)).unwrap_or_default();
        out.push(GalleryItem { name: name.into(), info: info.into() });
        rest = &tail[close..];
    }
    out
}

fn slint_key(e: &KeyEvent) -> Option<SharedString> {
    let s: &str = match e.keysym {
        Keysym::Escape => "\u{1b}", Keysym::Return | Keysym::KP_Enter => "\n", Keysym::Tab => "\t", Keysym::BackSpace => "\u{8}",
        Keysym::Up => "\u{f700}", Keysym::Down => "\u{f701}", Keysym::Left => "\u{f702}", Keysym::Right => "\u{f703}",
        _ => return e.utf8.as_deref().filter(|t| !t.is_empty()).map(SharedString::from),
    };
    Some(s.into())
}

// ---------------------------------------------------------------- Wayland handlers
impl CompositorHandler for App {
    // Integer output scale: render buffers at physical size (logical x scale) and tell Slint so text/shapes are sharp;
    // fractional scales are not negotiated (wp_fractional_scale), the compositor rounds them.
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &wl_surface::WlSurface, scale: i32) {
        let scale = scale.clamp(1, 4);
        if let Some(s) = self.surfaces.iter_mut().find(|s| s.layer.wl_surface() == surface) {
            if s.scale == scale { return; }
            s.scale = scale;
            s.apply_scale();
            s.dirty = true;
        }
    }
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}
impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState { &mut self.output }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}
impl LayerShellHandler for App {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        // the compositor took the surface away (e.g. the output went away): forget it; `sync` recreates what is still wanted
        let menu = self.surfaces.iter().any(|s| &s.layer == layer && s.kind == Kind::Menu);
        self.surfaces.retain(|s| &s.layer != layer);
        if menu { self.interactive = false; self.out_events.borrow_mut().push("{\"ev\":\"overlay-closed\"}".into()); }
    }
    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface, c: LayerSurfaceConfigure, _: u32) {
        if let Some(s) = self.surfaces.iter_mut().find(|s| &s.layer == layer) {
            if c.new_size.0 > 0 && c.new_size.1 > 0 && (s.w, s.h) != c.new_size {
                s.w = c.new_size.0; s.h = c.new_size.1;
                s.apply_scale();
            }
            s.configured = true; s.dirty = true;
        }
    }
}
impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState { &mut self.seat }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat, c: Capability) {
        if c == Capability::Keyboard && self.keyboard.is_none() { self.keyboard = self.seat.get_keyboard(qh, &seat, None).ok(); }
        if c == Capability::Pointer && self.pointer.is_none() { self.pointer = self.seat.get_pointer(qh, &seat).ok(); }
    }
    fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, c: Capability) {
        if c == Capability::Keyboard { if let Some(k) = self.keyboard.take() { k.release(); } }
        if c == Capability::Pointer { if let Some(p) = self.pointer.take() { p.release(); } }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}
impl KeyboardHandler for App {
    fn enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: &wl_surface::WlSurface, _: u32, _: &[u32], _: &[Keysym]) {}
    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: &wl_surface::WlSurface, _: u32) {}
    fn press_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, e: KeyEvent) { self.key(&e); }
    fn repeat_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, e: KeyEvent) { self.key(&e); }
    fn release_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, _: KeyEvent) {}
    fn update_modifiers(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, _: Modifiers, _: RawModifiers, _: u32) {}
}
impl App {
    fn key(&mut self, e: &KeyEvent) {
        let Some(text) = slint_key(e) else { return };
        if let Some(s) = self.surfaces.iter().find(|s| s.kind == Kind::Menu) {
            s.win.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            s.win.dispatch_event(WindowEvent::KeyReleased { text });
        }
    }
}
impl PointerHandler for App {
    fn pointer_frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_pointer::WlPointer, events: &[PointerEvent]) {
        for e in events {
            let Some(s) = self.surfaces.iter().find(|s| s.layer.wl_surface() == &e.surface) else { continue };
            let fit = s.fit() as f64;
            let position = LogicalPosition::new((e.position.0 / fit) as f32, (e.position.1 / fit) as f32);
            let ev = match e.kind {
                PointerEventKind::Motion { .. } | PointerEventKind::Enter { .. } => WindowEvent::PointerMoved { position },
                PointerEventKind::Press { .. } => WindowEvent::PointerPressed { position, button: PointerEventButton::Left },
                PointerEventKind::Release { .. } => WindowEvent::PointerReleased { position, button: PointerEventButton::Left },
                PointerEventKind::Leave { .. } => WindowEvent::PointerExited,
                _ => continue,
            };
            s.win.dispatch_event(ev);
        }
    }
}
impl ShmHandler for App { fn shm_state(&mut self) -> &mut Shm { &mut self.shm } }
delegate_compositor!(App); delegate_output!(App); delegate_shm!(App); delegate_seat!(App); delegate_keyboard!(App); delegate_pointer!(App); delegate_layer!(App); delegate_registry!(App);
impl ProvidesRegistryState for App { fn registry(&mut self) -> &mut RegistryState { &mut self.registry } registry_handlers![OutputState, SeatState]; }

fn sound_file() -> Option<std::path::PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let path = dir.join(format!("shadowless-replaysaved-{}.wav", std::process::id()));
    std::fs::write(&path, Sound::Saved.wav()).ok()?;
    Some(path)
}

fn read_feed(
    stream: &mut Option<impl Read>,
    inbuf: &mut String,
    held: &mut std::collections::BTreeSet<String>,
    hud_dirty: &mut bool,
) {
    let mut b = [0u8; 4096];
    match stream.as_mut().unwrap().read(&mut b) {
        Ok(0) => {}
        Ok(n) => {
            inbuf.push_str(&String::from_utf8_lossy(&b[..n]));
            return;
        }
        Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted) => return,
        Err(_) => {}
    }
    *stream = None;
    inbuf.clear();
    held.clear();
    *hud_dirty = true;
}

/// Connects to Core's overlay feed. With `exit_with_core` (release launcher) an unreachable Core ends the overlay;
/// an evicted feed still reconnects because Core is alive and accepts.
fn connect_feed(sock: &std::path::Path, exit_with_core: bool) -> std::io::Result<Option<UnixStream>> {
    match UnixStream::connect(sock) {
        Ok(s) => { s.set_nonblocking(true).ok(); Ok(Some(s)) }
        Err(e) if exit_with_core => Err(e),
        Err(_) => Ok(None),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let sock = args.get(1).expect("usage: overlay-layer SOCKET").clone();
    let platform = SoftwarePlatform::default();
    slint::platform::set_platform(Box::new(platform.clone())).unwrap();
    let out_events: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(vec![]));

    let conn = Connection::connect_to_env().expect("wayland");
    let (globals, mut queue) = registry_queue_init(&conn).unwrap();
    let qh = queue.handle();
    let shm = Shm::bind(&globals, &qh).expect("wl_shm");
    let mut app = App {
        registry: RegistryState::new(&globals), seat: SeatState::new(&globals, &qh), output: OutputState::new(&globals, &qh),
        pool: SlotPool::new(64 * 1024, &shm).unwrap(), shm,
        compositor: CompositorState::bind(&globals, &qh).expect("compositor"),
        layer_shell: LayerShell::bind(&globals, &qh).expect("wlr-layer-shell not available (compositor lacks zwlr_layer_shell_v1)"),
        surfaces: vec![], platform, keyboard: None, pointer: None, out_events: out_events.clone(), exit: false,
        state: State::default(), icon: "violet".into(), buffer: 30, interactive: false,
        dialog: 0, dialog_ack: None, no_menu: args.iter().any(|a| a == "--no-menu"),
        gallery: Rc::new(VecModel::default()), gallery_total: 0, sound_path: sound_file(), menu_icon: String::new(), parked_menu: None, hud: None, held: Default::default(), hud_dirty: false,
    };
    queue.roundtrip(&mut app).unwrap();

    let exit_with_core = args.iter().any(|a| a == "--exit-with-core");
    let mut stream: Option<UnixStream> = None;
    let mut inbuf = String::new();
    let mut next_frame = Instant::now();
    let stats = std::env::var_os("OVERLAY_STATS").is_some();
    let (mut iters, mut frames, mut t_stat) = (0u32, 0u32, Instant::now());
    while !app.exit {
        iters += 1;
        if stats && t_stat.elapsed() >= Duration::from_secs(2) { eprintln!("STATS iters={iters} frames={frames} animating={}", app.surfaces.iter().any(|s| s.win.has_active_animations())); iters = 0; t_stat = Instant::now(); }
        if stream.is_none() {
            stream = match connect_feed(sock.as_ref(), exit_with_core) {
                Ok(s) => s,
                Err(e) => { eprintln!("overlay: Core is gone ({e}); exiting"); break; }
            };
            if stream.is_some() {
                out_events.borrow_mut().extend(["dialog-listener".into(), "{\"ev\":\"hello\"}".into()]);
            }
        }
        slint::platform::update_timers_and_animations();
        let deadline = app.state.tick(Instant::now());
        // a menu closed by the user is dropped right away (the fullscreen surface must not linger)
        if out_events.borrow().iter().any(|l| l.contains("overlay-closed")) { app.interactive = false; }
        app.sync(&qh);
        if let Some(serial) = app.dialog_ack.take() {
            // The picker can only start after Wayland processed all surface destruction requests.
            queue.roundtrip(&mut app).unwrap();
            out_events.borrow_mut().push(format!("dialog-ready {serial}"));
        }
        // at most one frame per 16 ms: our own commits wake us (buffer release), so unthrottled this spins
        let skipped = Instant::now() < next_frame;
        if !skipped { app.render(); next_frame = Instant::now() + Duration::from_millis(16); }
        frames = FRAMES.with(|f| f.get());
        queue.dispatch_pending(&mut app).unwrap();
        queue.flush().unwrap();
        if let Some(s) = stream.as_mut() { for l in out_events.borrow_mut().drain(..) { let _ = s.write_all(format!("{l}\n").as_bytes()); } }
        else { out_events.borrow_mut().retain(|l| l.contains("hello")); }

        let guard = queue.prepare_read();
        let mut fds = vec![libc::pollfd { fd: conn.backend().poll_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 }];
        if let Some(s) = stream.as_ref() { fds.push(libc::pollfd { fd: s.as_raw_fd(), events: libc::POLLIN, revents: 0 }); }
        let animating = app.surfaces.iter().any(|s| s.win.has_active_animations());
        let mut timeout: i32 = if animating { next_frame.saturating_duration_since(Instant::now()).as_millis() as i32 + 1 } else { -1 };
        let mut lower = |ms: i32| { timeout = if timeout < 0 { ms } else { timeout.min(ms) }; };
        if stream.is_none() { lower(500); }
        if skipped { lower(next_frame.saturating_duration_since(Instant::now()).as_millis() as i32 + 1); }
        if let Some(d) = slint::platform::duration_until_next_timer_update() { lower((d.as_millis().min(i32::MAX as u128) as i32).max(1)); }
        if let Some(d) = deadline { lower(d.saturating_duration_since(Instant::now()).as_millis().min(i32::MAX as u128) as i32 + 1); }
        unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout); }
        if let Some(g) = guard { if fds[0].revents & libc::POLLIN != 0 { g.read().ok(); } else { drop(g); } }
        queue.dispatch_pending(&mut app).unwrap();
        if fds.len() > 1 && fds[1].revents != 0 {
            read_feed(&mut stream, &mut inbuf, &mut app.held, &mut app.hud_dirty);
            while let Some(i) = inbuf.find('\n') { let line: String = inbuf.drain(..=i).collect(); app.ipc(line.trim()); }
        }
    }
    if let Some(p) = &app.sound_path { let _ = std::fs::remove_file(p); }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_with_core_ends_the_overlay_once_core_is_unreachable() {
        let dir = std::env::temp_dir().join(format!("overlay-feed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("core.sock.overlay");
        let _ = std::fs::remove_file(&sock);
        assert!(connect_feed(&sock, true).is_err(), "production: Core gone, so the overlay exits");
        assert!(matches!(connect_feed(&sock, false), Ok(None)), "dev: keep retrying for a restarted Core");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        assert!(matches!(connect_feed(&sock, true), Ok(Some(_))), "an evicted feed reconnects to a live Core");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn evicted_feed_clears_held_keys_before_same_layout_reconnect() {
        const CONFIG: &str = r#"{"ev":"config","hud":"qwerty","hkeys":"key.w|W|key|0|0|1|1;key.a|A|key|0|1|1|1","hw":100,"hh":200}"#;
        const REPLAY: &str = r#"{"ev":"replay","on":true}"#;
        let mut stream = Some(&b"{\"ev\":\"input\",\"id\":\"key.w\""[..]);
        let mut inbuf = String::new();
        let mut held = std::collections::BTreeSet::from(["key.w".to_owned()]);
        let mut hud_dirty = false;
        // The first feed already delivered its down. Eviction cuts off a frame
        // before Core can deliver the synthetic up.
        read_feed(&mut stream, &mut inbuf, &mut held, &mut hud_dirty);
        assert!(!inbuf.is_empty());
        assert!(held.contains("key.w"));
        read_feed(&mut stream, &mut inbuf, &mut held, &mut hud_dirty);
        assert!(stream.is_none());
        assert!(held.is_empty(), "the evicted feed cannot deliver the release");
        assert!(inbuf.is_empty());
        assert!(hud_dirty);

        let snapshot = format!("{CONFIG}\n{REPLAY}\n");
        stream = Some(snapshot.as_bytes());
        read_feed(&mut stream, &mut inbuf, &mut held, &mut hud_dirty);
        assert_eq!(inbuf, snapshot);
        assert_eq!(parse_hud(inbuf.lines().next().unwrap()).unwrap().layout, "qwerty");
        assert!(held.is_empty(), "the same layout and active replay start unlit");
        inbuf.clear();

        // Only the permitted device's snapshot is published after the reopen.
        stream = Some(&br#"{"ev":"input","id":"key.a","down":true}
"#[..]);
        read_feed(&mut stream, &mut inbuf, &mut held, &mut hud_dirty);
        let id = jstr(inbuf.trim(), "id").unwrap();
        assert_eq!(jbool(inbuf.trim(), "down"), Some(true));
        held.insert(id);
        assert_eq!(held, std::collections::BTreeSet::from(["key.a".to_owned()]));
    }

    #[test]
    fn the_menu_shrinks_only_when_its_design_size_does_not_fit() {
        assert_eq!(menu_fit(1920, 1080), 1.0);
        assert_eq!(menu_fit(2560, 1440), 1.0);
        assert!((menu_fit(1024, 576) - 0.864).abs() < 0.001, "{}", menu_fit(1024, 576));
        assert!((menu_fit(1280, 600) - 0.9).abs() < 0.001);
        // A shrunk menu lays out at size / k: the 1100 x 600 design then fits within the 94 % x 90 % margins.
        for (w, h) in [(800u32, 600u32), (1024, 576), (1366, 500)] {
            let k = menu_fit(w, h);
            assert!(w as f32 / k * 0.94 >= 1100.0 - 0.5 && h as f32 / k * 0.9 >= 600.0 - 0.5, "{w}x{h}");
        }
        assert_eq!(menu_fit(0, 0), 1.0, "unconfigured surface");
    }
}
