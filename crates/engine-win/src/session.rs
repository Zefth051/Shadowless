//! High-level capture session wrapping `display`, `capture`, `encode`, `audio`, `ring`, and `mux`.
//!
//! Keeps all COM / Media Foundation / D3D11 / Win32 calls inside `shadowless-engine-win` so
//! `shadowless-core` stays free of duplicated platform glue.
//!
//! A display mode change or a lost GPU device does not end the session: see `recovery`. The output keeps
//! the resolution it started with, so the buffered replay stays valid.

use crate::audio::{self, AudioSettings};
use crate::capture::{describe, list_adapters, open_monitor, windows_build, CaptureSource, NextFrame, Opened};
use crate::display::{self, MonitorInfo};
use crate::encode::{extract_parameter_sets, is_idr, output_size, EncoderSettings, GpuConverter, VideoEncoder};
use crate::mux;
use crate::pacing::{Pacing, Stage};
use crate::priority::{raise_gpu_priority, CaptureThread};
use crate::recorder::{Recorded, Recorder};
use crate::recovery::{Failure, Level, Recovery, Step};
use crate::ring::{ReplayRing, Snapshot, VideoFormat, PART_GAP};
use crate::{qpc_now, CaptureMethod, ReplayStorage, VideoCodec, SECOND};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, Once};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, E_ACCESSDENIED, HANDLE};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext};
use windows::Win32::Media::MediaFoundation::{MFShutdown, MFStartup, MFSTARTUP_FULL, MF_VERSION};
use windows::Win32::System::Com::{CoIncrementMTAUsage, CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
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
    /// 0 is Auto: it follows the size of the video.
    pub bitrate_kbps: u32,
    /// Largest size of the video; `None` keeps the source's.
    pub max_size: Option<(u32, u32)>,
    pub replay_secs: u32,
    pub storage: ReplayStorage,
    pub cursor: bool,
    /// What the capture starts with; `CaptureSession::set_audio` changes it.
    pub audio: AudioSettings,
    pub temp_dir: PathBuf,
    /// Write everything to this MP4 as it happens, instead of keeping a replay to save.
    pub record_to: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub capture_backend: String,
    pub adapter_name: String,
    pub encoder_name: String,
    pub encoder_hardware: bool,
    pub codec_actual: String,
    pub monitor: MonitorInfo,
    /// Size of the video, which is not always the monitor's.
    pub width: u32,
    pub height: u32,
    pub bitrate_kbps: u32,
}

/// Why `save_clip` wrote no file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveError {
    /// The capture thread has ended, so there is no buffer left to save.
    NotRunning,
    Failed(String),
}

enum SessionCommand {
    SaveClip {
        path: PathBuf,
        reply: mpsc::Sender<Result<PathBuf, String>>,
    },
    SetReplaySecs(u32),
    Stop,
    #[cfg(test)]
    Inject(Level),
    #[cfg(test)]
    Panic,
}

type Callback = Arc<dyn Fn(String) + Send + Sync>;
const ENCODER_POLL: i64 = SECOND / 1000;
/// Longest time a save waits for its last frames and sound. A source that is silent or off is up to 220 ms behind.
const SAVE_WAIT: Duration = Duration::from_millis(400);
/// Empty for a replay, and once the recording is finished.
type RecorderSlot = Arc<Mutex<Option<Recorder>>>;
type Ready = mpsc::Sender<Result<(SessionInfo, Arc<Mutex<ReplayRing>>), String>>;

pub struct CaptureSession {
    pub info: SessionInfo,
    ring: Arc<Mutex<ReplayRing>>,
    audio: Arc<Mutex<AudioSettings>>,
    commands: mpsc::Sender<SessionCommand>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    recorder: RecorderSlot,
    /// Why the recording failed, for a `stop` that arrives before `on_error` is handled.
    failure: Arc<Mutex<Option<String>>>,
}

fn finish_recording(slot: &RecorderSlot) -> Option<Recorded> {
    let recorder = slot.lock().unwrap().take();
    recorder.map(Recorder::finish)
}

impl CaptureSession {
    /// `on_warning`: something the user should know, while capture goes on.
    /// If a recording fails, `on_saved` gets the files it left before `on_error` is called.
    pub fn start(
        config: SessionConfig,
        on_diag: impl Fn(String) + Send + Sync + 'static,
        on_warning: impl Fn(String) + Send + Sync + 'static,
        on_saved: impl Fn(PathBuf) + Send + Sync + 'static,
        on_error: impl Fn(String) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        crate::enable_per_monitor_dpi_awareness();
        let (ready_tx, ready_rx): (Ready, _) = mpsc::channel();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let recorder = RecorderSlot::default();
        let slot = recorder.clone();
        let failure = Arc::new(Mutex::new(None));
        let failed = failure.clone();
        let on_diag: Callback = Arc::new(on_diag);
        let on_warning: Callback = Arc::new(on_warning);
        let on_error: Callback = Arc::new(move |mut reason| {
            if let Some(Recorded { files, error }) = finish_recording(&slot) {
                files.into_iter().for_each(&on_saved);
                if let Some(error) = error {
                    reason = format!("{reason}: {error}");
                }
                *failed.lock().unwrap() = Some(reason.clone());
            }
            on_error(reason);
        });
        let slot = recorder.clone();
        let audio = Arc::new(Mutex::new(config.audio.clone()));
        let live_audio = audio.clone();

        let worker = thread::Builder::new()
            .name("engine-win-capture".into())
            .spawn(move || {
                let started = AtomicBool::new(false);
                report_panic(&started, &stop_flag, &on_error, || {
                    run_session(config, live_audio, ready_tx, cmd_rx, &started, &stop_flag, &slot, &on_diag, &on_warning, &on_error)
                });
            })
            .map_err(|e| format!("failed to spawn capture thread: {e}"))?;

        let (info, ring) = ready_rx
            .recv()
            .map_err(|_| "capture thread exited before initializing".to_owned())??;

        Ok(Self {
            info,
            ring,
            audio,
            commands: cmd_tx,
            stop,
            worker: Some(worker),
            recorder,
            failure,
        })
    }

    pub fn set_replay_secs(&self, secs: u32) {
        // Poisoned only if the capture thread panicked, which is reported through `on_error`.
        if let Ok(mut ring) = self.ring.lock() {
            ring.set_replay_secs(secs);
        }
        let _ = self.commands.send(SessionCommand::SetReplaySecs(secs));
    }

    /// Levels, mute and devices of the running capture, from the next packet on. `enabled` stays as it started.
    pub fn set_audio(&self, audio: AudioSettings) {
        *self.audio.lock().unwrap_or_else(|e| e.into_inner()) = audio;
    }

    pub fn save_clip(&self, path: PathBuf) -> Result<PathBuf, SaveError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.commands
            .send(SessionCommand::SaveClip { path, reply: reply_tx })
            .map_err(|_| SaveError::NotRunning)?;
        reply_rx
            .recv()
            .map_err(|_| SaveError::NotRunning)?
            .map_err(SaveError::Failed)
    }

    /// Returns what a recording wrote; `None` for a replay. After a failure, only the error: `on_saved` got the files.
    pub fn stop(mut self) -> Option<Recorded> {
        self.stop_inner()
    }

    fn stop_inner(&mut self) -> Option<Recorded> {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.commands.send(SessionCommand::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        // After the capture and audio threads, so their last packets are in the file.
        finish_recording(&self.recorder).or_else(|| {
            let error = self.failure.lock().unwrap().take()?;
            Some(Recorded { files: Vec::new(), error: Some(error) })
        })
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

/// The encoder and the audio devices are behind: waits for what belongs to the clip up to `asked`.
fn complete(ring: &Mutex<ReplayRing>, snap: &mut Snapshot, asked: i64) {
    let deadline = Instant::now() + SAVE_WAIT;
    while !ring.lock().unwrap().extend(snap, asked) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
}

fn save_snapshot(snap: Option<Snapshot>, path: &Path) -> Result<PathBuf, String> {
    let snap = snap.ok_or_else(|| "no video keyframe buffered yet".to_owned())?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("cannot create output folder: {e}"))?;
    }
    mux::save_snapshot_mp4(path, &snap).map_err(|e| format!("MP4 mux failed: {e}"))?;
    Ok(path.to_path_buf())
}

/// Runs the capture thread body. A panic is reported like any other fatal error, so Core and the overlay
/// never keep showing a replay that no longer exists. Before `started`, `start` itself returns the error.
fn report_panic(started: &AtomicBool, stop: &AtomicBool, on_error: &Callback, body: impl FnOnce()) {
    if let Err(panic) = catch_unwind(AssertUnwindSafe(body)) {
        stop.store(true, Ordering::Relaxed);
        if started.load(Ordering::Relaxed) {
            let text = panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or("unknown panic");
            on_error(format!("capture thread panicked: {text}"));
        }
    }
}

/// COM and Media Foundation for the current thread. Declared first so it is released last.
pub(crate) struct MediaRuntime;

impl MediaRuntime {
    pub(crate) fn start() -> Result<Self, String> {
        // Without this, the last `CoUninitialize` unloads GraphicsCapture.dll while WGC's own threads are
        // still leaving it, and the process crashes. Kept for the life of the process on purpose.
        static KEEP_MTA: Once = Once::new();
        KEEP_MTA.call_once(|| {
            let _ = unsafe { CoIncrementMTAUsage() };
        });
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
                CoUninitialize();
                return Err(format!("MFStartup failed: {e}"));
            }
        }
        Ok(Self)
    }
}

impl Drop for MediaRuntime {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

/// Stops and joins the audio thread, also while unwinding.
struct AudioThread<'a> {
    stop: &'a AtomicBool,
    handle: Option<JoinHandle<()>>,
}

impl Drop for AudioThread<'_> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct Timer(HANDLE);

impl Drop for Timer {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Fixed for the whole session, whatever the display does.
struct Output {
    width: u32,
    height: u32,
    fps: u32,
}

/// Fields drop in order: everything that uses the device goes before it.
struct Video {
    /// `None` after the encoder or its device was lost.
    encoder: Option<VideoEncoder>,
    converter: GpuConverter,
    /// `None` while capture is lost.
    source: Option<CaptureSource>,
    context: ID3D11DeviceContext,
    device: ID3D11Device,
}

/// Auto is 20 Mbps from 1080p up, and less in proportion below.
fn bitrate_kbps(config: &SessionConfig, out: &Output) -> u32 {
    match config.bitrate_kbps {
        0 => (20_000 * u64::from(out.width * out.height) / (1920 * 1080)).clamp(4_000, 20_000) as u32,
        kbps => kbps.max(1_000),
    }
}

fn open_encoder(device: &ID3D11Device, config: &SessionConfig, out: &Output) -> windows::core::Result<VideoEncoder> {
    VideoEncoder::new(
        device,
        EncoderSettings {
            width: out.width,
            height: out.height,
            fps: out.fps,
            bitrate_bps: bitrate_kbps(config, out) * 1000,
            codec: config.codec,
        },
    )
}

impl Video {
    /// One attempt to capture `monitor_id` again. On error the lost parts stay `None`.
    fn reopen(
        &mut self,
        level: Level,
        method: CaptureMethod,
        monitor_id: &str,
        config: &SessionConfig,
        out: &Output,
        on_diag: &Callback,
    ) -> Result<(), (Failure, String)> {
        let fail = |what: &str, e: windows::core::Error| {
            let kind = if e.code() == E_ACCESSDENIED { Failure::Denied } else { Failure::Other };
            (kind, format!("{what} failed: {}", describe(&e)))
        };
        // Never the primary monitor instead: that would record a screen nobody chose.
        let (hmonitor, _) = display::find_monitor_by_id(monitor_id)
            .ok_or_else(|| (Failure::MonitorMissing, "the monitor is not connected".to_owned()))?;
        let log = |msg: String| on_diag(msg);
        let (device, context, source) = match level {
            Level::Capture => {
                let (device, context) = (self.device.clone(), self.context.clone());
                CaptureSource::open_with(&device, &context, hmonitor, out.fps, config.cursor, method, 1, &log)
                    .map(|source| (device, context, source))
            }
            Level::Device => open_monitor(hmonitor, out.fps, config.cursor, method, 1, &log)
                .map(|opened| {
                    raise_gpu_priority(&opened.device);
                    (opened.device, opened.context, opened.source)
                }),
        }
        .map_err(|e| fail("reopening capture", e))?;
        let (src_w, src_h) = source.size();
        let converter = GpuConverter::new(&device, &context, src_w, src_h, out.width, out.height, out.fps)
            .map_err(|e| fail("GpuConverter::new", e))?;
        if level == Level::Device {
            // Released first: hardware encoders allow few sessions at once.
            self.encoder = None;
            self.encoder = Some(open_encoder(&device, config, out).map_err(|e| fail("VideoEncoder::new", e))?);
        }
        self.converter = converter;
        self.source = Some(source);
        self.context = context;
        self.device = device;
        Ok(())
    }

    /// The level needed after `error`, which a lost device can surface anywhere.
    fn level_for(&self, error: &windows::core::Error, at_least: Level) -> (Level, String) {
        match unsafe { self.device.GetDeviceRemovedReason() } {
            Ok(()) => (at_least, describe(error)),
            Err(reason) => (Level::Device, describe(&reason)),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_session(
    config: SessionConfig,
    live_audio: Arc<Mutex<AudioSettings>>,
    ready_tx: Ready,
    cmd_rx: mpsc::Receiver<SessionCommand>,
    started: &AtomicBool,
    stop: &Arc<AtomicBool>,
    recorder: &RecorderSlot,
    on_diag: &Callback,
    on_warning: &Callback,
    on_error: &Callback,
) {
    let t_start = Instant::now();
    macro_rules! init {
        ($result:expr, $what:literal) => {
            match $result {
                Ok(v) => v,
                Err(e) => {
                    let _ = ready_tx.send(Err(format!(concat!($what, " failed: {}"), e)));
                    return;
                }
            }
        };
    }
    let _runtime = match MediaRuntime::start() {
        Ok(v) => v,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    let (hmonitor, monitor) = display::find_monitor(&config.monitor_id);
    // Before anything can fail, so a report from another PC always has them.
    on_diag(format!("capture starting: windows={} method={:?} monitor='{}'", windows_build(), config.method, monitor.name));
    for adapter in list_adapters(hmonitor) {
        on_diag(format!("adapter {adapter}"));
    }

    let fps = config.fps.max(1);
    let t_cap = Instant::now();
    let Opened { device, context, adapter_name, source } = init!(
        open_monitor(hmonitor, fps, config.cursor, config.method, 3, &|msg| on_diag(msg)),
        "CaptureSource::open"
    );
    let thread = CaptureThread::start();
    on_diag(format!("priority: mmcss={} {}", thread.registered(), raise_gpu_priority(&device)));
    let capture_ms = t_cap.elapsed().as_secs_f64() * 1000.0;
    let capture_backend = source.backend_name().to_owned();
    let mut working_method = source.method();
    let (src_w, src_h) = source.size();
    let size_for = |codec| {
        let (width, height) = output_size(src_w, src_h, codec, config.max_size);
        Output { width, height, fps }
    };
    let mut out = size_for(config.codec);

    let t_enc = Instant::now();
    let mut encoder = open_encoder(&device, &config, &out);
    if encoder.is_err() && config.codec == VideoCodec::Hevc {
        // Without HEVC it falls back to H.264, which needs a smaller size on a very wide screen.
        out = size_for(VideoCodec::H264);
        encoder = open_encoder(&device, &config, &out);
    }
    let encoder = init!(encoder, "VideoEncoder::new");
    let encoder_ms = t_enc.elapsed().as_secs_f64() * 1000.0;

    let converter = init!(
        GpuConverter::new(&device, &context, src_w, src_h, out.width, out.height, fps),
        "GpuConverter::new"
    );

    let ring = Arc::new(Mutex::new(match &config.record_to {
        Some(_) => ReplayRing::for_recording(config.audio.tracks()),
        None => init!(
            ReplayRing::new(config.storage, config.replay_secs.max(5), config.audio.tracks(), &config.temp_dir),
            "ReplayRing::new"
        ),
    }));
    if let Some(path) = &config.record_to {
        *recorder.lock().unwrap() = Some(init!(Recorder::start(ring.clone(), path.clone()), "Recorder::start"));
    }

    let info = SessionInfo {
        capture_backend: capture_backend.clone(),
        adapter_name: adapter_name.clone(),
        encoder_name: encoder.name.clone(),
        encoder_hardware: encoder.hardware,
        codec_actual: if encoder.hevc { "hevc".into() } else { "h264".into() },
        monitor: monitor.clone(),
        width: out.width,
        height: out.height,
        bitrate_kbps: bitrate_kbps(&config, &out),
    };
    let mut video = Video { encoder: Some(encoder), converter, source: Some(source), context, device };
    on_diag(format!(
        "native-win started: backend={capture_backend} adapter='{adapter_name}' encoder='{}' hw={} \
         monitor='{}' ({}x{}@{}Hz) output={}x{} storage={:?} replay_secs={} capture={capture_ms:.1}ms encoder={encoder_ms:.1}ms",
        info.encoder_name, info.encoder_hardware, monitor.name, monitor.width, monitor.height, monitor.refresh_hz, out.width, out.height, config.storage, config.replay_secs
    ));

    let audio_ring = ring.clone();
    let audio_stop = stop.clone();
    let audio_diag = on_diag.clone();
    let audio_warning = on_warning.clone();
    let audio = AudioThread {
        stop,
        handle: thread::Builder::new()
            .name("engine-win-audio".into())
            .spawn(move || {
                let _thread = CaptureThread::start();
                audio::run_audio_capture(
                    audio_ring,
                    live_audio,
                    audio_stop,
                    move |msg| audio_diag(format!("audio: {msg}")),
                    move |msg| audio_warning(msg.into()),
                );
            })
            .ok(),
    };

    started.store(true, Ordering::Relaxed);
    if ready_tx.send(Ok((info, ring.clone()))).is_err() {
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
    .ok()
    .map(Timer);

    let wall_start = qpc_now();
    let mut frame_idx = 0i64;
    let mut recovery: Option<Recovery> = None;
    // The current encoder's first keyframe is in the ring.
    let mut in_stream = false;
    // The current encoder has taken a frame, so it can repeat it without a new input.
    let mut fed = false;
    // The converter holds an image the encoder has not taken yet.
    let mut is_new = false;
    // The encoder has taken an image from the current source.
    let mut source_fed = false;
    let mut logged_first = false;
    let mut last_turn = qpc_now();
    let mut pacing = Pacing::new(fps, wall_start);
    let mut saves: Vec<JoinHandle<()>> = Vec::new();

    while !stop.load(Ordering::Relaxed) {
        let mut lost: Option<(Level, String)> = None;
        let idle = qpc_now() - last_turn;
        last_turn += idle;
        if config.record_to.is_some() && idle > PART_GAP {
            // A new encoder starts a new part, so the file does not hold the hours the PC slept.
            lost = Some((Level::Device, format!("the PC slept for {} s", idle / SECOND)));
        }
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                SessionCommand::SaveClip { path, reply } => {
                    on_diag(pacing.report(qpc_now()));
                    // On its own thread: writing a long replay takes long enough to miss frames.
                    let (asked, mut snap) = (qpc_now(), ring.lock().unwrap().snapshot());
                    let ring = ring.clone();
                    saves.retain(|save| !save.is_finished());
                    let save = thread::Builder::new().name("engine-win-save".into()).spawn(move || {
                        if let Some(snap) = &mut snap {
                            complete(&ring, snap, asked);
                        }
                        drop(ring);
                        let saved = MediaRuntime::start().and_then(|_runtime| save_snapshot(snap, &path));
                        let _ = reply.send(saved);
                    });
                    saves.extend(save);
                }
                SessionCommand::SetReplaySecs(secs) => {
                    ring.lock().unwrap().set_replay_secs(secs);
                }
                SessionCommand::Stop => {
                    stop.store(true, Ordering::Relaxed);
                }
                #[cfg(test)]
                SessionCommand::Inject(level) => lost = Some((level, "injected".into())),
                #[cfg(test)]
                SessionCommand::Panic => panic!("injected"),
            }
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if recorder.lock().unwrap().as_ref().is_some_and(Recorder::failed) {
            on_error("the recording could not be written".into());
            break;
        }

        // Always on the wall clock shared with the audio tracks, so a gap in capture never shifts them.
        let next_idx = (frame_idx + 1).max((qpc_now() - wall_start) * fps as i64 / SECOND);
        pacing.slots(next_idx - frame_idx);
        frame_idx = next_idx;
        let pts = wall_start + frame_idx * SECOND / fps as i64;
        if let Some(Timer(t)) = timer {
            loop {
                let left = pts - qpc_now();
                if left <= 0 {
                    break;
                }
                // An encoder that is behind gets its next frame as soon as it finishes one, not once per frame slot.
                let behind = video.encoder.as_mut().filter(|encoder| encoder.has_queue());
                let step = if behind.is_some() { left.min(ENCODER_POLL) } else { left };
                unsafe {
                    let _ = SetWaitableTimer(t, &-step, 0, None, None, false);
                    let _ = WaitForSingleObject(t, 200);
                }
                if let Some(encoder) = behind {
                    encoder.pump();
                }
            }
        } else {
            thread::sleep(Duration::from_millis(16));
        }

        if lost.is_none() && video.encoder.is_some() {
            // WGC simply stops delivering frames when the device is gone.
            if let Err(e) = unsafe { video.device.GetDeviceRemovedReason() } {
                lost = Some((Level::Device, describe(&e)));
            }
        }

        if let (None, Some(r)) = (&lost, &mut recovery) {
            match r.step(qpc_now(), video.source.is_some()) {
                Step::GiveUp => {
                    on_error(r.final_error());
                    break;
                }
                Step::Wait => {}
                Step::Try(level) => {
                    let method = r.method(config.method, working_method);
                    match video.reopen(level, method, &monitor.id, &config, &out, on_diag) {
                        Ok(()) => {
                            r.opened();
                            is_new = false;
                            source_fed = false;
                            if level == Level::Device {
                                in_stream = false;
                                fed = false;
                            }
                            // Reopening took a while: the next frame needs a current `pts`.
                            continue;
                        }
                        Err((failure, reason)) => {
                            if reason != r.reason {
                                on_diag(format!("recovering: {reason}"));
                            }
                            r.failed(failure, qpc_now());
                            r.reason = reason;
                        }
                    }
                }
            }
        }

        if let (None, Some(source)) = (&lost, &mut video.source) {
            let before = qpc_now();
            let next = source.next();
            pacing.spent(Stage::Acquire, qpc_now() - before);
            match next {
                Ok((NextFrame::New, Some(tex))) => match video.converter.set_input(&tex) {
                    Ok(()) => {
                        pacing.captured();
                        is_new = true;
                    }
                    Err(e) => lost = Some(video.level_for(&e, Level::Capture)),
                },
                Ok((NextFrame::Changed, _)) => {
                    lost = Some((Level::Capture, "display mode changed or access lost".into()));
                }
                Ok(_) => {}
                Err(e) => lost = Some(video.level_for(&e, Level::Capture)),
            }
        }

        if let Some(encoder) = &mut video.encoder {
            let (hevc, bitrate_bps) = (encoder.hevc, encoder.bitrate_bps);
            let mut pushed = false;
            let mut disk_error = None;
            let before = qpc_now();
            let mut result = encoder.poll(|pkt| {
                let mut guard = ring.lock().unwrap();
                if !in_stream {
                    // Packets before the first IDR cannot be decoded after the buffered ones.
                    if !is_idr(&pkt.data, hevc) {
                        return;
                    }
                    let format = VideoFormat {
                        width: out.width,
                        height: out.height,
                        fps,
                        bitrate_bps,
                        hevc,
                        header: extract_parameter_sets(&pkt.data, hevc),
                    };
                    let gap = guard.last_video_pts().map(|last| pkt.pts - last);
                    let Some(kept) = guard.begin_stream(format, &pkt) else {
                        return;
                    };
                    in_stream = true;
                    if !logged_first {
                        logged_first = true;
                        on_diag(format!(
                            "native-win first keyframe: {:.1}ms",
                            t_start.elapsed().as_secs_f64() * 1000.0
                        ));
                    } else {
                        on_diag(format!(
                            "encoder recreated: IDR {:.1}ms after the last buffered frame, replay buffer {}",
                            gap.unwrap_or(0) as f64 / 10_000.0,
                            match (kept, config.record_to.is_some()) {
                                (true, _) => "kept",
                                (false, true) => "continues in a new file",
                                (false, false) => "emptied (different stream headers)",
                            }
                        ));
                    }
                }
                pacing.packet(pkt.pts);
                guard.push_video(pkt);
                disk_error = guard.take_disk_error().or(disk_error.take());
                pushed = true;
            });
            pacing.spent(Stage::Poll, qpc_now() - before);
            if let Some(error) = disk_error {
                on_warning(format!("The replay cannot be written to disk and is using memory instead: {error}"));
            }
            if pushed && source_fed {
                if let Some(r) = recovery.take() {
                    if let Some(source) = &video.source {
                        working_method = source.method();
                        let (w, h) = source.size();
                        on_diag(format!(
                            "capture recovered: {:.0}ms level={:?} backend={} source={w}x{h} output={}x{}",
                            (qpc_now() - r.started) as f64 / 10_000.0,
                            r.level,
                            source.backend_name(),
                            out.width,
                            out.height
                        ));
                    }
                }
            }
            if result.is_ok() && (fed || video.converter.has_input()) {
                let before = qpc_now();
                let taken = encoder.encode(&video.converter, is_new, pts - SECOND / fps as i64);
                pacing.spent(Stage::Convert, qpc_now() - before);
                result = taken.map(|taken| {
                    if !taken {
                        pacing.encoder_busy();
                    } else {
                        pacing.submitted(is_new);
                        fed = true;
                        source_fed |= is_new;
                        is_new = false;
                    }
                });
            }
            if let Err(e) = result {
                lost = Some(video.level_for(&e, Level::Device));
            }
        }

        if let Some((level, reason)) = lost {
            video.source = None;
            source_fed = false;
            if level == Level::Device {
                video.encoder = None;
            }
            on_diag(format!("capture lost, recovering: level={level:?} {reason}"));
            match &mut recovery {
                Some(r) => r.lost_again(level, reason, qpc_now()),
                None => recovery = Some(Recovery::new(level, reason, qpc_now())),
            }
        }
        if let Some(line) = pacing.due(qpc_now()) {
            on_diag(line);
        }
    }
    on_diag(pacing.report(qpc_now()));

    drop(audio);
    // They read the buffer's files.
    for save in saves {
        let _ = save.join();
    }
    drop(ring);
    drop(video);
    let _ = std::fs::remove_dir(&config.temp_dir);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::TrackSettings;

    fn collector() -> (Callback, Arc<Mutex<Vec<String>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = log.clone();
        (Arc::new(move |m| sink.lock().unwrap().push(m)), log)
    }

    #[test]
    fn a_panic_after_start_is_reported_and_stops_the_session() {
        for (started, expected) in [(true, vec!["capture thread panicked: boom 1".to_owned()]), (false, vec![])] {
            let (on_error, log) = collector();
            let stop = AtomicBool::new(false);
            report_panic(&AtomicBool::new(started), &stop, &on_error, || panic!("boom {}", 1));
            assert!(stop.load(Ordering::Relaxed));
            assert_eq!(*log.lock().unwrap(), expected);
        }
    }

    #[test]
    fn auto_bitrate_follows_the_size_of_the_video() {
        let kbps = |chosen, width, height| bitrate_kbps(&config(Path::new(""), CaptureMethod::Auto, None, chosen), &Output { width, height, fps: 60 });
        assert_eq!([kbps(0, 3840, 2160), kbps(0, 1920, 1080), kbps(0, 1280, 720)], [20_000, 20_000, 8_888]);
        assert_eq!([kbps(35_000, 1280, 720), kbps(10_000, 3840, 2160)], [35_000, 10_000]);
    }

    fn config(dir: &Path, method: CaptureMethod, record_to: Option<PathBuf>, bitrate_kbps: u32) -> SessionConfig {
        SessionConfig {
            monitor_id: String::new(),
            method,
            codec: VideoCodec::H264,
            fps: 60,
            bitrate_kbps,
            max_size: None,
            replay_secs: 60,
            storage: ReplayStorage::Ram,
            cursor: true,
            audio: AudioSettings { mic: TrackSettings { enabled: false, ..Default::default() }, ..Default::default() },
            temp_dir: dir.join("ring"),
            record_to,
        }
    }

    fn real_session(dir: &Path, method: CaptureMethod, record_to: Option<PathBuf>) -> (CaptureSession, Arc<Mutex<Vec<String>>>, Arc<Mutex<Vec<String>>>) {
        let config = config(dir, method, record_to, 8_000);
        let ((diag, diags), (error, errors)) = (collector(), collector());
        let (saved, warned) = (error.clone(), error.clone());
        let session = CaptureSession::start(
            config,
            move |m| diag(m),
            move |m| warned(m),
            move |p| saved(format!("saved {}", p.display())),
            move |m| error(m),
        )
        .unwrap();
        (session, diags, errors)
    }

    /// Real GPU, encoder and audio devices. Run with `--ignored`.
    #[test]
    #[ignore]
    fn real_device_rebuild_keeps_the_buffer_and_continues_with_an_idr() {
        let tmp = tempfile::tempdir().unwrap();
        let (session, diags, errors) = real_session(tmp.path(), CaptureMethod::Auto, None);
        thread::sleep(Duration::from_secs(3));
        session.commands.send(SessionCommand::Inject(Level::Device)).unwrap();
        thread::sleep(Duration::from_secs(3));
        session.commands.send(SessionCommand::Inject(Level::Capture)).unwrap();
        thread::sleep(Duration::from_secs(2));
        let snap = session.ring.lock().unwrap().snapshot().unwrap();
        let clip = session.save_clip(tmp.path().join("clip.mp4")).unwrap();
        session.stop();
        let diags = diags.lock().unwrap().join("\n");
        println!("{diags}");
        assert_eq!(*errors.lock().unwrap(), Vec::<String>::new());
        assert!(diags.contains("replay buffer kept"));
        assert_eq!(diags.matches("capture recovered").count(), 2);

        assert!(snap.video.windows(2).all(|w| w[1].pts > w[0].pts));
        let gaps: Vec<i64> = snap.video.windows(2).map(|w| w[1].pts - w[0].pts).collect();
        let cut = (0..gaps.len()).max_by_key(|&i| gaps[i]).unwrap() + 1;
        println!("cut at frame {cut}/{}, gap {:.1}ms", snap.video.len(), gaps[cut - 1] as f64 / 10_000.0);
        let first = snap.video[cut].load().unwrap();
        assert!(first.key && is_idr(&first.data, false));
        let (start, end) = (snap.video[0].pts, snap.video.last().unwrap().pts);
        assert!(end - start > 7 * SECOND);
        for track in &snap.audio_tracks {
            assert!(track.windows(2).all(|w| w[1].pts > w[0].pts && w[1].pts - w[0].pts < SECOND));
            assert!((track.last().unwrap().pts - end).abs() < SECOND / 2);
        }
        assert!(std::fs::metadata(clip).unwrap().len() > 0);
    }

    /// Real capture of a display and a virtual cable chosen by name, so it never uses the ones someone works with:
    /// `SHADOWLESS_TEST_MONITOR`, `SHADOWLESS_TEST_OUTPUT` and `SHADOWLESS_TEST_INPUT`. The clips go to
    /// `SHADOWLESS_TEST_OUT` for ffprobe.
    #[test]
    #[ignore]
    fn real_clip_has_both_devices_in_one_or_two_tracks() {
        let env = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
        let dir = PathBuf::from(env("SHADOWLESS_TEST_OUT"));
        let monitor = display::list_monitors().into_iter().find(|m| m.name.contains(&env("SHADOWLESS_TEST_MONITOR"))).expect("no such monitor");
        let device = |output: bool, name: String| {
            audio::list_devices().unwrap().into_iter().find(|d| d.output == output && d.name.starts_with(&name)).expect("no such device").id
        };
        let (output, input) = (device(true, env("SHADOWLESS_TEST_OUTPUT")), device(false, env("SHADOWLESS_TEST_INPUT")));

        let stop = Arc::new(AtomicBool::new(false));
        let tone = thread::spawn({
            let (output, stop) = (output.clone(), stop.clone());
            move || audio::tests::play_tone(&output, 0.25, &stop)
        });
        for single in [true, false] {
            let mut config = config(&dir, CaptureMethod::Auto, None, 8_000);
            config.monitor_id = monitor.id.clone();
            // The microphone hears the same tone a little later. At half its level it can never cancel it.
            let track = |id: &str, gain| TrackSettings { enabled: true, device: Some(id.to_owned()), gain };
            // The output for calls may be the real one of this PC.
            config.audio = AudioSettings { single, communications: false, system: track(&output, 1.0), mic: track(&input, 0.5), ..Default::default() };
            let ((diag, diags), (error, errors)) = (collector(), collector());
            let warned = error.clone();
            let session = CaptureSession::start(config, move |m| diag(m), move |m| warned(m), |_| {}, move |m| error(m)).unwrap();
            thread::sleep(Duration::from_secs(6));
            let snap = session.ring.lock().unwrap().snapshot().unwrap();
            let clip = dir.join(if single { "single.mp4" } else { "dual.mp4" });
            let _ = std::fs::remove_file(&clip);
            session.save_clip(clip).unwrap();
            session.stop();
            println!("{}", diags.lock().unwrap().join("\n"));
            assert_eq!(*errors.lock().unwrap(), Vec::<String>::new());
            assert_eq!(snap.audio_tracks.len(), if single { 1 } else { 2 });
            // The tone peaks at 8192: half of it in the microphone, and one half more or less in the mix.
            let peaks = if single { vec![4000..12_400] } else { vec![8100..8300, 4000..4200] };
            for (track, expected) in snap.audio_tracks.iter().zip(peaks) {
                let second = &track[track.len() / 2..];
                let peak = second.iter().flat_map(|p| p.data.chunks_exact(2)).map(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs()).max().unwrap();
                println!("single={single} peak={peak}");
                assert!(expected.contains(&peak), "{peak} is not in {expected:?}");
                assert!(track.windows(2).all(|w| w[1].pts > w[0].pts && w[1].pts - w[0].pts < SECOND / 10));
            }
        }
        stop.store(true, Ordering::Relaxed);
        tone.join().unwrap().unwrap();
    }

    /// How much sound is missing between the end of a saved clip and the moment it was asked for, with sources that play, are silent or are off.
    /// Same variables as the test above.
    #[test]
    #[ignore]
    fn real_end_of_a_clip_has_its_sound() {
        let env = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
        let monitor = display::list_monitors().into_iter().find(|m| m.name.contains(&env("SHADOWLESS_TEST_MONITOR"))).expect("no such monitor");
        let device = |output: bool, name: String| {
            audio::list_devices().unwrap().into_iter().find(|d| d.output == output && d.name.starts_with(&name)).expect("no such device").id
        };
        let (output, input) = (device(true, env("SHADOWLESS_TEST_OUTPUT")), device(false, env("SHADOWLESS_TEST_INPUT")));
        let tmp = tempfile::tempdir().unwrap();
        let mut worst = Vec::new();
        for (single, playing, mic) in [(true, true, true), (true, true, false), (true, false, true), (false, true, true), (false, true, false)] {
            let stop = Arc::new(AtomicBool::new(!playing));
            let tone = thread::spawn({
                let (output, stop) = (output.clone(), stop.clone());
                move || audio::tests::play_tone(&output, 0.25, &stop)
            });
            let mut config = config(tmp.path(), CaptureMethod::Auto, None, 8_000);
            config.monitor_id = monitor.id.clone();
            let track = |id: &str, enabled| TrackSettings { enabled, device: Some(id.to_owned()), gain: 1.0 };
            config.audio = AudioSettings { single, communications: false, system: track(&output, true), mic: track(&input, mic), ..Default::default() };
            let (error, errors) = collector();
            let warned = error.clone();
            let session = CaptureSession::start(config, |_| {}, move |m| warned(m), |_| {}, move |m| error(m)).unwrap();
            thread::sleep(Duration::from_secs(3));
            let mut missing = vec![Vec::new(); if single { 1 } else { 2 }];
            for _ in 0..40 {
                let asked = qpc_now();
                let mut snap = session.ring.lock().unwrap().snapshot().unwrap();
                complete(&session.ring, &mut snap, asked);
                let end = asked.max(snap.video.last().unwrap().pts + SECOND / 60);
                for (track, missing) in snap.audio_tracks.iter().zip(&mut missing) {
                    missing.push((end - track.last().unwrap().end()).max(0) as f64 / 10_000.0);
                }
                thread::sleep(Duration::from_millis(47));
            }
            session.stop();
            stop.store(true, Ordering::Relaxed);
            tone.join().unwrap().unwrap();
            assert_eq!(*errors.lock().unwrap(), Vec::<String>::new());
            for (track, missing) in missing.iter().enumerate() {
                let most = missing.iter().copied().fold(0.0, f64::max);
                let mean = missing.iter().sum::<f64>() / missing.len() as f64;
                println!("MISSING single={single} playing={playing} mic={mic} track={track}: mean {mean:.1} ms, most {most:.1} ms");
                worst.push(most);
            }
        }
        assert!(worst.iter().all(|&most| most <= 20.0), "{worst:?}");
    }

    /// A voice with room noise through the virtual cable, without and with noise suppression. The PC track records what is
    /// played, so each microphone track is compared with it. Same variables as the test above.
    #[test]
    #[ignore]
    fn real_noise_suppression_keeps_the_voice_whole() {
        let env = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
        let dir = PathBuf::from(env("SHADOWLESS_TEST_OUT"));
        let monitor = display::list_monitors().into_iter().find(|m| m.name.contains(&env("SHADOWLESS_TEST_MONITOR"))).expect("no such monitor");
        let device = |output: bool, name: String| {
            audio::list_devices().unwrap().into_iter().find(|d| d.output == output && d.name.starts_with(&name)).expect("no such device").id
        };
        let (output, input) = (device(true, env("SHADOWLESS_TEST_OUTPUT")), device(false, env("SHADOWLESS_TEST_INPUT")));
        let stop = Arc::new(AtomicBool::new(false));
        let player = thread::spawn({
            let (output, stop) = (output.clone(), stop.clone());
            let mut room = crate::denoise::tests::noise(1500.0);
            move || audio::tests::play(&output, &stop, |frame| crate::denoise::tests::voice(frame, 16_000.0) + room())
        });
        let rms = crate::denoise::tests::rms;
        for noise_suppression in [false, true] {
            let mut config = config(&dir, CaptureMethod::Auto, None, 8_000);
            config.monitor_id = monitor.id.clone();
            let track = |id: &str| TrackSettings { enabled: true, device: Some(id.to_owned()), gain: 1.0 };
            config.audio = AudioSettings { single: false, communications: false, system: track(&output), mic: track(&input), noise_suppression };
            let ((diag, diags), (error, errors)) = (collector(), collector());
            let warned = error.clone();
            let session = CaptureSession::start(config, move |m| diag(m), move |m| warned(m), |_| {}, move |m| error(m)).unwrap();
            thread::sleep(Duration::from_secs(10));
            let snap = session.ring.lock().unwrap().snapshot().unwrap();
            let clip = dir.join(if noise_suppression { "noise-on.mp4" } else { "noise-off.mp4" });
            let _ = std::fs::remove_file(&clip);
            session.save_clip(clip).unwrap();
            session.stop();
            println!("{}", diags.lock().unwrap().iter().filter(|m| m.starts_with("levels")).cloned().collect::<Vec<_>>().join("\n"));
            assert_eq!(*errors.lock().unwrap(), Vec::<String>::new());

            // Both tracks from the same moment, without the first seconds.
            let from = snap.audio_tracks.iter().map(|t| t[0].pts).max().unwrap() + 3 * SECOND;
            let [pc, mic] = [0, 1].map(|index: usize| {
                let track = &snap.audio_tracks[index];
                let time = |bytes: usize| (bytes / 4) as i64 * SECOND / 48_000;
                assert!(track.windows(2).all(|w| (w[1].pts - w[0].pts - time(w[0].data.len())).abs() < SECOND / 1000), "a gap in track {index}");
                let samples: Vec<f32> = track.iter().flat_map(|p| p.data.chunks_exact(4)).map(|f| f32::from(i16::from_le_bytes([f[0], f[1]]))).collect();
                samples[((from - track[0].pts) * 48_000 / SECOND) as usize..].to_vec()
            });
            // How much later the microphone hears the cable, from 200 ms before to 400 ms after.
            let pc = &pc[9_600..];
            let score = |lag: usize| (0..48_000).step_by(7).map(|i| mic[i + lag] * pc[i]).sum::<f32>();
            let shift = (0..28_800).max_by(|a, b| score(*a).total_cmp(&score(*b))).unwrap();
            let (mic, lag) = (&mic[shift..], shift as i64 - 9_600);
            let blocks: Vec<(f32, f32)> = pc.chunks_exact(960).zip(mic.chunks_exact(960)).map(|(pc, mic)| (rms(pc), rms(mic))).collect();
            let voice: Vec<f32> = blocks.iter().filter(|(pc, _)| *pc > 1500.0).map(|(pc, mic)| mic / pc).collect();
            let pauses: Vec<f32> = blocks.iter().filter(|(pc, _)| *pc < 400.0).map(|(pc, mic)| mic / pc).collect();
            let average = |list: &[f32]| list.iter().sum::<f32>() / list.len() as f32;
            let weakest = voice.iter().copied().fold(f32::MAX, f32::min);
            // A click is a corner that the sound itself does not have.
            let corner = |sound: &[f32]| sound.windows(3).map(|w| (w[0] - 2.0 * w[1] + w[2]).abs()).fold(0.0, f32::max);
            let (heard, played) = (corner(mic), corner(pc));
            println!("noise_suppression={noise_suppression} lag_ms={:.1} voice: blocks={} average={:.2} weakest={weakest:.2} pauses: blocks={} average={:.3} corner={heard:.0} played={played:.0}",
                lag as f32 / 48.0, voice.len(), average(&voice), pauses.len(), average(&pauses));
            assert!(voice.len() > 100 && pauses.len() > 20);
            assert!(average(&voice) > 0.8 && weakest > 0.4, "the voice is cut");
            assert!(heard < played * 1.5, "a click");
            assert!(if noise_suppression { average(&pauses) < 0.3 } else { average(&pauses) > 0.8 });
            // The start of each track moves by some 50 ms from one capture to the next, also without noise suppression.
            // The tests of `denoise` check its exact time.
            assert!(lag.abs() < 4_800, "the voice moved");
        }
        stop.store(true, Ordering::Relaxed);
        player.join().unwrap().unwrap();
    }

    /// Windows used to unload GraphicsCapture.dll under its own threads and crash the whole process.
    #[test]
    #[ignore]
    fn real_wgc_stop_after_a_reopen_does_not_crash() {
        let tmp = tempfile::tempdir().unwrap();
        for _ in 0..5 {
            let (session, diags, errors) = real_session(tmp.path(), CaptureMethod::Wgc, None);
            thread::sleep(Duration::from_millis(600));
            session.commands.send(SessionCommand::Inject(Level::Capture)).unwrap();
            thread::sleep(Duration::from_millis(600));
            session.stop();
            thread::sleep(Duration::from_millis(1000));
            assert!(errors.lock().unwrap().is_empty());
            assert!(diags.lock().unwrap().iter().any(|m| m.starts_with("capture recovered")));
        }
    }

    /// Real GPU, encoder and audio devices. Run with `--ignored`.
    #[test]
    #[ignore]
    fn real_panic_is_reported_at_once_and_save_says_not_running() {
        let tmp = tempfile::tempdir().unwrap();
        let (session, _, errors) = real_session(tmp.path(), CaptureMethod::Auto, None);
        session.commands.send(SessionCommand::Panic).unwrap();
        thread::sleep(Duration::from_secs(1));
        assert_eq!(*errors.lock().unwrap(), vec!["capture thread panicked: injected".to_owned()]);
        assert_eq!(session.save_clip(tmp.path().join("clip.mp4")), Err(SaveError::NotRunning));
        session.set_replay_secs(30);
    }
}
