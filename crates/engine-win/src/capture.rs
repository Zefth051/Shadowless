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
use windows::core::{factory, s, w, Error, Interface, Result, PCSTR, PCWSTR};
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
    CreateDXGIFactory1, IDXGIAdapter, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIOutput1, IDXGIOutput5,
    IDXGIOutputDuplication, IDXGIResource, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_ACCESS_LOST,
    DXGI_ERROR_NOT_FOUND, DXGI_ERROR_UNSUPPORTED, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ};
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

/// A graphics adapter as DXGI lists it for this process.
pub struct Adapter {
    adapter: IDXGIAdapter1,
    pub name: String,
    vendor: u32,
    luid: i64,
    software: bool,
    outputs: Vec<String>,
    /// The monitor to capture is connected to it.
    pub owner: bool,
}

fn utf16(text: &[u16]) -> String {
    String::from_utf16_lossy(&text[..text.iter().position(|&c| c == 0).unwrap_or(text.len())])
}

/// Every adapter, with the one that owns `monitor` marked (essential on dual-GPU laptops such as AMD + NVIDIA).
pub fn list_adapters(monitor: HMONITOR) -> Vec<Adapter> {
    let mut adapters = Vec::new();
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return adapters };
        while let Ok(adapter) = factory.EnumAdapters1(adapters.len() as u32) {
            let desc = adapter.GetDesc1().unwrap_or_default();
            let (mut outputs, mut owner) = (Vec::new(), false);
            while let Ok(output) = adapter.EnumOutputs(outputs.len() as u32) {
                let desc = output.GetDesc().unwrap_or_default();
                owner |= desc.Monitor == monitor;
                outputs.push(utf16(&desc.DeviceName));
            }
            adapters.push(Adapter {
                name: utf16(&desc.Description),
                vendor: desc.VendorId,
                luid: (i64::from(desc.AdapterLuid.HighPart) << 32) | i64::from(desc.AdapterLuid.LowPart),
                software: desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0,
                outputs,
                owner,
                adapter,
            });
        }
    }
    adapters
}

impl std::fmt::Display for Adapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "'{}' vendor={:04x} luid={:x} outputs=[{}] owns_monitor={}",
            self.name,
            self.vendor,
            self.luid,
            self.outputs.join(" "),
            self.owner
        )
    }
}

/// `None` is the default hardware adapter.
fn create_device(adapter: Option<&IDXGIAdapter1>) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let (mut device, mut context) = (None, None);
    let flags = D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS
        | D3D11_CREATE_DEVICE_BGRA_SUPPORT
        | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    let adapter = adapter.map(|a| a.cast::<IDXGIAdapter>()).transpose()?;
    unsafe {
        D3D11CreateDevice(
            adapter.as_ref(),
            if adapter.is_some() { D3D_DRIVER_TYPE_UNKNOWN } else { D3D_DRIVER_TYPE_HARDWARE },
            HMODULE::default(),
            flags,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
        let device = device.unwrap();
        let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
        Ok((device, context.unwrap()))
    }
}

/// A device on the adapter that owns `monitor`, or on the default hardware adapter if none does.
pub fn create_d3d11_device_for_monitor(
    monitor: HMONITOR,
) -> Result<(ID3D11Device, ID3D11DeviceContext, String)> {
    let owner = list_adapters(monitor).into_iter().find(|a| a.owner);
    let (device, context) = create_device(owner.as_ref().map(|a| &a.adapter))?;
    Ok((device, context, owner.map_or_else(|| "Hardware GPU".into(), |a| a.name)))
}

/// A capture source together with the device it lives on.
pub struct Opened {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub adapter_name: String,
    pub source: CaptureSource,
}

/// Opens `monitor` on the adapter that owns it. When nothing works there, WGC is tried on the other GPUs: unlike
/// Desktop Duplication, it can deliver a monitor to any of them.
pub fn open_monitor(
    monitor: HMONITOR,
    fps: u32,
    cursor: bool,
    method: CaptureMethod,
    dxgi_attempts: u32,
    log: &dyn Fn(String),
) -> Result<Opened> {
    let open = |device: ID3D11Device, context: ID3D11DeviceContext, adapter_name: String, method| {
        let source = CaptureSource::open_with(&device, &context, monitor, fps, cursor, method, dxgi_attempts, log)?;
        Ok(Opened { device, context, adapter_name, source })
    };
    let first = create_d3d11_device_for_monitor(monitor)
        .and_then(|(device, context, name)| open(device, context, name, method));
    let error = match first {
        // Denied is the secure desktop, the same on every GPU.
        Err(e) if method != CaptureMethod::Dxgi || cannot_duplicate(&e) => {
            if e.code() == E_ACCESSDENIED {
                return Err(e);
            }
            e
        }
        result => return result,
    };
    for other in list_adapters(monitor).into_iter().filter(|a| !a.owner && !a.software) {
        log(format!("capture failed on the monitor's GPU, trying wgc on {other}"));
        match create_device(Some(&other.adapter))
            .and_then(|(device, context)| open(device, context, other.name.clone(), CaptureMethod::Wgc))
        {
            Ok(opened) => return Ok(opened),
            Err(e) => log(format!("wgc on '{}' failed: {}", other.name, describe(&e))),
        }
    }
    Err(error)
}

/// Why Windows draws its border around this capture, if it does: `system` when this Windows cannot remove it (Windows
/// 10), `permission` when it can and did not allow it.
pub fn border_reason(backend: &str) -> Option<&'static str> {
    border_reason_on(backend, &windows_build())
}

fn border_reason_on(backend: &str, build: &str) -> Option<&'static str> {
    /// The first build with `IsBorderRequired`.
    const REMOVABLE: u32 = 20348;
    let number = build.split('.').nth(2).and_then(|n| n.parse::<u32>().ok());
    (backend == "wgc-bordered").then(|| if number.is_some_and(|n| n < REMOVABLE) { "system" } else { "permission" })
}

/// For example `10.0.19045.5247 (22H2)`. Read from the registry: the version APIs leave out the update number.
pub fn windows_build() -> String {
    const KEY: PCWSTR = w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
    let text = |name: PCWSTR| {
        let mut value = [0u16; 64];
        let mut bytes = std::mem::size_of_val(&value) as u32;
        unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, KEY, name, RRF_RT_REG_SZ, None, Some(value.as_mut_ptr().cast()), Some(&mut bytes)) }
            .is_ok()
            .then(|| utf16(&value))
    };
    let mut update = 0u32;
    let mut bytes = 4u32;
    let _ = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, KEY, w!("UBR"), RRF_RT_REG_DWORD, None, Some((&raw mut update).cast()), Some(&mut bytes)) };
    format!(
        "10.0.{}.{update} ({})",
        text(w!("CurrentBuildNumber")).unwrap_or_else(|| "?".into()),
        text(w!("DisplayVersion")).unwrap_or_else(|| "?".into())
    )
}

/// This PC for a support report: the Windows build and the graphics adapters, without monitor or device identifiers.
pub fn system_report() -> Vec<String> {
    let (primary, _) = crate::display::find_monitor("");
    let mut lines = vec![format!("windows {}", windows_build())];
    lines.extend(list_adapters(primary).iter().filter(|a| !a.software).map(|a| {
        format!("gpu {} vendor={:04x} outputs={} owns_primary_monitor={}", a.name, a.vendor, a.outputs.len(), a.owner)
    }));
    lines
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

/// This process cannot duplicate the monitor, now or later: Windows runs it on the other GPU of a laptop, or no GPU it
/// sees owns the monitor.
fn cannot_duplicate(e: &Error) -> bool {
    [DXGI_ERROR_UNSUPPORTED, DXGI_ERROR_NOT_FOUND].contains(&e.code())
}

/// DXGI never shows a border, so `Auto` only tries WGC when DXGI cannot start. A chosen DXGI (`only`) also falls back
/// when Windows says this PC cannot duplicate the monitor at all, as on laptops that run the process on the other GPU.
fn open_dxgi_or_wgc<S>(
    only: bool,
    dxgi: impl FnOnce() -> Result<S>,
    wgc: impl FnOnce() -> Result<S>,
    log: &dyn Fn(String),
) -> Result<S> {
    let dxgi_error = match dxgi() {
        Ok(source) => return Ok(source),
        Err(e) if only && !cannot_duplicate(&e) => return Err(e),
        Err(e) => describe(&e),
    };
    log(format!("{}: dxgi failed, falling back to wgc: {dxgi_error}", if only { "dxgi" } else { "auto" }));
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
            CaptureMethod::Wgc => wgc(),
            _ => open_dxgi_or_wgc(method == CaptureMethod::Dxgi, dxgi, wgc, log),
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
                    Err(e) => {
                        return Err(Error::new(
                            e.code(),
                            format!("DuplicateOutput failed on '{adapter_name}' ({output_name}): {}", e.message()),
                        ))
                    }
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

    #[test]
    fn auto_uses_dxgi_and_never_opens_wgc_when_it_works() {
        let log = RefCell::new(Vec::new());
        let got = open_dxgi_or_wgc(false, || Ok("dxgi"), || panic!("wgc must not be opened"), &|m| log.borrow_mut().push(m));
        assert_eq!(got.unwrap(), "dxgi");
        assert!(log.borrow().is_empty());
    }

    #[test]
    fn auto_logs_the_dxgi_error_and_falls_back_to_wgc() {
        let log = RefCell::new(Vec::new());
        let got = open_dxgi_or_wgc(
            false,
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
            open_dxgi_or_wgc(false, || Err(DXGI_ERROR_UNSUPPORTED.into()), || Err(E_ACCESSDENIED.into()), &|_| {});
        let text = got.unwrap_err().message();
        assert!(text.contains("0x887a0004") && text.contains("0x80070005"), "{text}");
    }

    #[test]
    fn a_chosen_dxgi_falls_back_only_when_this_pc_does_not_support_it() {
        let log = RefCell::new(Vec::new());
        let open = |code: windows::core::HRESULT| {
            open_dxgi_or_wgc(true, || Err(code.into()), || Ok("wgc"), &|m| log.borrow_mut().push(m))
        };
        assert_eq!(open(DXGI_ERROR_UNSUPPORTED).unwrap(), "wgc");
        assert!(log.borrow()[0].starts_with("dxgi: dxgi failed"), "{:?}", log.borrow());
        assert_eq!(open(DXGI_ERROR_NOT_FOUND).unwrap(), "wgc");
        assert_eq!(open(DXGI_ERROR_ACCESS_LOST).unwrap_err().code(), DXGI_ERROR_ACCESS_LOST);
    }

    #[test]
    fn the_windows_build_names_the_update() {
        let build = windows_build();
        let number = build.strip_prefix("10.0.").and_then(|b| b.split(' ').next()).unwrap();
        assert!(number.split('.').count() == 2 && number.split('.').all(|n| n.parse::<u32>().is_ok()), "{build}");
    }

    #[test]
    fn a_border_is_explained_by_the_version_of_windows() {
        for (backend, build, reason) in [
            ("wgc-bordered", "10.0.19045.5247 (22H2)", Some("system")),
            ("wgc-bordered", "10.0.26100.1 (24H2)", Some("permission")),
            ("wgc-borderless", "10.0.26100.1 (24H2)", None),
            ("dxgi", "10.0.19045.5247 (22H2)", None),
        ] {
            assert_eq!(border_reason_on(backend, build), reason, "{backend} {build}");
        }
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

    /// What a hybrid laptop needs: Desktop Duplication refuses a GPU that does not own the monitor, WGC does not.
    /// Run with `--ignored` on a PC where DXGI lists a second hardware adapter.
    #[test]
    #[ignore]
    fn real_wgc_captures_from_a_gpu_that_does_not_own_the_monitor() {
        let _runtime = crate::session::MediaRuntime::start().unwrap();
        let monitor = crate::display::find_monitor("").0;
        let others: Vec<_> = list_adapters(monitor).into_iter().filter(|a| !a.owner && !a.software).collect();
        assert!(!others.is_empty(), "needs a second adapter");
        for other in others {
            let (device, context) = create_device(Some(&other.adapter)).unwrap();
            let open = |method| CaptureSource::open(&device, &context, monitor, 60, true, method, &|m| println!("{m}"));
            println!("dxgi on {other}: {:?}", open(CaptureMethod::Dxgi).map(|s| s.backend_name()).map_err(|e| describe(&e)));
            let mut source = open(CaptureMethod::Wgc).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !matches!(source.next().unwrap(), (NextFrame::New, Some(_))) {
                assert!(Instant::now() < deadline, "no frame from {other}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}
