//! Window contents through DirectComposition. The windows have no redirection bitmap, so the desktop compositor can
//! keep the game in a hardware plane of its own, on the GPUs that support it.

use std::ffi::c_void;
use std::rc::Rc;

use windows::core::{Interface, Result};
use windows::Win32::Foundation::{HMODULE, HWND, POINT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;

pub(super) struct Composition {
    d3d: ID3D11Device,
    context: ID3D11DeviceContext,
    device: IDCompositionDevice,
}

impl Composition {
    pub fn new() -> Result<Rc<Self>> {
        let create = |driver| -> Result<Self> {
            let (mut d3d, mut context) = (None, None);
            unsafe {
                D3D11CreateDevice(
                    None,
                    driver,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut d3d),
                    None,
                    Some(&mut context),
                )?;
                let d3d: ID3D11Device = d3d.unwrap();
                let device = DCompositionCreateDevice(&d3d.cast::<IDXGIDevice>()?)?;
                Ok(Self { d3d, context: context.unwrap(), device })
            }
        };
        // In software: these pictures are tiny, a game cannot delay them, and the driver of the GPU would take 50 MB here.
        create(D3D_DRIVER_TYPE_WARP).or_else(|_| create(D3D_DRIVER_TYPE_HARDWARE)).map(Rc::new)
    }

    /// The driver was reset or updated: everything drawn with this device is gone.
    pub fn lost(&self) -> bool {
        unsafe { self.d3d.GetDeviceRemovedReason() }.is_err()
    }
}

/// The picture of one window.
pub(super) struct Layer {
    composition: Rc<Composition>,
    // Owns the connection between the window and the visual.
    _target: IDCompositionTarget,
    visual: IDCompositionVisual,
    surface: Option<(IDCompositionSurface, u32, u32)>,
}

impl Layer {
    pub fn new(composition: &Rc<Composition>, hwnd: *mut c_void) -> Result<Self> {
        unsafe {
            let target = composition.device.CreateTargetForHwnd(HWND(hwnd), true)?;
            let visual = composition.device.CreateVisual()?;
            target.SetRoot(&visual)?;
            Ok(Self { composition: composition.clone(), _target: target, visual, surface: None })
        }
    }

    /// Shows `bgra`, premultiplied and `width * height` pixels long.
    pub fn draw(&mut self, width: u32, height: u32, bgra: &[u8]) -> Result<()> {
        assert_eq!(bgra.len(), width as usize * height as usize * 4);
        let Composition { context, device, .. } = &*self.composition;
        unsafe {
            if !matches!(&self.surface, Some((_, w, h)) if (*w, *h) == (width, height)) {
                let surface = device.CreateSurface(width, height, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_ALPHA_MODE_PREMULTIPLIED)?;
                self.visual.SetContent(&surface)?;
                self.surface = Some((surface, width, height));
            }
            let (surface, ..) = self.surface.as_ref().unwrap();
            // The texture is shared with other surfaces: this one starts at `at`.
            let mut at = POINT::default();
            let texture: ID3D11Texture2D = surface.BeginDraw(None, &mut at)?;
            let (left, top) = (at.x as u32, at.y as u32);
            let area = D3D11_BOX { left, top, front: 0, right: left + width, bottom: top + height, back: 1 };
            context.UpdateSubresource(&texture, 0, Some(&area), bgra.as_ptr().cast(), width * 4, 0);
            surface.EndDraw()?;
            device.Commit()
        }
    }
}
