//! Zero-copy screen capture for Windows 10 & 11.
//!
//! - DXGI Desktop Duplication (first choice of `Auto`): runs on the GPU that drives the display, with GPU
//!   HLSL cursor compositing. Never shows a yellow border.
//! - Windows Graphics Capture (WGC, fallback of `Auto`): asks Windows for borderless access. Without it,
//!   or before build 20348, capture works but Windows draws its yellow border.
//!
//! DXGI cursor shader & WGC borderless patterns adapted from `kleo6647/Crust` (MIT).

use crate::{CaptureMethod, SECOND};
use std::ffi::CStr;
use std::time::{Duration, Instant};
use windows::core::{factory, s, Error, Interface, Result, PCSTR};
use windows::Foundation::TimeSpan;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureAccess, GraphicsCaptureAccessKind,
    GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Security::Authorization::AppCapabilityAccess::AppCapabilityAccessStatus;
use windows::Win32::Foundation::{E_ACCESSDENIED, E_NOTIMPL, E_POINTER, HMODULE, POINT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIOutput1, IDXGIOutput5,
    IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, OpenInputDesktop, SetThreadDesktop, DESKTOP_ACCESS_FLAGS,
    DESKTOP_CONTROL_FLAGS,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

pub enum NextFrame {
    New,
    Same,
    /// The display mode changed or access was lost: the source must be reopened.
    Changed,
}

/// Picks the DXGI adapter that owns `monitor` (essential on dual-GPU laptops such as AMD + NVIDIA),
/// falling back to the default hardware adapter if none matches.
pub fn create_d3d11_device_for_monitor(
    monitor: HMONITOR,
) -> Result<(ID3D11Device, ID3D11DeviceContext, String)> {
    unsafe {
        let mut matched_adapter: Option<IDXGIAdapter1> = None;
        let mut adapter_name = String::from("Hardware GPU");

        if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
            let mut idx = 0u32;
            while let Ok(adapter) = factory.EnumAdapters1(idx) {
                let mut oidx = 0u32;
                while let Ok(output) = adapter.EnumOutputs(oidx) {
                    if let Ok(desc) = output.GetDesc() {
                        if desc.Monitor == monitor {
                            if let Ok(adesc) = adapter.GetDesc1() {
                                let len = adesc
                                    .Description
                                    .iter()
                                    .position(|&c| c == 0)
                                    .unwrap_or(adesc.Description.len());
                                adapter_name = String::from_utf16_lossy(&adesc.Description[..len]);
                            }
                            matched_adapter = Some(adapter);
                            break;
                        }
                    }
                    oidx += 1;
                }
                if matched_adapter.is_some() {
                    break;
                }
                idx += 1;
            }
        }

        let (mut device, mut context) = (None, None);
        let flags = D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS
            | D3D11_CREATE_DEVICE_BGRA_SUPPORT
            | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;

        let driver_type = if matched_adapter.is_some() {
            D3D_DRIVER_TYPE_UNKNOWN
        } else {
            D3D_DRIVER_TYPE_HARDWARE
        };

        let adapter_ref = matched_adapter.as_ref().map(|a| a.cast().unwrap());
        D3D11CreateDevice(
            adapter_ref.as_ref(),
            driver_type,
            HMODULE::default(),
            flags,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;

        let device = device.unwrap();
        let context = context.unwrap();
        let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
        Ok((device, context, adapter_name))
    }
}

pub enum CaptureSource {
    Wgc(WgcCapture),
    Dxgi(DxgiCapture),
}

/// How long a start may wait for Windows (or the user) to answer the borderless request.
const BORDERLESS_TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) fn describe(e: &Error) -> String {
    format!("{:#010x} {}", e.code().0 as u32, e.message())
}

/// `Auto`: DXGI never shows a border, so WGC is only tried when DXGI cannot start.
fn open_auto<S>(
    dxgi: impl FnOnce() -> Result<S>,
    wgc: impl FnOnce() -> Result<S>,
    log: &dyn Fn(String),
) -> Result<S> {
    let dxgi_error = match dxgi() {
        Ok(source) => return Ok(source),
        Err(e) => describe(&e),
    };
    log(format!("auto: dxgi failed, falling back to wgc: {dxgi_error}"));
    wgc().map_err(|e| {
        Error::new(e.code(), format!("wgc failed: {}; dxgi failed: {dxgi_error}", describe(&e)))
    })
}

/// Asks Windows for borderless capture. Fails on builds without the API, on denial and on timeout.
fn request_borderless_access() -> std::result::Result<(), String> {
    let request = || -> Result<Option<AppCapabilityAccessStatus>> {
        let operation = GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless)?;
        let deadline = Instant::now() + BORDERLESS_TIMEOUT;
        // 0 = `AsyncStatus::Started`.
        while operation.Status()?.0 == 0 {
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        operation.GetResults().map(Some)
    };
    match request() {
        Ok(Some(AppCapabilityAccessStatus::Allowed)) => Ok(()),
        Ok(Some(AppCapabilityAccessStatus::DeniedBySystem)) => Err("access denied by system".into()),
        Ok(Some(AppCapabilityAccessStatus::DeniedByUser)) => Err("access denied by user".into()),
        Ok(Some(status)) => Err(format!("access not granted (status {})", status.0)),
        Ok(None) => Err("access request timed out".into()),
        Err(e) => Err(format!("access request failed: {}", describe(&e))),
    }
}

/// Without consent `SetIsBorderRequired(false)` succeeds and is ignored, so its result alone proves nothing.
fn check_borderless(
    access: std::result::Result<(), String>,
    set: Result<()>,
    required: Result<bool>,
) -> std::result::Result<(), String> {
    access?;
    set.map_err(|e| format!("SetIsBorderRequired failed: {}", describe(&e)))?;
    match required {
        Ok(false) => Ok(()),
        Ok(true) => Err("IsBorderRequired is still true".into()),
        Err(e) => Err(format!("IsBorderRequired failed: {}", describe(&e))),
    }
}

impl CaptureSource {
    pub fn open(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        monitor: HMONITOR,
        fps: u32,
        cursor: bool,
        method: CaptureMethod,
        log: &dyn Fn(String),
    ) -> Result<Self> {
        Self::open_with(device, context, monitor, fps, cursor, method, 3, log)
    }

    /// `dxgi_attempts`: 1 when the caller has its own retry loop and must not block.
    #[allow(clippy::too_many_arguments)]
    pub fn open_with(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        monitor: HMONITOR,
        fps: u32,
        cursor: bool,
        method: CaptureMethod,
        dxgi_attempts: u32,
        log: &dyn Fn(String),
    ) -> Result<Self> {
        let dxgi = || DxgiCapture::new(device, context, monitor, cursor, dxgi_attempts).map(Self::Dxgi);
        let wgc = || {
            let wgc = WgcCapture::new(device, monitor, fps, cursor, log)?;
            wgc.start()?;
            Ok(Self::Wgc(wgc))
        };
        match method {
            CaptureMethod::Dxgi => dxgi(),
            CaptureMethod::Wgc => wgc(),
            CaptureMethod::Auto => open_auto(dxgi, wgc, log),
        }
    }

    pub fn backend_name(&self) -> &'static str {
        match self {
            Self::Wgc(w) if w.borderless => "wgc-borderless",
            Self::Wgc(_) => "wgc-bordered",
            Self::Dxgi(_) => "dxgi",
        }
    }

    pub fn method(&self) -> CaptureMethod {
        match self {
            Self::Wgc(_) => CaptureMethod::Wgc,
            Self::Dxgi(_) => CaptureMethod::Dxgi,
        }
    }

    pub fn size(&self) -> (u32, u32) {
        match self {
            Self::Wgc(w) => (w.size.Width as u32, w.size.Height as u32),
            Self::Dxgi(d) => (d.width, d.height),
        }
    }

    pub fn next(&mut self) -> Result<(NextFrame, Option<ID3D11Texture2D>)> {
        match self {
            Self::Wgc(w) => w.next(),
            Self::Dxgi(d) => {
                let status = d.next()?;
                let tex = matches!(status, NextFrame::New).then(|| d.picture.clone());
                Ok((status, tex))
            }
        }
    }
}

pub struct WgcCapture {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    size: SizeInt32,
    pub borderless: bool,
    last_frame: Option<Direct3D11CaptureFrame>,
}

impl WgcCapture {
    fn new(
        device: &ID3D11Device,
        monitor: HMONITOR,
        fps: u32,
        cursor: bool,
        log: &dyn Fn(String),
    ) -> Result<Self> {
        unsafe {
            let item: GraphicsCaptureItem =
                factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?.CreateForMonitor(monitor)?;
            let size = item.Size()?;
            let winrt: IDirect3DDevice =
                CreateDirect3D11DeviceFromDXGIDevice(&device.cast::<IDXGIDevice>()?)?.cast()?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &winrt,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                size,
            )?;
            let session = pool.CreateCaptureSession(&item)?;
            let access = request_borderless_access();
            let set = session.SetIsBorderRequired(false);
            let borderless = match check_borderless(access, set, session.IsBorderRequired()) {
                Ok(()) => {
                    log("wgc: borderless access allowed, IsBorderRequired=false".into());
                    true
                }
                Err(reason) => {
                    log(format!("wgc: capturing with the yellow border: {reason}"));
                    false
                }
            };
            let _ = session.SetMinUpdateInterval(TimeSpan {
                Duration: SECOND / fps.max(1) as i64 / 2,
            });
            let _ = session.SetIsCursorCaptureEnabled(cursor);
            Ok(Self {
                pool,
                session,
                size,
                borderless,
                last_frame: None,
            })
        }
    }

    fn start(&self) -> Result<()> {
        self.session.StartCapture()
    }

    fn next(&mut self) -> Result<(NextFrame, Option<ID3D11Texture2D>)> {
        let mut status = NextFrame::Same;
        let mut latest_tex = None;
        for _ in 0..3 {
            let frame = match self.pool.TryGetNextFrame() {
                Ok(frame) => frame,
                // "No frame yet" arrives as an error with a success code.
                Err(e) if e.code().is_ok() => break,
                Err(e) => return Err(e),
            };
            if frame.ContentSize()? != self.size {
                return Ok((NextFrame::Changed, None));
            }
            let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
            let tex: ID3D11Texture2D = unsafe { access.GetInterface()? };
            latest_tex = Some(tex);
            if let Some(old) = self.last_frame.replace(frame) {
                let _ = old.Close();
            }
            status = NextFrame::New;
        }
        Ok((status, latest_tex))
    }
}

impl Drop for WgcCapture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

const CURSOR_HLSL: &str = "
Texture2D shape : register(t0);
struct Corner { float4 at : SV_Position; float2 part : PART; };

Corner corner(uint n : SV_VertexID) {
    float2 part = float2(n == 1 ? 2 : 0, n == 2 ? 2 : 0);
    Corner c = { float4(part.x * 2 - 1, 1 - part.y * 2, 0, 1), part };
    return c;
}

float4 pixel(Corner c) : SV_Target {
    float2 size;
    shape.GetDimensions(size.x, size.y);
    return shape.Load(int3(c.part * size, 0));
}";

fn compile_hlsl(source: &str, entry: PCSTR, target: PCSTR) -> Result<Vec<u8>> {
    let mut code = None;
    let mut errors = None;
    let hr = unsafe {
        D3DCompile(
            source.as_ptr() as _,
            source.len(),
            None,
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(e) = hr {
        if let Some(blob) = errors {
            let msg = unsafe { CStr::from_ptr(blob.GetBufferPointer() as _) }.to_string_lossy();
            return Err(Error::new(e.code(), msg.into_owned()));
        }
        return Err(e);
    }
    let blob = code.unwrap();
    Ok(unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize()).to_vec()
    })
}

pub struct DxgiCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    delivered: bool,
    pub width: u32,
    pub height: u32,
    pub picture: ID3D11Texture2D,
    target: ID3D11RenderTargetView,
    cursor: CursorOverlay,
    with_cursor: bool,
}

/// Attaches the calling thread to the active input desktop so DXGI Desktop Duplication
/// succeeds even when launched from a different desktop context. Non-fatal if it fails
/// (for example when the thread already owns a window or hook).
fn attach_input_desktop() {
    unsafe {
        // DESKTOP_READOBJECTS (0x0001) | DESKTOP_SWITCHDESKTOP (0x0100)
        if let Ok(hdesk) =
            OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(0x0101))
        {
            let _ = SetThreadDesktop(hdesk);
            let _ = CloseDesktop(hdesk);
        }
    }
}

/// Prefers `IDXGIOutput5::DuplicateOutput1` (explicit BGRA8 format list) and falls back to
/// `IDXGIOutput1::DuplicateOutput`.
fn duplicate_output(output: &IDXGIOutput1, device: &ID3D11Device) -> Result<IDXGIOutputDuplication> {
    unsafe {
        if let Ok(output5) = output.cast::<IDXGIOutput5>() {
            let formats = [DXGI_FORMAT_B8G8R8A8_UNORM];
            if let Ok(dup) = output5.DuplicateOutput1(device, 0, &formats) {
                return Ok(dup);
            }
        }
        output.DuplicateOutput(device)
    }
}

impl DxgiCapture {
    fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        monitor: HMONITOR,
        with_cursor: bool,
        attempts: u32,
    ) -> Result<Self> {
        unsafe {
            let adapter = device.cast::<IDXGIDevice>()?.GetAdapter()?;
            let adapter_name = adapter
                .GetDesc()
                .map(|d| {
                    let len = d.Description.iter().position(|&c| c == 0).unwrap_or(d.Description.len());
                    String::from_utf16_lossy(&d.Description[..len])
                })
                .unwrap_or_else(|_| "unknown-adapter".into());
            let mut idx = 0u32;
            let (output, output_name) = loop {
                let out = adapter.EnumOutputs(idx)?;
                let desc = out.GetDesc()?;
                if desc.Monitor == monitor {
                    let len = desc
                        .DeviceName
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(desc.DeviceName.len());
                    let name = String::from_utf16_lossy(&desc.DeviceName[..len]);
                    break (out.cast::<IDXGIOutput1>()?, name);
                }
                idx += 1;
            };

            let mut last_err = None;
            let mut dup = None;
            for attempt in 0..attempts {
                attach_input_desktop();
                match duplicate_output(&output, device) {
                    Ok(d) => {
                        dup = Some(d);
                        break;
                    }
                    Err(e) if e.code() == E_ACCESSDENIED || e.code() == DXGI_ERROR_ACCESS_LOST => {
                        // A caller that retries on its own also logs on its own.
                        if attempts > 1 {
                            eprintln!(
                                "dxgi: DuplicateOutput attempt {}/{attempts} failed on '{}' ({}): {e}",
                                attempt + 1,
                                adapter_name,
                                output_name
                            );
                        }
                        last_err = Some(e);
                        if attempt + 1 < attempts {
                            std::thread::sleep(std::time::Duration::from_millis(150));
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
            let Some(dup) = dup else {
                let e = last_err.unwrap();
                let hint = if e.code() == E_ACCESSDENIED {
                    " (E_ACCESSDENIED: secure desktop/UAC, lock screen, or duplicator limit reached)"
                } else {
                    " (DXGI_ERROR_ACCESS_LOST)"
                };
                return Err(Error::new(
                    e.code(),
                    format!("DuplicateOutput failed on '{adapter_name}' ({output_name}): {e}{hint}"),
                ));
            };
            let desc = dup.GetDesc();
            if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY
                && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED
            {
                return Err(E_NOTIMPL.into());
            }
            let (width, height) = (desc.ModeDesc.Width, desc.ModeDesc.Height);
            let picture = create_bgra_texture(device, width, height, D3D11_BIND_RENDER_TARGET, None)?;
            let mut target = None;
            device.CreateRenderTargetView(&picture, None, Some(&mut target))?;
            Ok(Self {
                device: device.clone(),
                context: context.clone(),
                duplication: dup,
                delivered: false,
                width,
                height,
                picture,
                target: target.unwrap(),
                cursor: CursorOverlay::new(device)?,
                with_cursor,
            })
        }
    }

    fn next(&mut self) -> Result<NextFrame> {
        unsafe {
            let dup = self.duplication.clone();
            let (mut info, mut resource) = (DXGI_OUTDUPL_FRAME_INFO::default(), None);
            match dup.AcquireNextFrame(0, &mut info, &mut resource) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(NextFrame::Same),
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => return Ok(NextFrame::Changed),
                Err(e) => return Err(e),
            }
            let result = self.copy_frame(&dup, &info, resource);
            let _ = dup.ReleaseFrame();
            result
        }
    }

    fn copy_frame(
        &mut self,
        dup: &IDXGIOutputDuplication,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        resource: Option<IDXGIResource>,
    ) -> Result<NextFrame> {
        unsafe {
            if info.LastMouseUpdateTime != 0 {
                self.cursor.visible = info.PointerPosition.Visible.as_bool();
                self.cursor.at = info.PointerPosition.Position;
            }
            if info.PointerShapeBufferSize > 0 {
                self.cursor
                    .load(&self.device, dup, info.PointerShapeBufferSize)?;
            }
            let frame_tex: ID3D11Texture2D =
                resource.ok_or_else(|| Error::from(E_POINTER))?.cast()?;
            self.context.CopyResource(&self.picture, &frame_tex);
            if self.with_cursor && self.cursor.visible {
                self.cursor.draw(&self.context, &self.target);
            }
            // The first image counts even on a still desktop: recovery waits for it.
            let first = !std::mem::replace(&mut self.delivered, true);
            Ok(
                if first || info.LastPresentTime != 0 || info.LastMouseUpdateTime != 0 {
                    NextFrame::New
                } else {
                    NextFrame::Same
                },
            )
        }
    }
}

fn create_bgra_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    bind: D3D11_BIND_FLAG,
    pixels: Option<&[u32]>,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BindFlags: bind.0 as u32,
        ..Default::default()
    };
    let init = pixels.map(|p| D3D11_SUBRESOURCE_DATA {
        pSysMem: p.as_ptr() as _,
        SysMemPitch: width * 4,
        ..Default::default()
    });
    let mut tex = None;
    unsafe { device.CreateTexture2D(&desc, init.as_ref().map(|d| d as _), Some(&mut tex))? };
    Ok(tex.unwrap())
}

struct CursorOverlay {
    visible: bool,
    at: POINT,
    size: (u32, u32),
    shapes: [Option<ID3D11ShaderResourceView>; 2],
    blends: [ID3D11BlendState; 2],
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
}

impl CursorOverlay {
    fn new(device: &ID3D11Device) -> Result<Self> {
        let make_blend = |src, dst| -> Result<ID3D11BlendState> {
            let mut desc = D3D11_BLEND_DESC::default();
            desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: src,
                DestBlend: dst,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ZERO,
                DestBlendAlpha: D3D11_BLEND_ONE,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let mut state = None;
            unsafe { device.CreateBlendState(&desc, Some(&mut state))? };
            Ok(state.unwrap())
        };
        let (mut vs, mut ps) = (None, None);
        let vs_bin = compile_hlsl(CURSOR_HLSL, s!("corner"), s!("vs_4_0"))?;
        let ps_bin = compile_hlsl(CURSOR_HLSL, s!("pixel"), s!("ps_4_0"))?;
        unsafe {
            device.CreateVertexShader(&vs_bin, None, Some(&mut vs))?;
            device.CreatePixelShader(&ps_bin, None, Some(&mut ps))?;
        }
        Ok(Self {
            visible: false,
            at: POINT::default(),
            size: (0, 0),
            shapes: [None, None],
            blends: [
                make_blend(D3D11_BLEND_SRC_ALPHA, D3D11_BLEND_INV_SRC_ALPHA)?,
                make_blend(D3D11_BLEND_INV_DEST_COLOR, D3D11_BLEND_INV_SRC_COLOR)?,
            ],
            vs: vs.unwrap(),
            ps: ps.unwrap(),
        })
    }

    fn load(
        &mut self,
        device: &ID3D11Device,
        dup: &IDXGIOutputDuplication,
        buf_size: u32,
    ) -> Result<()> {
        let mut data = vec![0u8; buf_size as usize];
        let (mut needed, mut info) = (0u32, DXGI_OUTDUPL_POINTER_SHAPE_INFO::default());
        unsafe { dup.GetFramePointerShape(buf_size, data.as_mut_ptr() as _, &mut needed, &mut info)? };
        let (h, layers) = decode_cursor_layers(&info, &data);
        self.size = (info.Width, h);
        self.shapes = [None, None];
        for (slot, pixels) in self.shapes.iter_mut().zip(layers) {
            if pixels.iter().any(|&p| p != 0) {
                let tex =
                    create_bgra_texture(device, info.Width, h, D3D11_BIND_SHADER_RESOURCE, Some(&pixels))?;
                unsafe { device.CreateShaderResourceView(&tex, None, Some(slot))? };
            }
        }
        Ok(())
    }

    fn draw(&self, ctx: &ID3D11DeviceContext, target: &ID3D11RenderTargetView) {
        let vp = D3D11_VIEWPORT {
            TopLeftX: self.at.x as f32,
            TopLeftY: self.at.y as f32,
            Width: self.size.0 as f32,
            Height: self.size.1 as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        unsafe {
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShader(&self.ps, None);
            ctx.RSSetViewports(Some(&[vp]));
            ctx.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
            for (shape, blend) in self.shapes.iter().zip(&self.blends) {
                if shape.is_some() {
                    ctx.PSSetShaderResources(0, Some(&[shape.clone()]));
                    ctx.OMSetBlendState(blend, None, u32::MAX);
                    ctx.Draw(3, 0);
                }
            }
            ctx.OMSetBlendState(None, None, u32::MAX);
            ctx.OMSetRenderTargets(None, None);
            ctx.PSSetShaderResources(0, Some(&[None]));
        }
    }
}

fn decode_cursor_layers(info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO, data: &[u8]) -> (u32, [Vec<u32>; 2]) {
    let (w, pitch) = (info.Width as usize, info.Pitch as usize);
    let mono = info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32;
    let h = if mono { info.Height / 2 } else { info.Height } as usize;
    let (mut cover, mut invert) = (vec![0u32; w * h], vec![0u32; w * h]);
    for y in 0..h {
        for x in 0..w {
            let idx = y * w + x;
            if mono {
                let bit = |row: usize| {
                    data.get(row * pitch + x / 8)
                        .is_some_and(|b| b & (0x80 >> (x % 8)) != 0)
                };
                match (bit(y), bit(y + h)) {
                    (false, white) => cover[idx] = if white { 0xFFFFFFFF } else { 0xFF000000 },
                    (true, true) => invert[idx] = 0xFFFFFFFF,
                    (true, false) => {}
                }
                continue;
            }
            let at = y * pitch + x * 4;
            let px = data
                .get(at..at + 4)
                .map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()));
            if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 {
                cover[idx] = px;
            } else if px >> 24 == 0 {
                cover[idx] = px | 0xFF000000;
            } else {
                invert[idx] = px & 0xFFFFFF;
            }
        }
    }
    (h as u32, [cover, invert])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use windows::Win32::Graphics::Dxgi::DXGI_ERROR_UNSUPPORTED;

    #[test]
    fn auto_uses_dxgi_and_never_opens_wgc_when_it_works() {
        let log = RefCell::new(Vec::new());
        let got = open_auto(|| Ok("dxgi"), || panic!("wgc must not be opened"), &|m| log.borrow_mut().push(m));
        assert_eq!(got.unwrap(), "dxgi");
        assert!(log.borrow().is_empty());
    }

    #[test]
    fn auto_logs_the_dxgi_error_and_falls_back_to_wgc() {
        let log = RefCell::new(Vec::new());
        let got = open_auto(
            || Err(DXGI_ERROR_UNSUPPORTED.into()),
            || Ok("wgc"),
            &|m| log.borrow_mut().push(m),
        );
        assert_eq!(got.unwrap(), "wgc");
        assert_eq!(log.borrow().len(), 1);
        assert!(log.borrow()[0].contains("0x887a0004"), "{:?}", log.borrow());
    }

    #[test]
    fn auto_reports_both_errors_when_nothing_works() {
        let got: Result<()> =
            open_auto(|| Err(DXGI_ERROR_UNSUPPORTED.into()), || Err(E_ACCESSDENIED.into()), &|_| {});
        let text = got.unwrap_err().message();
        assert!(text.contains("0x887a0004") && text.contains("0x80070005"), "{text}");
    }

    #[test]
    fn borderless_needs_consent_and_a_false_readback() {
        assert_eq!(check_borderless(Ok(()), Ok(()), Ok(false)), Ok(()));
        // Windows accepts the setter and ignores it.
        assert!(check_borderless(Ok(()), Ok(()), Ok(true)).unwrap_err().contains("still true"));
        assert_eq!(check_borderless(Err("denied".into()), Ok(()), Ok(false)), Err("denied".into()));
        assert!(check_borderless(Ok(()), Err(E_NOTIMPL.into()), Ok(false)).unwrap_err().contains("0x80004001"));
        assert!(check_borderless(Ok(()), Ok(()), Err(E_NOTIMPL.into())).is_err());
    }
}
