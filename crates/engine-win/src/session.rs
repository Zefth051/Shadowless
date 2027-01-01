//! High-level capture session wrapping `display`, `capture`, `encode`, `audio`, `ring`, and `mux`.
//!
//! Keeps all COM / Media Foundation / D3D11 / Win32 calls inside `shadowless-engine-win` so
//! `shadowless-core` stays free of duplicated platform glue.

use crate::audio;
use crate::capture::{create_d3d11_device_for_monitor, CaptureSource, NextFrame};
use crate::display::{self, MonitorInfo};
use crate::encode::{extract_parameter_sets, EncoderSettings, GpuConverter, VideoEncoder};
use crate::mux;
use crate::ring::{ReplayRing, VideoFormat};
use crate::{qpc_now, CaptureMethod, ReplayStorage, VideoCodec, SECOND};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::MediaFoundation::{MFShutdown, MFStartup, MFSTARTUP_FULL, MF_VERSION};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{
    CreateWaitableTimerExW, SetWaitableTimer, WaitForSingleObject,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS,
};

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub monitor_id: String,
    pub method: CaptureMethod,
    pub codec: VideoCodec,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub replay_secs: u32,
    pub storage: ReplayStorage,
    pub cursor: bool,
    pub system_audio: bool,
    pub mic_audio: bool,
    pub temp_dir: PathBuf,
}

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub capture_backend: String,
    pub adapter_name: String,
    pub encoder_name: String,
    pub encoder_hardware: bool,
    pub codec_actual: String,
    pub monitor: MonitorInfo,
}

pub enum SessionCommand {
    SaveClip {
        path: PathBuf,
        reply: mpsc::Sender<Result<PathBuf, String>>,
    },
    SetReplaySecs(u32),
    Stop,
}

pub struct CaptureSession {
    pub info: SessionInfo,
    ring: Arc<Mutex<ReplayRing>>,
    commands: mpsc::Sender<SessionCommand>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl CaptureSession {
    pub fn start(
        config: SessionConfig,
        on_diag: impl Fn(String) + Send + Sync + 'static,
        on_error: impl Fn(String) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        crate::enable_per_monitor_dpi_awareness();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(SessionInfo, Arc<Mutex<ReplayRing>>), String>>();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();

        let worker = thread::Builder::new()
            .name("engine-win-capture".into())
            .spawn(move || {
                run_session(config, ready_tx, cmd_rx, stop_flag, Arc::new(on_diag), Arc::new(on_error));
            })
            .map_err(|e| format!("failed to spawn capture thread: {e}"))?;

        let (info, ring) = ready_rx
            .recv()
            .map_err(|_| "capture thread exited before initializing".to_owned())??;

        Ok(Self {
            info,
            ring,
            commands: cmd_tx,
            stop,
            worker: Some(worker),
        })
    }

    pub fn set_replay_secs(&self, secs: u32) {
        self.ring.lock().unwrap().set_replay_secs(secs);
        let _ = self.commands.send(SessionCommand::SetReplaySecs(secs));
    }

    pub fn save_clip(&self, path: PathBuf) -> Result<PathBuf, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.commands
            .send(SessionCommand::SaveClip { path, reply: reply_tx })
            .map_err(|_| "capture session is not running".to_owned())?;
        reply_rx
            .recv()
            .map_err(|_| "capture session stopped while saving clip".to_owned())?
    }

    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.commands.send(SessionCommand::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn save_from_ring(ring: &Arc<Mutex<ReplayRing>>, path: &Path) -> Result<PathBuf, String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("cannot create output folder: {e}"))?;
    }
    let snap = ring
        .lock()
        .unwrap()
        .snapshot()
        .ok_or_else(|| "no video keyframe buffered yet".to_owned())?;
    mux::save_snapshot_mp4(path, &snap).map_err(|e| format!("MP4 mux failed: {e}"))?;
    Ok(path.to_path_buf())
}

fn run_session(
    config: SessionConfig,
    ready_tx: mpsc::Sender<Result<(SessionInfo, Arc<Mutex<ReplayRing>>), String>>,
    cmd_rx: mpsc::Receiver<SessionCommand>,
    stop: Arc<AtomicBool>,
    on_diag: Arc<dyn Fn(String) + Send + Sync>,
    on_error: Arc<dyn Fn(String) + Send + Sync>,
) {
    let t_start = Instant::now();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
            let _ = ready_tx.send(Err(format!("MFStartup failed: {e}")));
            CoUninitialize();
            return;
        }
    }

    let (hmonitor, monitor) = display::find_monitor(&config.monitor_id);
    let t_d3d = Instant::now();
    let (device, context, adapter_name) = match create_d3d11_device_for_monitor(hmonitor) {
        Ok(v) => v,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("D3D11CreateDevice failed: {e}")));
            unsafe {
                let _ = MFShutdown();
                CoUninitialize();
            }
            return;
        }
    };
    let d3d_ms = t_d3d.elapsed().as_secs_f64() * 1000.0;

    let fps = config.fps.max(1);
    let t_cap = Instant::now();
    let mut source = match CaptureSource::open(&device, &context, hmonitor, fps, config.cursor, config.method, &|msg| on_diag(msg)) {
        Ok(s) => s,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("CaptureSource::open failed: {e}")));
            unsafe {
                let _ = MFShutdown();
                CoUninitialize();
            }
            return;
        }
    };
    let capture_ms = t_cap.elapsed().as_secs_f64() * 1000.0;
    let capture_backend = source.backend_name().to_owned();
    let (src_w, src_h) = source.size();
    let (dst_w, dst_h) = (src_w & !1, src_h & !1);

    let mut converter = match GpuConverter::new(&device, &context, src_w, src_h, dst_w, dst_h, fps) {
        Ok(c) => c,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("GpuConverter::new failed: {e}")));
            unsafe {
                let _ = MFShutdown();
                CoUninitialize();
            }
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
            bitrate_bps: config.bitrate_kbps.max(1_000) * 1000,
            codec: config.codec,
        },
    ) {
        Ok(e) => e,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("VideoEncoder::new failed: {e}")));
            unsafe {
                let _ = MFShutdown();
                CoUninitialize();
            }
            return;
        }
    };
    let encoder_ms = t_enc.elapsed().as_secs_f64() * 1000.0;

    let ring = match ReplayRing::new(config.storage, config.replay_secs.max(5), 2, &config.temp_dir) {
        Ok(r) => Arc::new(Mutex::new(r)),
        Err(e) => {
            let _ = ready_tx.send(Err(format!("ReplayRing::new failed: {e}")));
            unsafe {
                let _ = MFShutdown();
                CoUninitialize();
            }
            return;
        }
    };

    let enc_hevc = encoder.hevc;
    let enc_bitrate = encoder.bitrate_bps;
    let info = SessionInfo {
        capture_backend: capture_backend.clone(),
        adapter_name: adapter_name.clone(),
        encoder_name: encoder.name.clone(),
        encoder_hardware: encoder.hardware,
        codec_actual: if enc_hevc { "hevc".into() } else { "h264".into() },
        monitor: monitor.clone(),
    };
    on_diag(format!(
        "native-win started: backend={capture_backend} adapter='{adapter_name}' encoder='{}' hw={} \
         monitor='{}' ({}x{}@{}Hz) storage={:?} replay_secs={} d3d={d3d_ms:.1}ms capture={capture_ms:.1}ms encoder={encoder_ms:.1}ms",
        info.encoder_name, info.encoder_hardware, monitor.name, monitor.width, monitor.height, monitor.refresh_hz, config.storage, config.replay_secs
    ));

    let audio_ring = ring.clone();
    let audio_stop = stop.clone();
    let audio_diag = on_diag.clone();
    let sys_audio = config.system_audio;
    let mic_audio = config.mic_audio;
    let audio_thread = thread::Builder::new()
        .name("engine-win-audio".into())
        .spawn(move || {
            audio::run_audio_capture(audio_ring, sys_audio, mic_audio, audio_stop, move |msg| {
                audio_diag(format!("audio: {msg}"));
            });
        })
        .ok();

    if ready_tx.send(Ok((info, ring.clone()))).is_err() {
        stop.store(true, Ordering::Relaxed);
        if let Some(t) = audio_thread {
            let _ = t.join();
        }
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
        return;
    }

    let timer = unsafe {
        CreateWaitableTimerExW(
            None,
            None,
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            TIMER_ALL_ACCESS.0,
        )
    }
    .ok();

    let wall_start = qpc_now();
    let mut frame_idx = 0i64;
    let mut have_format = false;
    let mut is_new = false;
    let mut logged_first = false;

    while !stop.load(Ordering::Relaxed) {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                SessionCommand::SaveClip { path, reply } => {
                    let ring_ref = ring.clone();
                    let _ = reply.send(save_from_ring(&ring_ref, &path));
                }
                SessionCommand::SetReplaySecs(secs) => {
                    ring.lock().unwrap().set_replay_secs(secs);
                }
                SessionCommand::Stop => {
                    stop.store(true, Ordering::Relaxed);
                }
            }
        }
        if stop.load(Ordering::Relaxed) {
            break;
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
            thread::sleep(Duration::from_millis(16));
        }

        match source.next() {
            Ok((NextFrame::New, Some(tex))) => {
                if let Err(e) = converter.set_input(&tex) {
                    on_error(format!("converter.set_input failed: {e}"));
                    break;
                }
                is_new = true;
            }
            Ok((NextFrame::Changed, _)) => {
                on_error("capture-source-lost: display mode or size changed".into());
                break;
            }
            Ok(_) => {}
            Err(e) => {
                on_error(format!("capture-source-lost: {e}"));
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
                if !logged_first {
                    logged_first = true;
                    on_diag(format!(
                        "native-win first keyframe: {:.1}ms",
                        t_start.elapsed().as_secs_f64() * 1000.0
                    ));
                }
            }
            guard.push_video(pkt);
        }) {
            on_error(format!("encoder.poll failed: {e}"));
            break;
        }

        if converter.has_input() {
            if let Err(e) = encoder.encode(&converter, is_new, pts - SECOND / fps as i64) {
                on_error(format!("encoder.encode failed: {e}"));
                break;
            }
            is_new = false;
        }
    }

    stop.store(true, Ordering::Relaxed);
    if let Some(t) = audio_thread {
        let _ = t.join();
    }
    drop(ring);
    drop(encoder);
    drop(converter);
    drop(source);
    if let Some(t) = timer {
        unsafe {
            let _ = CloseHandle(t);
        }
    }
    let _ = std::fs::remove_dir(&config.temp_dir);
    unsafe {
        let _ = MFShutdown();
        CoUninitialize();
    }
}
