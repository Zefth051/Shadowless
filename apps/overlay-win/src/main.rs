//! Windows overlay skeleton. UNTESTED: never compiled for a Windows target. See apps/overlay-win/README.md.
//! Window: layered, topmost, tool window, no-activate, click-through. Paint: premultiplied BGRA via UpdateLayeredWindow.
//! TODO: named-pipe JSON-lines client (events: replay, recording, clip-saved, interactive, overlay-action, overlay-closed),
//!       Slint MinimalSoftwareWindow -> the BGRA buffer, interactive mode (drop TRANSPARENT|NOACTIVATE), per-monitor DPI.

#[cfg(not(windows))]
fn main() { eprintln!("overlay-win is the Windows overlay skeleton; on Linux use apps/overlay-layer."); }

#[cfg(windows)]
mod win {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    const W: i32 = 316; const H: i32 = 96; const TOPMOST_TIMER: usize = 1;
    fn wide(s: &str) -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() }

    unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        match m {
            WM_TIMER if w == TOPMOST_TIMER => { // re-assert above fullscreen windows (same policy as the WPF toast), never activate
                SetWindowPos(h, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW); 0 }
            WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
            WM_DESTROY => { PostQuitMessage(0); 0 }
            _ => DefWindowProcW(h, m, w, l),
        }
    }

    /// Push a premultiplied BGRA buffer (W x H) to the layered window.
    unsafe fn present(hwnd: HWND, bgra_premul: &[u32]) -> bool {
        let screen = GetDC(null_mut()); let mem = CreateCompatibleDC(screen);
        let mut bi: BITMAPINFO = std::mem::zeroed();
        bi.bmiHeader = BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: W, biHeight: -H, biPlanes: 1, biBitCount: 32, biCompression: BI_RGB, ..std::mem::zeroed() };
        let mut bits: *mut core::ffi::c_void = null_mut();
        let dib = CreateDIBSection(mem, &bi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        std::ptr::copy_nonoverlapping(bgra_premul.as_ptr(), bits as *mut u32, (W * H) as usize);
        let old = SelectObject(mem, dib);
        let (size, src, mut pos) = (SIZE { cx: W, cy: H }, POINT { x: 0, y: 0 }, POINT { x: 40, y: 40 });
        let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
        let ok = UpdateLayeredWindow(hwnd, screen, &mut pos, &size, mem, &src, 0, &blend, ULW_ALPHA) != 0;
        SelectObject(mem, old); DeleteObject(dib); DeleteDC(mem); ReleaseDC(null_mut(), screen);
        ok
    }

    /// Non-visual self-test (CI-safe): creates the window and reads back what Windows actually applied. Does NOT prove visibility over a fullscreen game.
    pub fn run(selftest: bool) -> i32 {
        unsafe {
            let inst = GetModuleHandleW(null()); let class = wide("ShadowlessOverlay");
            let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: inst, lpszClassName: class.as_ptr(), ..std::mem::zeroed() };
            RegisterClassW(&wc);
            let ex = WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT;
            let hwnd = CreateWindowExW(ex, class.as_ptr(), wide("Shadowless overlay").as_ptr(), WS_POPUP, 40, 40, W, H, null_mut(), null_mut(), inst, null());
            if hwnd.is_null() { eprintln!("{{\"selftest\":\"fail\",\"why\":\"CreateWindowExW failed\"}}"); return 1; }
            // placeholder pill: translucent dark rounded look is TODO (Slint software renderer output goes here)
            let px: Vec<u32> = (0..W * H).map(|_| 0xB0_10_12_16u32).collect();   // premultiplied: alpha 0xB0 with dark RGB
            let painted = present(hwnd, &px);
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            SetTimer(hwnd, TOPMOST_TIMER, 250, None);
            if selftest {
                let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
                let want = WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT;
                let mut r: windows_sys::Win32::Foundation::RECT = std::mem::zeroed(); GetWindowRect(hwnd, &mut r);
                let ok = painted && (ex & want) == want && IsWindowVisible(hwnd) != 0 && r.right - r.left == W && r.bottom - r.top == H;
                println!("{{\"selftest\":\"{}\",\"update_layered_window\":{},\"ex_style_ok\":{},\"visible_flag\":{},\"size\":[{},{}],\"note\":\"window-API readback only; not a visibility test\"}}",
                    if ok { "pass" } else { "fail" }, painted, (ex & want) == want, IsWindowVisible(hwnd) != 0, r.right - r.left, r.bottom - r.top);
                DestroyWindow(hwnd); return if ok { 0 } else { 1 };
            }
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 { TranslateMessage(&msg); DispatchMessageW(&msg); }
        }
        0
    }
}
#[cfg(windows)]
fn main() { std::process::exit(win::run(std::env::args().any(|a| a == "--selftest"))); }
