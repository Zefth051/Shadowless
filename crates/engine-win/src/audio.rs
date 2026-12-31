//! WASAPI multi-track audio capture synchronized to the shared QPC clock.
//!
//! Track 0: System loopback (`eRender` + `AUDCLNT_STREAMFLAGS_LOOPBACK`).
//! Track 1: Microphone (`eCapture`).
//! Interfaces are intentionally shaped to add `ProcessLoopback(pid)` (Game/Chat/Music stems)
//! and an optional `MicProcessor` (`crates/dfn-capi` DeepFilterNet3) in `v0.1.1`.

use crate::ring::{AudioPacket, ReplayRing};
use crate::{qpc_now, SECOND};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::core::Result;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
};

pub const SAMPLE_RATE: i64 = 48_000;
pub const CHANNELS: u16 = 2;
pub const BLOCK_ALIGN: i64 = 4; // stereo S16LE

const DRIFT_TOLERANCE: i64 = SECOND / 25; // 40 ms

/// Describes the capture source for one independent audio track.
#[derive(Debug, Clone)]
pub enum AudioTrackSource {
    DefaultSystemLoopback,
    DefaultMicrophone,
    /// Reserved for `v0.1.1` per-app stems (`AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`).
    #[allow(dead_code)]
    ProcessLoopback(u32),
}

/// Optional in-place microphone processor hook (e.g. `DeepFilterNet3` from `crates/dfn-capi`).
pub trait MicProcessor: Send {
    fn process_s16le_stereo(&mut self, pcm: &mut [u8]);
}

#[derive(Default)]
struct TimestampOffset(i64);

impl TimestampOffset {
    fn fix(&mut self, ts: i64, frames: i64, now: i64) -> i64 {
        let excess = ts + frames * SECOND / SAMPLE_RATE - now;
        self.0 = self.0.max(excess);
        ts - self.0
    }
}

struct Timeline {
    start: i64,
    frames: i64,
}

impl Timeline {
    fn next_pts(&self) -> i64 {
        self.start + self.frames * SECOND / SAMPLE_RATE
    }

    fn emit(&mut self, data: &[u8], out: &mut impl FnMut(AudioPacket)) {
        if data.is_empty() {
            return;
        }
        out(AudioPacket {
            pts: self.next_pts(),
            data: data.into(),
        });
        self.frames += data.len() as i64 / BLOCK_ALIGN;
    }

    fn silence_until(&mut self, target_pts: i64, out: &mut impl FnMut(AudioPacket)) {
        let gap = target_pts - self.next_pts();
        if gap > 5 * SECOND {
            // System slept or restarted — snap timeline forward cleanly.
            *self = Self {
                start: target_pts,
                frames: 0,
            };
        } else if gap > 0 {
            let bytes = ((gap * SAMPLE_RATE / SECOND) * BLOCK_ALIGN) as usize;
            if bytes > 0 {
                self.emit(&vec![0u8; bytes], out);
            }
        }
    }

    fn push(&mut self, ts: i64, pcm: &[u8], out: &mut impl FnMut(AudioPacket)) {
        let gap = ts - self.next_pts();
        if gap > DRIFT_TOLERANCE {
            self.silence_until(ts, out);
        }
        let skip = if gap < -DRIFT_TOLERANCE {
            ((-gap * SAMPLE_RATE / SECOND) * BLOCK_ALIGN) as usize
        } else {
            0
        };
        if skip < pcm.len() {
            self.emit(&pcm[skip..], out);
        }
    }

    fn fill_idle(&mut self, now: i64, out: &mut impl FnMut(AudioPacket)) {
        if now - self.next_pts() > SECOND / 5 {
            self.silence_until(now - SECOND / 10, out);
        }
    }
}

struct WasapiTrack {
    flow: EDataFlow,
    enabled: bool,
    timeline: Timeline,
    device: Option<WasapiDevice>,
    offset: TimestampOffset,
    last_error: String,
    polls: u32,
}

struct WasapiDevice {
    client: IAudioClient,
    capture: IAudioCaptureClient,
}

impl WasapiDevice {
    fn open(enumerator: &IMMDeviceEnumerator, flow: EDataFlow) -> Result<Self> {
        unsafe {
            let dev = enumerator.GetDefaultAudioEndpoint(flow, eConsole)?;
            let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
            let format = WAVEFORMATEX {
                wFormatTag: 1, // WAVE_FORMAT_PCM
                nChannels: CHANNELS,
                nSamplesPerSec: SAMPLE_RATE as u32,
                nAvgBytesPerSec: (SAMPLE_RATE * BLOCK_ALIGN) as u32,
                nBlockAlign: BLOCK_ALIGN as u16,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            let loopback = if flow == eRender {
                AUDCLNT_STREAMFLAGS_LOOPBACK
            } else {
                0
            };
            let flags = loopback
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, SECOND, 0, &format, None)?;
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(Self { client, capture })
        }
    }
}

impl Drop for WasapiDevice {
    fn drop(&mut self) {
        let _ = unsafe { self.client.Stop() };
    }
}

impl WasapiTrack {
    fn new(flow: EDataFlow, enabled: bool, start_pts: i64) -> Self {
        Self {
            flow,
            enabled,
            timeline: Timeline {
                start: start_pts,
                frames: 0,
            },
            device: None,
            offset: TimestampOffset::default(),
            last_error: String::new(),
            polls: 0,
        }
    }

    fn poll(
        &mut self,
        enumerator: Option<&IMMDeviceEnumerator>,
        mut on_packet: impl FnMut(AudioPacket),
    ) -> Option<String> {
        if !self.enabled {
            self.timeline.fill_idle(qpc_now(), &mut on_packet);
            return None;
        }
        let res = self.read(enumerator, &mut on_packet);
        self.timeline.fill_idle(qpc_now(), &mut on_packet);
        let err = res.err()?.message();
        self.device = None;
        if err == self.last_error {
            return None;
        }
        self.last_error.clone_from(&err);
        Some(err)
    }

    fn read(
        &mut self,
        enumerator: Option<&IMMDeviceEnumerator>,
        on_packet: &mut impl FnMut(AudioPacket),
    ) -> Result<()> {
        if self.device.is_none() && self.polls % 10 == 0 {
            if let Some(en) = enumerator {
                self.device = Some(WasapiDevice::open(en, self.flow)?);
            }
        }
        self.polls = self.polls.wrapping_add(1);
        let Some(dev) = &self.device else {
            return Ok(());
        };
        unsafe {
            while dev.capture.GetNextPacketSize()? > 0 {
                let (mut ptr, mut frames, mut flags, mut qpc_ts) =
                    (std::ptr::null_mut(), 0u32, 0u32, 0u64);
                dev.capture
                    .GetBuffer(&mut ptr, &mut frames, &mut flags, None, Some(&mut qpc_ts))?;
                let byte_len = frames as usize * BLOCK_ALIGN as usize;
                let ts = if (flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32) != 0 {
                    self.timeline.next_pts()
                } else {
                    self.offset.fix(qpc_ts as i64, frames as i64, qpc_now())
                };
                if (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 {
                    let silence = vec![0u8; byte_len];
                    self.timeline.push(ts, &silence, on_packet);
                } else {
                    let slice = std::slice::from_raw_parts(ptr, byte_len);
                    self.timeline.push(ts, slice, on_packet);
                }
                dev.capture.ReleaseBuffer(frames)?;
            }
        }
        Ok(())
    }
}

/// Runs WASAPI capture for Track 0 (system loopback) and Track 1 (microphone) until `stop` is set.
pub fn run_audio_capture(
    ring: Arc<Mutex<ReplayRing>>,
    system_enabled: bool,
    mic_enabled: bool,
    stop: Arc<AtomicBool>,
    log: impl Fn(&str),
) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let enumerator: Option<IMMDeviceEnumerator> =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok();

    let start = qpc_now();
    let mut sys_track = WasapiTrack::new(eRender, system_enabled, start);
    let mut mic_track = WasapiTrack::new(eCapture, mic_enabled, start);

    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(20));
        let mut sys_pkts = Vec::new();
        let mut mic_pkts = Vec::new();
        if let Some(err) = sys_track.poll(enumerator.as_ref(), |p| sys_pkts.push(p)) {
            log(&format!("WASAPI system audio: {err}"));
        }
        if let Some(err) = mic_track.poll(enumerator.as_ref(), |p| mic_pkts.push(p)) {
            log(&format!("WASAPI mic audio: {err}"));
        }
        if !sys_pkts.is_empty() || !mic_pkts.is_empty() {
            let mut guard = ring.lock().unwrap();
            for p in sys_pkts {
                guard.push_audio(0, p);
            }
            for p in mic_pkts {
                guard.push_audio(1, p);
            }
        }
    }

    drop(sys_track);
    drop(mic_track);
    unsafe {
        CoUninitialize();
    }
}
