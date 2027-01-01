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
use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::state::{corner_axes, State, INDICATOR_SIZE, MARGIN};
use crate::view::{self, SoftwarePlatform};
use crate::{IndicatorView, ToastView};

pub(super) const STYLE: u32 =
    WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT;
const CLASS: windows_sys::core::PCWSTR = w!("ShadowlessOverlay");

thread_local! {
    pub(super) static DISPLAY_CHANGED: Cell<bool> = const { Cell::new(false) };
}

unsafe extern "system" fn wndproc(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match message {
        WM_DISPLAYCHANGE | WM_DPICHANGED | WM_SETTINGCHANGE => {
            // Recompute the monitor bounds, anchored positions and raster scale together.
            DISPLAY_CHANGED.with(|changed| changed.set(true));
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

impl Monitor {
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
                *slot = Some(Surface::new(platform, self.bounds, indicator)?);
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
    dib: Option<Dib>,
}

impl Surface {
    fn new(
        platform: &SoftwarePlatform,
        bounds: RECT,
        indicator: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let view = if indicator {
            let view = IndicatorView::new()?;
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
            dib: None,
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
            self.dib = None;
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

    pub fn raise(&self) {
        if self.shown {
            unsafe {
                SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
    }

    pub fn render(&mut self) -> io::Result<()> {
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
        let new_dib = self.dib.is_none();
        if new_dib {
            self.dib = Some(Dib::new(size)?);
        }
        let dib = self.dib.as_mut().unwrap();
        if drew || new_dib {
            // Both buffers already use premultiplied alpha. Win32 needs BGRA byte order.
            let bgra = unsafe { std::slice::from_raw_parts_mut(dib.bits, rgba.len() * 4) };
            for (src, dst) in rgba.iter().zip(bgra.chunks_exact_mut(4)) {
                dst.copy_from_slice(&[src.blue, src.green, src.red, src.alpha]);
            }
        }
        let size = SIZE {
            cx: size.width as i32,
            cy: size.height as i32,
        };
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        unsafe {
            if UpdateLayeredWindow(
                self.hwnd,
                null_mut(),
                &self.pos,
                &size,
                dib.dc,
                &src,
                0,
                &blend,
                ULW_ALPHA,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            if !self.shown {
                if SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                ) == 0
                {
                    return Err(io::Error::last_os_error());
                }
                self.shown = true;
            }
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

struct Dib {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: *mut u8,
}

impl Dib {
    fn new(size: PhysicalSize) -> io::Result<Self> {
        unsafe {
            let mut dib = Self {
                dc: CreateCompatibleDC(null_mut()),
                bitmap: null_mut(),
                previous: null_mut(),
                bits: null_mut(),
            };
            if dib.dc.is_null() {
                return Err(io::Error::last_os_error());
            }
            let mut info: BITMAPINFO = zeroed();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size.width as i32,
                biHeight: -(size.height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..zeroed()
            };
            let mut bits = null_mut();
            dib.bitmap = CreateDIBSection(dib.dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if dib.bitmap.is_null() || bits.is_null() {
                return Err(io::Error::last_os_error());
            }
            dib.bits = bits.cast();
            dib.previous = SelectObject(dib.dc, dib.bitmap);
            if dib.previous.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(dib)
        }
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            if !self.previous.is_null() {
                SelectObject(self.dc, self.previous);
            }
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap);
            }
            if !self.dc.is_null() {
                DeleteDC(self.dc);
            }
        }
    }
}
