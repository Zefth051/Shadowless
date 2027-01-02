//! Headless QA harness for `shadowless-engine-win`.
//!
//! Subcommands:
//!   --list-monitors
//!   --detect-game
//!   --capture --method auto|wgc|dxgi --codec h264|hevc --storage disk|ram
//!             --replay-secs <N> [--shrink-to <M> --shrink-after <S>]
//!             --duration <D> --out <dir> [--report <json>] [--no-mic] [--no-sys]

use serde::Serialize;
use shadowless_engine_win::{CaptureMethod, ReplayStorage, VideoCodec};
use std::path::PathBuf;

#[derive(Serialize)]
struct GameDetectionReport {
    window_adapter: &'static str,
    window: Option<WindowJson>,
    exe_name: Option<String>,
    exe_path: Option<String>,
}

#[derive(Serialize)]
struct WindowJson {
    pid: Option<u32>,
    class: Option<String>,
    title: Option<String>,
}

#[derive(Serialize)]
struct CaptureReport {
    ok: bool,
    error: Option<String>,
    requested_method: String,
    capture_backend: String,
    adapter_name: String,
    encoder_name: String,
    encoder_hardware: bool,
    codec_actual: String,
    storage: String,
    monitor: shadowless_engine_win::display::MonitorInfo,
    initial_replay_secs: u32,
    shrunk_to_secs: Option<u32>,
    first_frame_ms: f64,
    frames_encoded: u64,
    frames_dropped: u64,
    buffered_secs_before_save: f64,
    ring_ram_kb: usize,
    disk_segments: usize,
    working_set_mb: f64,
    private_bytes_mb: f64,
    cpu_percent_total: f64,
    saved_mp4: Option<String>,
    leftover_temp_files: usize,
}

#[cfg(windows)]
fn run() {
    use shadowless_engine_win::audio;
    use shadowless_engine_win::capture::{create_d3d11_device_for_monitor, CaptureSource, NextFrame};
    use shadowless_engine_win::display;
    use shadowless_engine_win::encode::{extract_parameter_sets, EncoderSettings, GpuConverter, VideoEncoder};
    use shadowless_engine_win::mux;
    use shadowless_engine_win::ring::{ReplayRing, VideoFormat};
    use shadowless_engine_win::{qpc_now, SECOND};
    use shadowless_game_identity::platform::{ProcessFactProvider, WindowsProcessProvider};
    use shadowless_game_identity::window::{ActiveWindowAdapter, WindowsActiveWindowAdapter};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::Media::MediaFoundation::{MFShutdown, MFStartup, MFSTARTUP_FULL, MF_VERSION};
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
    use windows::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};
    use windows::Win32::System::Threading::{
        CreateWaitableTimerExW, GetCurrentProcess, GetProcessTimes, SetWaitableTimer,
        WaitForSingleObject, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS,
    };

    shadowless_engine_win::enable_per_monitor_dpi_awareness();
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--list-monitors") {
        let monitors = display::list_monitors();
        println!("{}", serde_json::to_string_pretty(&monitors).unwrap());
        return;
    }

    if args.iter().any(|a| a == "--detect-game") {
        let win_adapter = WindowsActiveWindowAdapter;
        let win = win_adapter.active_window();
        let (exe_name, exe_path) = match win.as_ref().and_then(|w| w.pid) {
            Some(pid) => {
                let proc_facts = WindowsProcessProvider.read_process_facts(pid);
                (
                    proc_facts.as_ref().and_then(|f| f.exe_name.clone()),
                    proc_facts.and_then(|f| f.exe_path),
                )
            }
            None => (None, None),
        };
        let rep = GameDetectionReport {
            window_adapter: win_adapter.adapter_name(),
            window: win.map(|w| WindowJson {
                pid: w.pid,
                class: w.class,
                title: w.title,
            }),
            exe_name,
            exe_path,
        };
        println!("{}", serde_json::to_string_pretty(&rep).unwrap());
        return;
    }

    let get_arg = |flag: &str| -> Option<String> {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1).cloned())
    };
    let method_str = get_arg("--method").unwrap_or_else(|| "auto".into());
    let method = match method_str.as_str() {
        "wgc" => CaptureMethod::Wgc,
        "dxgi" => CaptureMethod::Dxgi,
        _ => CaptureMethod::Auto,
    };
    let codec = match get_arg("--codec").as_deref() {
        Some("hevc") => VideoCodec::Hevc,
        _ => VideoCodec::H264,
    };
    let storage_str = get_arg("--storage").unwrap_or_else(|| "disk".into());
    let storage = if storage_str == "ram" {
        ReplayStorage::Ram
    } else {
        ReplayStorage::Disk
    };
    let replay_secs: u32 = get_arg("--replay-secs").and_then(|v| v.parse().ok()).unwrap_or(30);
    let shrink_to: Option<u32> = get_arg("--shrink-to").and_then(|v| v.parse().ok());
    let shrink_after: f64 = get_arg("--shrink-after")
        .and_then(|v| v.parse().ok())
        .unwrap_or(15.0);
    let duration_secs: f64 = get_arg("--duration")
        .and_then(|v| v.parse().ok())
        .unwrap_or(15.0);
    let fps: u32 = get_arg("--fps").and_then(|v| v.parse().ok()).unwrap_or(60);
    let bitrate_kbps: u32 = get_arg("--bitrate-kbps")
        .and_then(|v| v.parse().ok())
        .unwrap_or(15_000);
    let out_dir = PathBuf::from(get_arg("--out").unwrap_or_else(|| ".".into()));
    let report_path = get_arg("--report").map(PathBuf::from);
    let sys_audio = !args.iter().any(|a| a == "--no-sys");
    let mic_audio = !args.iter().any(|a| a == "--no-mic");
    let temp_dir = out_dir.join("tmp-ring");
    let _ = std::fs::create_dir_all(&out_dir);

    let write_report = |rep: &CaptureReport| {
        let json = serde_json::to_string_pretty(rep).unwrap();
        println!("{json}");
        if let Some(p) = &report_path {
            let _ = std::fs::write(p, &json);
        }
    };

    let t_start = Instant::now();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
            write_report(&empty_err(method_str, storage_str, replay_secs, format!("MFStartup failed: {e}")));
            return;
        }
    }

    let (hmonitor, monitor) = display::find_monitor("");
    let t_d3d = Instant::now();
    let (device, context, adapter_name) = match create_d3d11_device_for_monitor(hmonitor) {
        Ok(v) => v,
        Err(e) => {
            write_report(&empty_err(method_str, storage_str, replay_secs, format!("D3D11CreateDevice failed: {e}")));
            return;
        }
    };
    let d3d_ms = t_d3d.elapsed().as_secs_f64() * 1000.0;

    let t_cap = Instant::now();
    let mut source = match CaptureSource::open(&device, &context, hmonitor, fps, true, method, &|msg| eprintln!("{msg}")) {
        Ok(s) => s,
        Err(e) => {
            write_report(&empty_err(method_str, storage_str, replay_secs, format!("CaptureSource::open failed: {e}")));
            return;
        }
    };
    let capture_ms = t_cap.elapsed().as_secs_f64() * 1000.0;
    let capture_backend = source.backend_name().to_owned();
    let (src_w, src_h) = source.size();
    let (dst_w, dst_h) = shadowless_engine_win::encode::output_size(src_w, src_h, codec, None);

    let mut converter = match GpuConverter::new(&device, &context, src_w, src_h, dst_w, dst_h, fps) {
        Ok(c) => c,
        Err(e) => {
            write_report(&empty_err(method_str, storage_str, replay_secs, format!("GpuConverter::new failed: {e}")));
            return;
        }
    };
    let t_enc = Instant::now();
    let mut encoder = match VideoEncoder::new(
        &device,
        EncoderSettings {
            width: dst_w,
            height: dst_h,
            fps,
            bitrate_bps: bitrate_kbps * 1000,
            codec,
        },
    ) {
        Ok(e) => e,
        Err(e) => {
            write_report(&empty_err(method_str, storage_str, replay_secs, format!("VideoEncoder::new failed: {e}")));
            return;
        }
    };
    let encoder_ms = t_enc.elapsed().as_secs_f64() * 1000.0;

    let ring = match ReplayRing::new(storage, replay_secs, 2, &temp_dir) {
        Ok(r) => Arc::new(Mutex::new(r)),
        Err(e) => {
            write_report(&empty_err(method_str, storage_str, replay_secs, format!("ReplayRing::new failed: {e}")));
            return;
        }
    };

    let stop = Arc::new(AtomicBool::new(false));
    let audio_ring = ring.clone();
    let audio_stop = stop.clone();
    let track = |enabled| audio::TrackSettings { enabled, ..Default::default() };
    let audio_settings = Arc::new(Mutex::new(audio::AudioSettings { system: track(sys_audio), mic: track(mic_audio), ..Default::default() }));
    let audio_thread = std::thread::spawn(move || {
        let log = |msg: &str| eprintln!("{msg}");
        audio::run_audio_capture(audio_ring, audio_settings, audio_stop, log, log);
    });

    let timer = unsafe { CreateWaitableTimerExW(None, None, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0) }.ok();
    let mut sys_info = SYSTEM_INFO::default();
    unsafe { GetSystemInfo(&mut sys_info) };
    let num_cpus = sys_info.dwNumberOfProcessors.max(1) as f64;

    let ft_to_i64 = |ft: FILETIME| ((ft.dwHighDateTime as u64) << 32 | ft.dwLowDateTime as u64) as i64;
    let proc_cpu = || -> i64 {
        let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        unsafe {
            let _ = GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u);
        }
        ft_to_i64(k) + ft_to_i64(u)
    };
    let cpu_start = proc_cpu();
    let wall_start = qpc_now();

    let mut frame_idx = 0i64;
    let mut have_format = false;
    let mut first_frame_ms = -1.0f64;
    let mut is_new = false;
    let mut encoded = 0u64;
    let mut dropped = 0u64;
    let mut did_shrink = false;
    let mut last_err: Option<String> = None;
    let enc_hevc = encoder.hevc;
    let enc_bitrate = encoder.bitrate_bps;

    while t_start.elapsed().as_secs_f64() < duration_secs {
        if let (Some(target), false) = (shrink_to, did_shrink) {
            if t_start.elapsed().as_secs_f64() >= shrink_after {
                ring.lock().unwrap().set_replay_secs(target);
                did_shrink = true;
            }
        }

        let next_idx = (frame_idx + 1).max((qpc_now() - wall_start) * fps as i64 / SECOND);
        frame_idx = next_idx;
        let pts = wall_start + frame_idx * SECOND / fps as i64;
        if let Some(t) = timer {
            let left = pts - qpc_now();
            if left > 0 {
                unsafe {
                    let _ = SetWaitableTimer(t, &-left, 0, None, None, false);
                    let _ = WaitForSingleObject(t, 200);
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(16));
        }

        match source.next() {
            Ok((NextFrame::New, Some(tex))) => {
                if let Err(e) = converter.set_input(&tex) {
                    last_err = Some(format!("converter.set_input: {e}"));
                } else {
                    is_new = true;
                }
            }
            Ok((NextFrame::Changed, _)) => break,
            Ok(_) => {}
            Err(e) => {
                last_err = Some(format!("capture.next: {e}"));
                break;
            }
        }

        if let Err(e) = encoder.poll(|pkt| {
            let mut guard = ring.lock().unwrap();
            if !have_format {
                let header = extract_parameter_sets(&pkt.data, enc_hevc);
                if !pkt.key || header.is_empty() {
                    return;
                }
                guard.set_format(VideoFormat {
                    width: dst_w,
                    height: dst_h,
                    fps,
                    bitrate_bps: enc_bitrate,
                    hevc: enc_hevc,
                    header,
                });
                have_format = true;
                first_frame_ms = t_start.elapsed().as_secs_f64() * 1000.0;
                eprintln!(
                    "startup_ms: d3d={d3d_ms:.1} capture={capture_ms:.1} encoder={encoder_ms:.1} first_frame={first_frame_ms:.1}"
                );
            }
            guard.push_video(pkt);
            encoded += 1;
        }) {
            last_err = Some(format!("encoder.poll: {e}"));
            break;
        }

        if converter.has_input() {
            match encoder.encode(&converter, is_new, pts - SECOND / fps as i64) {
                Ok(true) => is_new = false,
                Ok(false) => dropped += 1,
                Err(e) => {
                    last_err = Some(format!("encoder.encode: {e}"));
                    break;
                }
            }
        }
    }

    let cpu_elapsed_ticks = (proc_cpu() - cpu_start).max(0) as f64;
    let wall_elapsed_ticks = (qpc_now() - wall_start).max(1) as f64;
    let cpu_percent_total = 100.0 * cpu_elapsed_ticks / (wall_elapsed_ticks * num_cpus);

    let (working_set_mb, private_bytes_mb) = unsafe {
        let mut pmc = PROCESS_MEMORY_COUNTERS_EX::default();
        pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        if GetProcessMemoryInfo(GetCurrentProcess(), (&mut pmc) as *mut _ as *mut _, pmc.cb).is_ok() {
            (
                pmc.WorkingSetSize as f64 / (1024.0 * 1024.0),
                pmc.PrivateUsage as f64 / (1024.0 * 1024.0),
            )
        } else {
            (0.0, 0.0)
        }
    };

    stop.store(true, Ordering::Relaxed);
    let _ = audio_thread.join();

    let (buffered_secs, ring_ram_kb, disk_segments, snap) = {
        let guard = ring.lock().unwrap();
        (
            guard.buffered_duration_secs(),
            guard.memory_bytes() / 1024,
            guard.disk_segment_count(),
            guard.snapshot(),
        )
    };

    let mp4_path = out_dir.join(format!(
        "qa_{}_{}_{}.mp4",
        method_str,
        if encoder.hevc { "hevc" } else { "h264" },
        storage_str
    ));
    let mut saved_mp4 = None;
    if let Some(s) = snap {
        match mux::save_snapshot_mp4(&mp4_path, &s) {
            Ok(()) => saved_mp4 = Some(mp4_path.to_string_lossy().into_owned()),
            Err(e) => last_err = Some(format!("mux::save_snapshot_mp4: {e}")),
        }
    } else if last_err.is_none() {
        last_err = Some("No video keyframe captured before saving".into());
    }

    let encoder_name = encoder.name.clone();
    let encoder_hardware = encoder.hardware;
    let codec_actual = if encoder.hevc { "hevc".to_owned() } else { "h264".to_owned() };
    drop(ring);
    drop(encoder);
    if let Some(t) = timer {
        unsafe { let _ = windows::Win32::Foundation::CloseHandle(t); }
    }
    unsafe {
        let _ = MFShutdown();
        CoUninitialize();
    }

    let leftover_temp_files = std::fs::read_dir(&temp_dir)
        .map(|it| it.flatten().count())
        .unwrap_or(0);
    let _ = std::fs::remove_dir(&temp_dir);

    write_report(&CaptureReport {
        ok: saved_mp4.is_some() && last_err.is_none(),
        error: last_err,
        requested_method: method_str,
        capture_backend,
        adapter_name,
        encoder_name,
        encoder_hardware,
        codec_actual,
        storage: storage_str,
        monitor,
        initial_replay_secs: replay_secs,
        shrunk_to_secs: did_shrink.then_some(shrink_to).flatten(),
        first_frame_ms,
        frames_encoded: encoded,
        frames_dropped: dropped,
        buffered_secs_before_save: buffered_secs,
        ring_ram_kb,
        disk_segments,
        working_set_mb,
        private_bytes_mb,
        cpu_percent_total,
        saved_mp4,
        leftover_temp_files,
    });
}

#[cfg(windows)]
fn empty_err(method: String, storage: String, replay_secs: u32, err: String) -> CaptureReport {
    CaptureReport {
        ok: false,
        error: Some(err),
        requested_method: method,
        capture_backend: String::new(),
        adapter_name: String::new(),
        encoder_name: String::new(),
        encoder_hardware: false,
        codec_actual: String::new(),
        storage,
        monitor: Default::default(),
        initial_replay_secs: replay_secs,
        shrunk_to_secs: None,
        first_frame_ms: -1.0,
        frames_encoded: 0,
        frames_dropped: 0,
        buffered_secs_before_save: 0.0,
        ring_ram_kb: 0,
        disk_segments: 0,
        working_set_mb: 0.0,
        private_bytes_mb: 0.0,
        cpu_percent_total: 0.0,
        saved_mp4: None,
        leftover_temp_files: 0,
    }
}

#[cfg(not(windows))]
fn run() {
    eprintln!("shadowless-engine-win-qa is Windows-only.");
    std::process::exit(1);
}

fn main() {
    run();
}
