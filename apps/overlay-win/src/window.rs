use std::cell::Cell;
use std::io;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::rc::Rc;

use slint::platform::{
    software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor},
    WindowEvent,
};
use slint::{ComponentHandle, PhysicalSize};
use windows_sys::core::w;
use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Accessibility::{SetWinEventHook, HWINEVENTHOOK};
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::composition::{Composition, Layer};
use crate::state::{corner_axes, State, INDICATOR_SIZE, MARGIN};
use crate::view::{self, SoftwarePlatform};
use crate::{IndicatorView, ToastView};

pub(super) const STYLE: u32 =
    WS_EX_NOREDIRECTIONBITMAP | WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT;
const CLASS: windows_sys::core::PCWSTR = w!("ShadowlessOverlay");

thread_local! {
    pub(super) static DISPLAY_CHANGED: Cell<bool> = const { Cell::new(false) };
    /// The desktop compositor started again: what was drawn before is gone.
    pub(super) static COMPOSITOR_RESTARTED: Cell<bool> = const { Cell::new(false) };
    pub(super) static ORDER_CHANGED: Cell<bool> = const { Cell::new(false) };
}

/// A borderless game that comes to the front, or makes itself topmost, can cover the overlay until it is raised again.
unsafe extern "system" fn order_changed(_: HWINEVENTHOOK, event: u32, hwnd: HWND, _: i32, _: i32, _: u32, _: u32) {
    // Programs also report the order of their own controls: only the order of the windows on the desktop matters.
    if event == EVENT_SYSTEM_FOREGROUND || hwnd == GetDesktopWindow() {
        ORDER_CHANGED.with(|changed| changed.set(true));
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match message {
        WM_DISPLAYCHANGE | WM_DPICHANGED | WM_SETTINGCHANGE => {
            // Many settings have nothing to do with the displays: the main loop compares them first.
            DISPLAY_CHANGED.with(|changed| changed.set(true));
            0
        }
        WM_DWMCOMPOSITIONCHANGED => {
            COMPOSITOR_RESTARTED.with(|restarted| restarted.set(true));
            0
        }
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_NCHITTEST => HTTRANSPARENT as LRESULT,
        WM_CLOSE => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, message, w, l),
    }
}

pub(super) fn register() -> io::Result<()> {
    unsafe {
        let context = DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2;
        if SetProcessDpiAwarenessContext(context) == 0
            && AreDpiAwarenessContextsEqual(GetThreadDpiAwarenessContext(), context) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: GetModuleHandleW(null()),
            lpszClassName: CLASS,
            ..zeroed()
        };
        if RegisterClassW(&class) == 0 {
            return Err(io::Error::last_os_error());
        }
        // Delivered to this thread's message loop, for as long as the process lives.
        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        for event in [EVENT_SYSTEM_FOREGROUND, EVENT_OBJECT_REORDER] {
            if SetWinEventHook(event, event, null_mut(), Some(order_changed), 0, 0, flags).is_null() {
                eprintln!("overlay-win: no window events {event:#x}, other windows can cover the overlay");
            }
        }
    }
    Ok(())
}

pub(super) struct Monitor {
    bounds: RECT,
    pub surfaces: [Option<Surface>; 2],
}

/// Debug builds only: `SHADOWLESS_DEV_MONITOR=\\.\DISPLAYn` keeps every surface on that monitor.
fn excluded_by_dev_monitor(monitor: HMONITOR) -> bool {
    let Some(name) = std::env::var("SHADOWLESS_DEV_MONITOR").ok().filter(|name| cfg!(debug_assertions) && !name.is_empty()) else {
        return false;
    };
    let mut info: MONITORINFOEXW = unsafe { zeroed() };
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let known = unsafe { GetMonitorInfoW(monitor, (&mut info as *mut MONITORINFOEXW).cast()) } != 0;
    !known || String::from_utf16_lossy(&info.szDevice).trim_end_matches('\0') != name
}

/// Whether a window above `hwnd` hides part of it. Passive overlays like ours do not count.
fn covered(hwnd: HWND) -> bool {
    const PASSIVE: u32 = WS_EX_LAYERED | WS_EX_TRANSPARENT;
    let mut own: RECT = unsafe { zeroed() };
    if unsafe { GetWindowRect(hwnd, &mut own) } == 0 {
        return false;
    }
    // The order can change during the walk, so it has a limit.
    let above = std::iter::successors(Some(hwnd), |&window| Some(unsafe { GetWindow(window, GW_HWNDPREV) }));
    above.skip(1).take_while(|window| !window.is_null()).take(1000).any(|window| unsafe {
        let (mut rect, mut shared, mut cloaked): (RECT, RECT, u32) = (zeroed(), zeroed(), 0);
        IsWindowVisible(window) != 0
            && GetWindowLongW(window, GWL_EXSTYLE) as u32 & PASSIVE != PASSIVE
            && GetWindowRect(window, &mut rect) != 0
            && IntersectRect(&mut shared, &rect, &own) != 0
            && (DwmGetWindowAttribute(window, DWMWA_CLOAKED as u32, (&mut cloaked as *mut u32).cast(), 4) != 0 || cloaked == 0)
    })
}

impl Monitor {
    /// Whether the windows made for `self` are still right for `now`.
    pub fn matches(&self, now: &Self) -> bool {
        let edges = |r: &RECT| (r.left, r.top, r.right, r.bottom);
        edges(&self.bounds) == edges(&now.bounds)
            && self.surfaces.iter().flatten().all(|surface| unsafe { GetDpiForWindow(surface.hwnd) } as f32 == surface.dpi)
    }

    /// Puts the windows back on top, only if something covers them: each call makes the compositor assign the
    /// hardware planes again, and that blinks over a game.
    pub fn raise(&self) {
        for surface in self.surfaces.iter().flatten().filter(|surface| surface.shown) {
            if covered(surface.hwnd) {
                let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOREDRAW;
                unsafe { SetWindowPos(surface.hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags) };
            }
        }
    }

    pub fn enumerate() -> io::Result<Vec<Self>> {
        unsafe extern "system" fn collect(
            monitor: HMONITOR,
            _: HDC,
            rect: *mut RECT,
            data: LPARAM,
        ) -> BOOL {
            let monitors = &mut *(data as *mut Vec<Monitor>);
            if excluded_by_dev_monitor(monitor) {
                return 1;
            }
            let bounds = *rect;
            if bounds.left < bounds.right && bounds.top < bounds.bottom {
                monitors.push(Monitor {
                    bounds,
                    surfaces: [None, None],
                });
            }
            1
        }
        let mut monitors = Vec::new();
        // EnumDisplayMonitors calls collect synchronously with this vector and valid rectangles.
        if unsafe {
            EnumDisplayMonitors(
                null_mut(),
                null(),
                Some(collect),
                (&mut monitors as *mut Vec<Self>) as LPARAM,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(monitors)
    }

    pub fn sync(
        &mut self,
        platform: &SoftwarePlatform,
        composition: &Rc<Composition>,
        state: &State,
    ) -> Result<(), Box<dyn std::error::Error>> {
        for (i, indicator) in [true, false].into_iter().enumerate() {
            let slot = &mut self.surfaces[i];
            let (visible, corner, (w, h), margin_y) = if indicator {
                (
                    state.indicator_visible(),
                    &state.cfg.ipos,
                    (INDICATOR_SIZE, INDICATOR_SIZE),
                    MARGIN,
                )
            } else {
                (
                    !state.toasts.is_empty(),
                    &state.cfg.npos,
                    state.toast_size(),
                    state.toast_margin(),
                )
            };
            if !visible {
                *slot = None;
                continue;
            }
            if slot.is_none() {
                *slot = Some(Surface::new(platform, composition, self.bounds, indicator)?);
            }
            let surface = slot.as_mut().unwrap();
            match &surface.view {
                View::Indicator(view) => view::update_indicator(view, state),
                View::Toasts(view) => view::update_toasts(view, state),
            }
            surface.place(self.bounds, corner, w, h, margin_y);
        }
        Ok(())
    }
}

enum View {
    Indicator(IndicatorView),
    Toasts(ToastView),
}

pub(super) struct Surface {
    pub hwnd: HWND,
    view: View,
    win: Rc<MinimalSoftwareWindow>,
    dpi: f32,
    scale: f32,
    pub size: PhysicalSize,
    pos: POINT,
    moved: bool,
    pub shown: bool,
    rgba: Vec<PremultipliedRgbaColor>,
    bgra: Vec<u8>,
    layer: Layer,
}

impl Surface {
    fn new(
        platform: &SoftwarePlatform,
        composition: &Rc<Composition>,
        bounds: RECT,
        indicator: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let view = if indicator {
            let view = IndicatorView::new()?;
            view.set_still(true);
            view.show()?;
            View::Indicator(view)
        } else {
            let view = ToastView::new()?;
            view.show()?;
            View::Toasts(view)
        };
        let win = platform.take_window();
        // Create inside the target monitor so GetDpiForWindow uses its effective DPI.
        let hwnd = unsafe {
            CreateWindowExW(
                STYLE,
                CLASS,
                w!("Shadowless overlay"),
                WS_POPUP,
                bounds.left,
                bounds.top,
                1,
                1,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            )
        };
        if hwnd.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        // WS_EX_TRANSPARENT only lets clicks through to other programs on a layered window. The attributes make it visible.
        let layer = unsafe { SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA) };
        let layer = if layer == 0 { Err(io::Error::last_os_error().into()) } else { Layer::new(composition, hwnd) };
        let layer = layer.inspect_err(|_| unsafe {
            DestroyWindow(hwnd);
        })?;
        // Keeps the overlay out of the clips, and of every other screen capture. It needs Windows 10 2004.
        if unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) } == 0 {
            eprintln!("overlay-win: the overlay will be visible in captures: {}", io::Error::last_os_error());
        }
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        let dpi = if dpi == 0 { 96 } else { dpi } as f32;
        Ok(Self {
            hwnd,
            view,
            win,
            dpi,
            scale: 0.0,
            size: PhysicalSize::new(0, 0),
            pos: POINT {
                x: bounds.left,
                y: bounds.top,
            },
            moved: false,
            shown: false,
            rgba: Vec::new(),
            bgra: Vec::new(),
            layer,
        })
    }

    fn place(&mut self, bounds: RECT, corner: &str, w: u32, h: u32, margin_y: u32) {
        let (bottom, left) = corner_axes(corner);
        let dpi_scale = self.dpi / 96.0;
        let available_width = bounds.right - bounds.left;
        let available_height = bounds.bottom - bounds.top;
        let margin_x = ((MARGIN as f32 * dpi_scale).round() as i32).min(available_width / 4);
        let margin_y = ((margin_y as f32 * dpi_scale).round() as i32).min(available_height / 4);
        let scale = dpi_scale
            .min((available_width - 2 * margin_x) as f32 / w as f32)
            .min((available_height - 2 * margin_y) as f32 / h as f32);
        let px = |value: u32| (value as f32 * scale).round() as i32;
        let (w, h) = (px(w).max(1), px(h).max(1));
        let size = PhysicalSize::new(w as u32, h as u32);
        if self.scale != scale {
            self.win.dispatch_event(WindowEvent::ScaleFactorChanged {
                scale_factor: scale,
            });
            self.scale = scale;
        }
        if self.size != size {
            self.size = size;
            self.win.set_size(size);
            self.moved = true;
        }
        let x = if left {
            bounds.left + margin_x
        } else {
            bounds.right - margin_x - w
        };
        let y = if bottom {
            bounds.bottom - margin_y - h
        } else {
            bounds.top + margin_y
        };
        self.moved |= self.pos.x != x || self.pos.y != y;
        self.pos = POINT { x, y };
    }

    pub fn animate(&self) -> bool {
        self.win.has_active_animations()
    }

    pub fn render(&mut self) -> windows::core::Result<()> {
        let size = self.size;
        let width = size.width as usize;
        let clear = PremultipliedRgbaColor {
            red: 0,
            green: 0,
            blue: 0,
            alpha: 0,
        };
        let rgba = &mut self.rgba;
        rgba.resize(width * size.height as usize, clear);
        let drew = self.win.draw_if_needed(|renderer| {
            rgba.fill(clear);
            renderer.render(rgba, width);
        });
        if !drew && !self.moved {
            return Ok(());
        }
        if drew {
            // Both buffers already use premultiplied alpha. DirectComposition needs BGRA byte order.
            self.bgra.resize(rgba.len() * 4, 0);
            for (src, dst) in rgba.iter().zip(self.bgra.chunks_exact_mut(4)) {
                dst.copy_from_slice(&[src.blue, src.green, src.red, src.alpha]);
            }
            self.layer.draw(size.width, size.height, &self.bgra)?;
        }
        if self.moved || !self.shown {
            let POINT { x, y } = self.pos;
            let flags = SWP_NOACTIVATE | SWP_SHOWWINDOW;
            if unsafe { SetWindowPos(self.hwnd, HWND_TOPMOST, x, y, size.width as i32, size.height as i32, flags) } == 0 {
                return Err(io::Error::last_os_error().into());
            }
            self.shown = true;
        }
        self.moved = false;
        Ok(())
    }

    pub fn has_pixels(&self) -> bool {
        self.rgba.iter().any(|pixel| pixel.alpha != 0)
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // Slint keeps a strong reference to a shown component until it is hidden.
        let _ = match &self.view {
            View::Indicator(view) => view.hide(),
            View::Toasts(view) => view.hide(),
        };
        unsafe {
            DestroyWindow(self.hwnd);
        }
    }
}
