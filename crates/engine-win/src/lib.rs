//! Headless native Windows capture engine for Shadowless.
//!
//! Architecture:
//! - `display`: multi-monitor enumeration via `QueryDisplayConfig` + `EnumDisplayMonitors`.
//! - `capture`: zero-copy DXGI Desktop Duplication + WGC fallback (borderless when Windows allows it)
//!   with GPU HLSL cursor compositing (zero yellow border on Win10).
//! - `encode`: zero-copy GPU `BGRA -> NV12` (`ID3D11VideoProcessor`) + Media Foundation HW MFT
//!   (H.264/HEVC on NVIDIA, AMD, Intel) with software MFT fallback.
//! - `ring`: compressed replay buffer in temporary disk segments (default, low RAM) or RAM, with
//!   immediate `set_replay_secs` pruning on live changes.
//! - `audio`: WASAPI loopback (system) + microphone capture on the shared QPC clock, structured for
//!   future `PROCESS_LOOPBACK` stems and `crates/dfn-capi` (`DeepFilterNet3`).
//! - `mux`: `IMFSinkWriter` MP4 writer with direct video stream-copy and independent AAC tracks.
//! - `recorder`: recordings, written to fragmented MP4 while they happen.
//!
//! Certain WinRT/Media Foundation/DXGI HLSL cursor patterns are adapted from `kleo6647/Crust` (MIT).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub mod display;
pub mod recovery;
pub mod ring;

#[cfg(windows)]
pub mod audio;
#[cfg(windows)]
pub mod capture;
#[cfg(windows)]
pub mod encode;
#[cfg(windows)]
pub mod mux;
#[cfg(windows)]
pub mod recorder;
#[cfg(windows)]
pub mod session;

/// Enables `PER_MONITOR_AWARE_V2` DPI awareness for the current process so monitor
/// enumeration and DXGI coordinates reflect native physical pixels.
#[cfg(windows)]
pub fn enable_per_monitor_dpi_awareness() {
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// No-op on non-Windows hosts.
#[cfg(not(windows))]
pub fn enable_per_monitor_dpi_awareness() {}

/// Common monotonic clock unit: 100 ns ticks (10_000_000 ticks = 1 second).
pub const SECOND: i64 = 10_000_000;

/// Returns a monotonic timestamp in 100 ns units using `QueryPerformanceCounter` on Windows.
#[cfg(windows)]
pub fn qpc_now() -> i64 {
    use std::sync::OnceLock;
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

    static FREQ: OnceLock<i64> = OnceLock::new();
    let freq = *FREQ.get_or_init(|| {
        let mut f = 0i64;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut f);
        }
        f.max(1)
    });
    let mut now = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut now);
    }
    ((now as i128) * (SECOND as i128) / (freq as i128)) as i64
}

/// Monotonic fallback on non-Windows hosts so cross-platform unit tests run identically.
#[cfg(not(windows))]
pub fn qpc_now() -> i64 {
    use std::sync::OnceLock;
    use std::time::Instant;

    static START: OnceLock<Instant> = OnceLock::new();
    let start = *START.get_or_init(Instant::now);
    let nanos = start.elapsed().as_nanos();
    (nanos / 100) as i64
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CaptureMethod {
    #[default]
    Auto,
    Wgc,
    Dxgi,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ReplayStorage {
    #[default]
    Disk,
    Ram,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    #[default]
    H264,
    Hevc,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineConfig {
    /// Persistent monitor ID from `display::list_monitors()`, or empty for primary monitor.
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
    pub output_dir: PathBuf,
    pub temp_dir: PathBuf,
}

impl Default for EngineConfig {
    fn default() -> Self {
        let base = std::env::temp_dir().join("shadowless-engine-win");
        Self {
            monitor_id: String::new(),
            method: CaptureMethod::Auto,
            codec: VideoCodec::H264,
            fps: 60,
            bitrate_kbps: 20_000,
            replay_secs: 120,
            storage: ReplayStorage::Disk,
            cursor: true,
            system_audio: true,
            mic_audio: true,
            output_dir: base.clone(),
            temp_dir: base,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EngineStats {
    pub capture_backend: String,
    pub encoder_name: String,
    pub encoder_hardware: bool,
    pub codec_actual: String,
    pub monitor: display::MonitorInfo,
    pub first_frame_ms: f64,
    pub frames_encoded: u64,
    pub frames_dropped: u64,
    pub working_set_mb: f64,
    pub private_bytes_mb: f64,
    pub cpu_percent_total: f64,
}
