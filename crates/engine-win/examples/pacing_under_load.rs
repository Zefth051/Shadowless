//! Records the primary monitor while another process keeps the GPU at 100 %, and prints the engine's own log.
//!
//!   cargo run --release -p shadowless-engine-win --example pacing_under_load -- [--load <cost>] [--seconds <n>] [--out <dir>]
//!
//! The load is a 96 x 96 window in a corner that never takes the focus or the mouse, rendering like a demanding game:
//! no vsync and as many queued frames as Direct3D allows. `--load 0` measures without it.
//!
//! `--synthetic` feeds the real converter and encoder a new picture every frame instead of capturing, so it also works
//! while the monitor sleeps. `--no-priority` leaves the GPU priority as Windows sets it, to compare.

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let arg = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let seconds: u64 = arg("--seconds").and_then(|v| v.parse().ok()).unwrap_or(12);
    let cost: u32 = arg("--load").and_then(|v| v.parse().ok()).unwrap_or(300);
    if args.iter().any(|a| a == "--be-the-load") {
        load::run(cost, seconds).unwrap();
        return;
    }
    let out = std::path::PathBuf::from(arg("--out").unwrap_or_else(|| std::env::temp_dir().join("shadowless-pacing").display().to_string()));
    std::fs::create_dir_all(&out).unwrap();
    let load = (cost > 0).then(|| {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--be-the-load", "--load", &cost.to_string(), "--seconds", &(seconds + 2).to_string()])
            .spawn()
            .unwrap()
    });
    std::thread::sleep(std::time::Duration::from_secs(1));
    let clip = out.join(format!("load-{cost}.mp4"));
    if args.iter().any(|a| a == "--synthetic") {
        synthetic(seconds, !args.iter().any(|a| a == "--no-priority")).unwrap();
    } else {
        session(seconds, &clip);
    }
    if let Some(mut load) = load {
        let _ = load.wait();
    }
}

#[cfg(windows)]
fn session(seconds: u64, clip: &std::path::Path) {
    use shadowless_engine_win::session::{CaptureSession, SessionConfig};
    use shadowless_engine_win::{CaptureMethod, ReplayStorage, VideoCodec};
    let config = SessionConfig {
        monitor_id: String::new(),
        method: CaptureMethod::Auto,
        codec: VideoCodec::H264,
        fps: 60,
        bitrate_kbps: 0,
        max_size: None,
        replay_secs: 60,
        storage: ReplayStorage::Ram,
        cursor: true,
        audio: Default::default(),
        temp_dir: clip.with_extension("ring"),
        record_to: None,
    };
    let print = |kind: &'static str| move |m: String| println!("{kind}: {m}");
    let session = CaptureSession::start(config, print("diag"), print("warning"), |_| {}, print("error")).unwrap();
    std::thread::sleep(std::time::Duration::from_secs(seconds));
    println!("saved: {:?}", session.save_clip(clip.to_owned()));
}

/// The loop of `session`, without a screen and without audio.
#[cfg(windows)]
fn synthetic(seconds: u64, priority: bool) -> windows::core::Result<()> {
    use shadowless_engine_win::capture::create_d3d11_device_for_monitor;
    use shadowless_engine_win::encode::{EncoderSettings, GpuConverter, VideoEncoder};
    use shadowless_engine_win::pacing::{Pacing, Stage};
    use shadowless_engine_win::priority::{raise_gpu_priority, CaptureThread};
    use shadowless_engine_win::{display, qpc_now, VideoCodec, SECOND};
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Media::MediaFoundation::{MFStartup, MFSTARTUP_FULL, MF_VERSION};
    const FPS: i64 = 60;
    unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL)? };
    let _thread = CaptureThread::start();
    let (device, context, _) = create_d3d11_device_for_monitor(display::find_monitor("").0)?;
    println!("priority: {}", if priority { raise_gpu_priority(&device) } else { "default".into() });
    let (width, height) = (1920, 1080);
    let texture = || -> windows::core::Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width, Height: height, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let mut texture = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
        Ok(texture.unwrap())
    };
    let (screen, picture) = (texture()?, texture()?);
    let mut converter = GpuConverter::new(&device, &context, width, height, width, height, FPS as u32)?;
    let settings = EncoderSettings { width, height, fps: FPS as u32, bitrate_bps: 20_000_000, codec: VideoCodec::H264 };
    let mut encoder = VideoEncoder::new(&device, settings)?;
    let (start, mut index) = (qpc_now(), 0);
    let mut pacing = Pacing::new(FPS as u32, start);
    let mut latency = Vec::new();
    while qpc_now() - start < seconds as i64 * SECOND {
        let next = (index + 1).max((qpc_now() - start) * FPS / SECOND);
        pacing.slots(next - index);
        index = next;
        let pts = start + index * SECOND / FPS;
        while qpc_now() < pts {
            let left = (pts - qpc_now()).max(0) as u64 * 100;
            let step = if encoder.has_queue() { left.min(1_000_000) } else { left };
            std::thread::sleep(std::time::Duration::from_nanos(step));
            encoder.poll(|packet| {
                latency.push(qpc_now() - packet.pts);
                pacing.packet(packet.pts);
            })?;
        }
        let t0 = qpc_now();
        unsafe { context.CopyResource(&picture, &screen) };
        pacing.spent(Stage::Acquire, qpc_now() - t0);
        pacing.captured();
        converter.set_input(&picture)?;
        let t0 = qpc_now();
        encoder.poll(|packet| {
            latency.push(qpc_now() - packet.pts);
            pacing.packet(packet.pts);
        })?;
        pacing.spent(Stage::Poll, qpc_now() - t0);
        let t0 = qpc_now();
        if encoder.encode(&converter, true, pts)? { pacing.submitted(true) } else { pacing.encoder_busy() }
        pacing.spent(Stage::Convert, qpc_now() - t0);
    }
    latency.sort_unstable();
    println!("{}", pacing.report(qpc_now()));
    println!("latency: median {:.0} ms, worst {:.0} ms", latency[latency.len() / 2] as f64 / 1e4, *latency.last().unwrap() as f64 / 1e4);
    Ok(())
}

#[cfg(windows)]
mod load {
    use std::time::{Duration, Instant};
    use windows::core::{s, w, Interface, Result, PCSTR};
    use windows::Win32::Foundation::{HMODULE, HWND};
    use windows::Win32::Graphics::Direct3D::{Fxc::D3DCompile, D3D_DRIVER_TYPE_HARDWARE, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST};
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::{Common::*, *};
    use windows::Win32::UI::WindowsAndMessaging::*;

    const HLSL: &str = "
cbuffer Params : register(b0) { uint cost; float time; float2 pad; };
float4 vs(uint n : SV_VertexID) : SV_Position { return float4(n == 2 ? 3 : -1, n == 1 ? 3 : -1, 0, 1); }
float4 ps(float4 at : SV_Position) : SV_Target {
    float v = at.x * 0.01 + at.y * 0.02 + time;
    [loop] for (uint i = 0; i < cost; i++) v = sin(v * 1.7 + i) + cos(v);
    return float4(frac(v), frac(v * 3), frac(time), 1);
}";

    fn compile(entry: PCSTR, target: PCSTR) -> Result<Vec<u8>> {
        let mut code = None;
        unsafe {
            D3DCompile(HLSL.as_ptr().cast(), HLSL.len(), None, None, None, entry, target, 0, 0, &mut code, None)?;
            let code = code.unwrap();
            Ok(std::slice::from_raw_parts(code.GetBufferPointer().cast(), code.GetBufferSize()).to_vec())
        }
    }

    pub fn run(cost: u32, seconds: u64) -> Result<()> {
        unsafe {
            let hwnd: HWND = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_TRANSPARENT | WS_EX_LAYERED,
                w!("Static"), None, WS_POPUP, 0, 0, 96, 96, None, None, None, None,
            )?;
            SetLayeredWindowAttributes(hwnd, Default::default(), 255, LWA_ALPHA)?;
            let (mut device, mut context, mut swapchain) = (None, None, None);
            let desc = DXGI_SWAP_CHAIN_DESC {
                BufferDesc: DXGI_MODE_DESC { Width: 1920, Height: 1080, Format: DXGI_FORMAT_B8G8R8A8_UNORM, ..Default::default() },
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 3,
                OutputWindow: hwnd,
                Windowed: true.into(),
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                ..Default::default()
            };
            D3D11CreateDeviceAndSwapChain(
                None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), D3D11_CREATE_DEVICE_FLAG(0), None, D3D11_SDK_VERSION,
                Some(&desc), Some(&mut swapchain), Some(&mut device), None, Some(&mut context),
            )?;
            let (device, context, swapchain): (ID3D11Device, _, IDXGISwapChain) = (device.unwrap(), context.unwrap(), swapchain.unwrap());
            let _ = device.cast::<IDXGIDevice1>()?.SetMaximumFrameLatency(3);
            let (mut vs, mut ps, mut params, mut target) = (None, None, None, None);
            device.CreateVertexShader(&compile(s!("vs"), s!("vs_5_0"))?, None, Some(&mut vs))?;
            device.CreatePixelShader(&compile(s!("ps"), s!("ps_5_0"))?, None, Some(&mut ps))?;
            device.CreateBuffer(
                &D3D11_BUFFER_DESC { ByteWidth: 16, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32, ..Default::default() },
                None, Some(&mut params),
            )?;
            let back: ID3D11Texture2D = swapchain.GetBuffer(0)?;
            device.CreateRenderTargetView(&back, None, Some(&mut target))?;
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let start = Instant::now();
            let mut frames = 0u32;
            while start.elapsed() < Duration::from_secs(seconds) {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
                let data = [cost, start.elapsed().as_secs_f32().to_bits(), 0, 0];
                context.UpdateSubresource(params.as_ref().unwrap(), 0, None, data.as_ptr().cast(), 0, 0);
                context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                context.VSSetShader(vs.as_ref().unwrap(), None);
                context.PSSetShader(ps.as_ref().unwrap(), None);
                context.PSSetConstantBuffers(0, Some(&[params.clone()]));
                context.RSSetViewports(Some(&[D3D11_VIEWPORT { Width: 1920.0, Height: 1080.0, MaxDepth: 1.0, ..Default::default() }]));
                context.OMSetRenderTargets(Some(&[target.clone()]), None);
                context.Draw(3, 0);
                swapchain.Present(0, DXGI_PRESENT(0)).ok()?;
                frames += 1;
            }
            println!("load: {:.1} fps", f64::from(frames) / start.elapsed().as_secs_f64());
            DestroyWindow(hwnd)
        }
    }
}
