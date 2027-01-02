//! WASAPI multi-track audio capture synchronized to the shared QPC clock.
//!
//! Track 0: System loopback (`eRender` + `AUDCLNT_STREAMFLAGS_LOOPBACK`).
//! Track 1: Microphone (`eCapture`).
//! [`AudioSettings::single`] mixes both into track 0, and [`AudioSettings::communications`] adds the output for calls to it.
//!
//! Level, mute and device changes reach a running capture through the shared [`AudioSettings`].

use crate::capture::describe;
use crate::denoise::Denoiser;
use crate::mix::Mixer;
use crate::ring::{AudioPacket, ReplayRing};
use crate::{qpc_now, SECOND};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::{Interface, Result, HSTRING};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};

pub const SAMPLE_RATE: i64 = 48_000;
pub const CHANNELS: u16 = 2;
pub const BLOCK_ALIGN: i64 = 4; // stereo S16LE

pub(crate) const DRIFT_TOLERANCE: i64 = SECOND / 25; // 40 ms
const POLL: Duration = Duration::from_millis(20);
/// Polls between two checks of which device should be open (1 s), and between two attempts to open one (200 ms).
const DEVICE_CHECK_POLLS: u32 = 50;
const REOPEN_POLLS: u32 = 10;
const LEVELS_EVERY: Duration = Duration::from_secs(60);
/// The output for calls is closed after this time without sound from any program.
const COMMUNICATIONS_IDLE: Duration = Duration::from_secs(30);
/// Its place in the first mixer, after the PC and the microphone.
const COMMUNICATIONS_INPUT: usize = 2;

#[derive(Debug, Clone, PartialEq)]
pub struct TrackSettings {
    /// Fixed when the capture starts.
    pub enabled: bool,
    /// Endpoint id; `None` follows the Windows default.
    pub device: Option<String>,
    /// Linear gain; 0 is muted.
    pub gain: f32,
}

impl Default for TrackSettings {
    fn default() -> Self {
        Self { enabled: true, device: None, gain: 1.0 }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioSettings {
    pub system: TrackSettings,
    pub mic: TrackSettings,
    /// Both in one track instead of one each. Fixed when the capture starts.
    pub single: bool,
    /// Adds the output Windows uses for calls to the PC audio when it is another device.
    pub communications: bool,
    /// Removes noise from the microphone. Fixed when the capture starts.
    pub noise_suppression: bool,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self { system: TrackSettings::default(), mic: TrackSettings::default(), single: false, communications: true, noise_suppression: false }
    }
}

impl AudioSettings {
    /// How many audio tracks the clip has.
    pub fn tracks(&self) -> usize {
        if self.single { 1 } else { 2 }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDevice {
    pub id: String,
    /// Unique within its kind.
    pub name: String,
    /// An output is recorded through loopback; otherwise it is a microphone or line input.
    pub output: bool,
}

/// COM for the current thread.
struct Com(bool);

impl Com {
    fn start() -> Self {
        Self(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn endpoint_id(device: &IMMDevice) -> Result<String> {
    unsafe {
        let id = device.GetId()?;
        let text = id.to_string();
        CoTaskMemFree(Some(id.0 as _));
        Ok(text?)
    }
}

fn is_active(enumerator: &IMMDeviceEnumerator, id: &str) -> bool {
    unsafe { enumerator.GetDevice(&HSTRING::from(id)).and_then(|device| device.GetState()) }
        .is_ok_and(|state| state == DEVICE_STATE_ACTIVE)
}

/// The connected audio devices, outputs first.
pub fn list_devices() -> Result<Vec<AudioDevice>> {
    let _com = Com::start();
    let mut devices: Vec<AudioDevice> = Vec::new();
    unsafe {
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        for (flow, output) in [(eRender, true), (eCapture, false)] {
            let endpoints = enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
            for index in 0..endpoints.GetCount()? {
                // One device that goes away meanwhile must not hide the others.
                let Ok(device) = endpoints.Item(index) else { continue };
                let Ok(id) = endpoint_id(&device) else { continue };
                let name = device
                    .OpenPropertyStore(STGM_READ)
                    .and_then(|store| store.GetValue(&PKEY_Device_FriendlyName))
                    .map(|name| name.to_string())
                    .unwrap_or_default();
                let name = if name.is_empty() { id.clone() } else { name };
                let taken = |name: &str| devices.iter().any(|d| d.output == output && d.name == name);
                let unique = std::iter::once(name.clone())
                    .chain((2..).map(|n| format!("{name} ({n})")))
                    .find(|name| !taken(name))
                    .unwrap_or_default();
                devices.push(AudioDevice { id, name: unique, output });
            }
        }
    }
    Ok(devices)
}

/// Applies a gain that moves from `from` to `to` over the packet, so a change does not click.
fn apply_gain(pcm: &mut [u8], from: f32, to: f32) {
    if from == 1.0 && to == 1.0 {
        return;
    }
    let frames = (pcm.len() / BLOCK_ALIGN as usize) as f32;
    for (i, frame) in pcm.chunks_exact_mut(BLOCK_ALIGN as usize).enumerate() {
        let gain = from + (to - from) * (i + 1) as f32 / frames;
        for sample in frame.chunks_exact_mut(2) {
            let value = i16::from_le_bytes([sample[0], sample[1]]) as f32 * gain;
            // A float cast saturates, so a boost clips instead of wrapping around.
            sample.copy_from_slice(&(value.round() as i16).to_le_bytes());
        }
    }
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
    /// Frames left out because they came too late, and silent frames put in, for the support report.
    skipped: i64,
    silent: i64,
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
            (self.start, self.frames) = (target_pts, 0);
        } else if gap > 0 {
            let bytes = ((gap * SAMPLE_RATE / SECOND) * BLOCK_ALIGN) as usize;
            if bytes > 0 {
                self.silent += bytes as i64 / BLOCK_ALIGN;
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
        self.skipped += skip.min(pcm.len()) as i64 / BLOCK_ALIGN;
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

/// What a track has received since the capture started, for the support report.
#[derive(Default)]
struct Levels {
    peak: u16,
    squares: f64,
    samples: u64,
    /// Samples at the limit after the gain.
    clipped: u64,
    discontinuities: u32,
}

impl Levels {
    fn samples(pcm: &[u8]) -> impl Iterator<Item = i16> + '_ {
        pcm.chunks_exact(2).map(|sample| i16::from_le_bytes([sample[0], sample[1]]))
    }

    /// `pcm` as Windows delivered it.
    fn received(&mut self, pcm: &[u8]) {
        for sample in Self::samples(pcm) {
            self.peak = self.peak.max(sample.unsigned_abs());
            self.squares += f64::from(sample).powi(2);
            self.samples += 1;
        }
    }

    /// `pcm` after the gain.
    fn recorded(&mut self, pcm: &[u8]) {
        self.clipped += Self::samples(pcm).filter(|s| matches!(*s, i16::MIN | i16::MAX)).count() as u64;
    }

    fn describe(&self, timeline: &Timeline) -> String {
        // -99 is digital silence.
        let db = |level: f64| (20.0 * (level / 32768.0).log10()).max(-99.0);
        let ms = |frames: i64| frames * 1000 / SAMPLE_RATE;
        format!(
            "seconds={} peak_db={:.1} rms_db={:.1} clipped={} discontinuities={} skipped_ms={} silent_ms={}",
            self.samples / (SAMPLE_RATE as u64 * u64::from(CHANNELS)),
            db(f64::from(self.peak)),
            db((self.squares / self.samples.max(1) as f64).sqrt()),
            self.clipped,
            self.discontinuities,
            ms(timeline.skipped),
            ms(timeline.silent),
        )
    }
}

struct WasapiTrack {
    flow: EDataFlow,
    settings: TrackSettings,
    /// Gain the last packet ended with.
    gain: f32,
    timeline: Timeline,
    device: Option<WasapiDevice>,
    /// The chosen device is not connected or cannot be opened, so the Windows default is recorded.
    fell_back: bool,
    offset: TimestampOffset,
    last_error: String,
    polls: u32,
    levels: Levels,
    denoiser: Option<Denoiser>,
}

/// The format the device works in and what kind of device it is, without its name.
fn device_facts(dev: &IMMDevice, client: &IAudioClient) -> String {
    let form = unsafe { dev.OpenPropertyStore(STGM_READ).and_then(|store| store.GetValue(&PKEY_AudioEndpoint_FormFactor)) }
        .ok()
        .and_then(|value| u32::try_from(&value).ok());
    let form = match form.map(|form| EndpointFormFactor(form as i32)) {
        Some(Speakers) => "speakers",
        Some(Headphones) => "headphones",
        Some(Headset) => "headset",
        Some(Handset) => "handset",
        Some(Microphone) => "microphone",
        Some(LineLevel) => "line",
        Some(SPDIF | DigitalAudioDisplayDevice | UnknownDigitalPassthrough) => "digital",
        _ => "other",
    };
    let Ok(mix) = (unsafe { client.GetMixFormat() }) else { return format!("form={form}") };
    // Packed, so it is copied out before its fields are used.
    let format = unsafe { *mix };
    unsafe { CoTaskMemFree(Some(mix as _)) };
    let (hz, channels, bits) = (format.nSamplesPerSec, format.nChannels, format.wBitsPerSample);
    format!("hz={hz} channels={channels} bits={bits} form={form}")
}

struct WasapiDevice {
    id: String,
    facts: String,
    client: IAudioClient,
    capture: IAudioCaptureClient,
}

impl WasapiDevice {
    fn open(dev: &IMMDevice, id: String, flow: EDataFlow) -> Result<Self> {
        unsafe {
            let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
            let facts = device_facts(dev, &client);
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
            Ok(Self { id, facts, client, capture })
        }
    }
}

impl Drop for WasapiDevice {
    fn drop(&mut self) {
        let _ = unsafe { self.client.Stop() };
    }
}

impl WasapiTrack {
    fn new(flow: EDataFlow, settings: TrackSettings, start_pts: i64) -> Self {
        Self {
            flow,
            gain: settings.gain,
            settings,
            timeline: Timeline {
                start: start_pts,
                frames: 0,
                skipped: 0,
                silent: 0,
            },
            device: None,
            fell_back: false,
            offset: TimestampOffset::default(),
            last_error: String::new(),
            polls: 0,
            levels: Levels::default(),
            denoiser: None,
        }
    }

    fn set(&mut self, next: &TrackSettings) {
        if self.settings.device != next.device {
            self.settings.device.clone_from(&next.device);
            self.polls = 0; // look for it on this poll
        }
        self.settings.gain = next.gain;
    }

    fn poll(
        &mut self,
        enumerator: Option<&IMMDeviceEnumerator>,
        mut on_packet: impl FnMut(AudioPacket),
    ) -> Option<String> {
        if !self.settings.enabled {
            self.timeline.fill_idle(qpc_now(), &mut on_packet);
            return None;
        }
        let res = self.read(enumerator, &mut on_packet);
        self.timeline.fill_idle(qpc_now(), &mut on_packet);
        let err = describe(&res.err()?);
        self.device = None;
        if err == self.last_error {
            return None;
        }
        self.last_error.clone_from(&err);
        Some(err)
    }

    /// Opens the device that should be recorded now, if it is not the open one: another was chosen, the chosen one
    /// was connected or disconnected, or Windows has a new default.
    fn sync_device(&mut self, enumerator: &IMMDeviceEnumerator) -> Result<()> {
        if let Some(id) = self.settings.device.clone() {
            if self.device.as_ref().is_some_and(|open| open.id == id) && is_active(enumerator, &id) {
                return Ok(());
            }
            // Some drivers refuse a second device while the previous one is open. The default that stands in is kept: this
            // runs every second until the chosen device can be opened.
            if !self.fell_back {
                self.device = None;
            }
            // Also when it is connected but cannot be opened (another program holds it in exclusive mode).
            let opened = unsafe { enumerator.GetDevice(&HSTRING::from(id.as_str())) }
                .and_then(|device| WasapiDevice::open(&device, id, self.flow));
            self.fell_back = opened.is_err();
            if let Ok(device) = opened {
                self.offset = TimestampOffset::default();
                self.device = Some(device);
                return Ok(());
            }
        } else {
            self.fell_back = false;
        }
        let device = unsafe { enumerator.GetDefaultAudioEndpoint(self.flow, eConsole)? };
        let id = endpoint_id(&device)?;
        if self.device.as_ref().is_some_and(|open| open.id == id) {
            return Ok(());
        }
        self.device = None;
        self.offset = TimestampOffset::default();
        self.device = Some(WasapiDevice::open(&device, id, self.flow)?);
        Ok(())
    }

    fn read(
        &mut self,
        enumerator: Option<&IMMDeviceEnumerator>,
        on_packet: &mut impl FnMut(AudioPacket),
    ) -> Result<()> {
        let polls = self.polls;
        self.polls = polls.wrapping_add(1);
        if let Some(enumerator) = enumerator {
            if polls % if self.device.is_some() { DEVICE_CHECK_POLLS } else { REOPEN_POLLS } == 0 {
                self.sync_device(enumerator)?;
            }
        }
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
                let pcm = if (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 {
                    vec![0u8; byte_len]
                } else {
                    let pcm = std::slice::from_raw_parts(ptr, byte_len).to_vec();
                    self.levels.received(&pcm);
                    pcm
                };
                if (flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32) != 0 {
                    self.levels.discontinuities += 1;
                }
                dev.capture.ReleaseBuffer(frames)?;
                // Before the gain: the noise is easier to tell apart while nothing is clipped.
                let ready = match &mut self.denoiser {
                    Some(denoiser) => denoiser.push(ts, &pcm),
                    None => vec![(ts, pcm)],
                };
                for (ts, mut pcm) in ready {
                    apply_gain(&mut pcm, self.gain, self.settings.gain);
                    self.gain = self.settings.gain;
                    self.levels.recorded(&pcm);
                    self.timeline.push(ts, &pcm, on_packet);
                }
            }
        }
        Ok(())
    }
}

/// The device Windows uses for calls, with its id.
fn communications_device(enumerator: Option<&IMMDeviceEnumerator>, flow: EDataFlow) -> Option<(IMMDevice, String)> {
    let device = unsafe { enumerator?.GetDefaultAudioEndpoint(flow, eCommunications) }.ok()?;
    let id = endpoint_id(&device).ok()?;
    Some((device, id))
}

/// Whether another program is playing on this output now.
fn in_use(device: &IMMDevice) -> Result<bool> {
    unsafe {
        let sessions = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None)?.GetSessionEnumerator()?;
        for index in 0..sessions.GetCount()? {
            // One session that ends meanwhile must not hide the others.
            let Ok(session) = sessions.GetSession(index) else { continue };
            let ours = session.cast::<IAudioSessionControl2>().and_then(|s| s.GetProcessId()).is_ok_and(|pid| pid == std::process::id());
            if !ours && session.GetState().is_ok_and(|state| state == AudioSessionStateActive) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[derive(Debug, PartialEq)]
enum Step {
    Keep,
    Open,
    Close,
}

/// What to do with the output for calls. `open`: the one being recorded. `calls`: the one Windows uses now. `system`: the
/// output recorded as PC audio, which must never be recorded twice. `idle`: how long nothing has played on it.
fn step(open: Option<&str>, calls: Option<&str>, system: Option<&str>, idle: Duration) -> Step {
    // Without knowing the system output, a duplicate cannot be ruled out.
    let wanted = calls.filter(|id| system.is_some_and(|system| system != *id));
    match open {
        Some(id) if wanted != Some(id) || idle > COMMUNICATIONS_IDLE => Step::Close,
        None if wanted.is_some() && idle.is_zero() => Step::Open,
        _ => Step::Keep,
    }
}

/// The output for calls, recorded only while a program plays on it: an open loopback would keep a Bluetooth headset in
/// its call mode. Whatever fails here is only logged, and the PC audio goes on without it.
struct Communications {
    track: Option<WasapiTrack>,
    last_used: Instant,
    last_error: String,
    polls: u32,
}

impl Communications {
    fn open_id(&self) -> Option<&str> {
        self.track.as_ref()?.device.as_ref().map(|device| device.id.as_str())
    }

    fn fail(&mut self, error: &windows::core::Error, log: &impl Fn(&str)) {
        let error = describe(error);
        if error != self.last_error {
            log(&format!("WASAPI communications audio: {error}"));
            self.last_error = error;
        }
    }

    /// Opens or closes the device. `system` is the id of the open system output.
    fn sync(&mut self, enumerator: Option<&IMMDeviceEnumerator>, on: bool, system: Option<&str>, log: &impl Fn(&str)) {
        // At once: the PC audio may have moved to this same device.
        if !on || self.open_id().is_some_and(|open| Some(open) == system) {
            self.track = None;
            return; // the caller must see it closed before another one opens
        }
        let polls = self.polls;
        self.polls = polls.wrapping_add(1);
        if polls % DEVICE_CHECK_POLLS != 0 {
            return;
        }
        let calls = communications_device(enumerator, eRender);
        let now = Instant::now();
        if let Some((device, _)) = calls.as_ref().filter(|(_, id)| Some(id.as_str()) != system) {
            match in_use(device) {
                Ok(true) => self.last_used = now,
                Ok(false) => {}
                Err(error) => self.fail(&error, log),
            }
        }
        // Never used yet counts as idle: `last_used` starts in the past.
        let idle = now - self.last_used;
        match (step(self.open_id(), calls.as_ref().map(|(_, id)| id.as_str()), system, idle), calls) {
            (Step::Close, _) => self.track = None,
            (Step::Open, Some((device, id))) => match WasapiDevice::open(&device, id, eRender) {
                Ok(device) => {
                    log(&format!("WASAPI communications audio: recording {}", device.id));
                    log(&format!("format track=communications {}", device.facts));
                    let mut track = WasapiTrack::new(eRender, TrackSettings::default(), qpc_now());
                    track.device = Some(device);
                    self.track = Some(track);
                    self.last_error.clear();
                }
                Err(error) => self.fail(&error, log),
            },
            _ => {}
        }
    }
}

/// How long the microphone may stay closed before the user is told. Shorter than that is a device being changed.
const MIC_SILENT: Duration = Duration::from_secs(2);

/// Tells the user once that the microphone records silence, until it works again.
#[derive(Default)]
struct MicWatch {
    closed_since: Option<Instant>,
    /// It has recorded since capture started, so a missing microphone is news and not a PC without one.
    worked: bool,
    warned: bool,
}

impl MicWatch {
    /// `error`: the last one of the microphone, starting with its code.
    fn check(&mut self, enabled: bool, open: bool, error: &str, now: Instant) -> Option<&'static str> {
        if !enabled || open {
            self.worked |= open;
            self.closed_since = None;
            self.warned = false;
            return None;
        }
        let closed = now.duration_since(*self.closed_since.get_or_insert(now));
        // 0x80070490 = not found: this PC has no microphone.
        if self.warned || closed < MIC_SILENT || (!self.worked && error.starts_with("0x80070490")) {
            return None;
        }
        self.warned = true;
        Some(if error.starts_with("0x80070005") {
            "Windows does not let Shadowless use the microphone. Allow desktop apps in Settings > Privacy & security > Microphone. Your voice is not being recorded."
        } else {
            "The microphone cannot be opened. Your voice is not being recorded. Check that it is connected and that no other program is using it exclusively."
        })
    }
}

/// Runs WASAPI capture of the PC and the microphone until `stop` is set. `ring` has [`AudioSettings::tracks`] tracks.
/// `warn`: something the user should know, while the recording goes on.
pub fn run_audio_capture(
    ring: Arc<Mutex<ReplayRing>>,
    settings: Arc<Mutex<AudioSettings>>,
    stop: Arc<AtomicBool>,
    log: impl Fn(&str),
    warn: impl Fn(&str),
) {
    let _com = Com::start();
    let enumerator: Option<IMMDeviceEnumerator> =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok();

    let start = qpc_now();
    let initial = settings.lock().unwrap().clone();
    let mut tracks = [
        (WasapiTrack::new(eRender, initial.system.clone(), start), "system", "The chosen audio output is not available. Recording the Windows default output."),
        (WasapiTrack::new(eCapture, initial.mic.clone(), start), "mic", "The chosen microphone is not available. Recording the Windows default microphone."),
    ];
    tracks[1].0.denoiser = initial.noise_suppression.then(Denoiser::new);
    let mut communications = Communications { track: None, last_used: Instant::now(), last_error: String::new(), polls: 0 };
    // With a single track, both inputs share its mixer. A disabled input is silence, so the track is always written.
    // The output for calls is one more input of the first one, and only while it is open.
    let mut mixers: Vec<Mixer> = (0..initial.tracks()).map(|_| Mixer::new(start, COMMUNICATIONS_INPUT + 1)).collect();
    let place = |index: usize| if initial.single { (0, index) } else { (index, 0) };
    for index in 0..tracks.len() {
        let (output, input) = place(index);
        mixers[output].join(input, start);
    }

    let mut mic = MicWatch::default();
    // Whether the user knows that the default device stands in for the chosen one.
    let mut told = [false; 2];
    let mut next_levels = Instant::now() + LEVELS_EVERY;
    loop {
        std::thread::sleep(POLL);
        let stopping = stop.load(Ordering::Relaxed);
        let wanted = settings.lock().unwrap().clone();
        let mut packets = Vec::new();
        for (index, (track, name, missing)) in tracks.iter_mut().enumerate() {
            track.set(if index == 0 { &wanted.system } else { &wanted.mic });
            let open = track.device.as_ref().map(|d| d.id.clone());
            let (output, input) = place(index);
            if let Some(err) = track.poll(enumerator.as_ref(), |p| mixers[output].push(input, &p, &mut |p| packets.push((output, p)))) {
                log(&format!("WASAPI {name} audio: {err}"));
            }
            if !track.fell_back {
                told[index] = false;
            } else if track.device.is_some() && !told[index] {
                told[index] = true;
                warn(missing);
            }
            if index == 1 {
                if let Some(text) = mic.check(track.settings.enabled, track.device.is_some(), &track.last_error, Instant::now()) {
                    warn(text);
                }
            }
            match &track.device {
                Some(device) if open.as_ref() != Some(&device.id) => {
                    log(&format!("WASAPI {name} audio: recording {}", device.id));
                    log(&format!(
                        "format track={name} {} chosen={} fell_back={} same_as_communications={}",
                        device.facts,
                        track.settings.device.is_some(),
                        track.fell_back,
                        communications_device(enumerator.as_ref(), track.flow).is_some_and(|(_, id)| id == device.id),
                    ));
                }
                _ => {}
            }
        }
        let was_open = communications.track.is_some();
        let system = tracks[0].0.device.as_ref().map(|device| device.id.as_str());
        communications.sync(enumerator.as_ref(), wanted.communications && wanted.system.enabled, system, &log);
        if let Some(track) = &mut communications.track {
            if !was_open {
                track.gain = wanted.system.gain;
                mixers[0].join(COMMUNICATIONS_INPUT, track.timeline.start);
            }
            track.settings.gain = wanted.system.gain;
            // Without an enumerator it never moves to another device by itself.
            let error = track.poll(None, |p| mixers[0].push(COMMUNICATIONS_INPUT, &p, &mut |p| packets.push((0, p))));
            if let Some(error) = error {
                log(&format!("WASAPI communications audio: {error}"));
                communications.track = None;
            }
        }
        if communications.track.is_none() {
            mixers[0].leave(COMMUNICATIONS_INPUT);
        }
        for (output, mixer) in mixers.iter_mut().enumerate() {
            let mut send = |p| packets.push((output, p));
            if stopping { mixer.flush(&mut send) } else { mixer.drain(&mut send) }
        }
        if !packets.is_empty() {
            let mut guard = ring.lock().unwrap();
            for (output, packet) in packets {
                guard.push_audio(output, packet);
            }
        }
        if stopping || Instant::now() >= next_levels {
            next_levels = Instant::now() + LEVELS_EVERY;
            let open = tracks.iter().filter(|(track, ..)| track.settings.enabled).map(|(track, name, _)| (track, *name));
            for (track, name) in open.chain(communications.track.iter().map(|track| (track, "communications"))) {
                log(&format!("levels track={name} {}", track.levels.describe(&track.timeline)));
            }
        }
        if stopping {
            return;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Plays a 440 Hz tone with this peak on one output, until `stop`.
    pub(crate) fn play_tone(output: &str, peak: f32, stop: &AtomicBool) -> Result<()> {
        play(output, stop, |frame| {
            let phase = (frame * 440 % SAMPLE_RATE as u64) as f32 / SAMPLE_RATE as f32;
            (phase * std::f32::consts::TAU).sin() * peak * 32767.0
        })
    }

    /// Plays what `sample` gives for each frame, in the range of an `i16`, until `stop`.
    pub(crate) fn play(output: &str, stop: &AtomicBool, mut sample: impl FnMut(u64) -> f32) -> Result<()> {
        let _com = Com::start();
        unsafe {
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let client: IAudioClient = enumerator.GetDevice(&HSTRING::from(output))?.Activate(CLSCTX_ALL, None)?;
            let format = WAVEFORMATEX {
                wFormatTag: 1,
                nChannels: CHANNELS,
                nSamplesPerSec: SAMPLE_RATE as u32,
                nAvgBytesPerSec: (SAMPLE_RATE * BLOCK_ALIGN) as u32,
                nBlockAlign: BLOCK_ALIGN as u16,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, SECOND / 5, 0, &format, None)?;
            let (size, render) = (client.GetBufferSize()?, client.GetService::<IAudioRenderClient>()?);
            client.Start()?;
            let mut frame = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let free = size - client.GetCurrentPadding()?;
                if free == 0 {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                let out = std::slice::from_raw_parts_mut(render.GetBuffer(free)?.cast::<[i16; 2]>(), free as usize);
                for both in out {
                    *both = [sample(frame) as i16; 2];
                    frame += 1;
                }
                render.ReleaseBuffer(free, 0)?;
                std::thread::sleep(Duration::from_millis(20));
            }
            client.Stop()
        }
    }

    fn pcm(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    #[test]
    fn gain_scales_mutes_and_clips_without_wrapping() {
        for (gain, expected) in [(1.0, [1000, -1000]), (0.5, [500, -500]), (0.0, [0, 0]), (40.0, [i16::MAX, i16::MIN])] {
            let mut data = pcm(&[1000, -1000]);
            apply_gain(&mut data, gain, gain);
            assert_eq!(data, pcm(&expected), "gain {gain}");
        }
    }

    #[test]
    fn a_gain_change_is_a_ramp_that_ends_at_the_new_gain() {
        let mut data = pcm(&[1000; 8]);
        apply_gain(&mut data, 1.0, 0.0);
        assert_eq!(data, pcm(&[750, 750, 500, 500, 250, 250, 0, 0]));
    }

    #[test]
    fn the_output_for_calls_is_recorded_only_when_it_is_another_device_in_use() {
        let (now, short, long) = (Duration::ZERO, Duration::from_secs(5), Duration::from_secs(31));
        for (open, calls, system, idle, expected) in [
            (None, Some("headset"), Some("speakers"), now, Step::Open),
            (None, Some("headset"), Some("speakers"), short, Step::Keep),
            (None, Some("speakers"), Some("speakers"), now, Step::Keep),
            (None, Some("headset"), None, now, Step::Keep),
            (None, None, Some("speakers"), now, Step::Keep),
            (Some("headset"), Some("headset"), Some("speakers"), short, Step::Keep),
            (Some("headset"), Some("headset"), Some("speakers"), long, Step::Close),
            (Some("headset"), Some("headset"), Some("headset"), now, Step::Close),
            (Some("headset"), Some("other"), Some("speakers"), now, Step::Close),
            (Some("headset"), None, Some("speakers"), now, Step::Close),
        ] {
            assert_eq!(step(open, calls, system, idle), expected, "{open:?} {calls:?} {system:?} {idle:?}");
        }
    }

    #[test]
    fn a_microphone_that_stays_closed_is_reported_once() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let (denied, missing, busy) = ("0x80070005 denied", "0x80070490 not found", "0x8889000a in use");

        let mut mic = MicWatch::default();
        assert_eq!(mic.check(true, false, denied, at(0)), None);
        assert_eq!(mic.check(true, false, denied, at(1)), None, "may be a device being changed");
        assert!(mic.check(true, false, denied, at(2)).unwrap().contains("Privacy"));
        assert_eq!(mic.check(true, false, denied, at(60)), None, "only once");
        assert_eq!(mic.check(true, true, denied, at(61)), None);
        assert_eq!(mic.check(true, false, busy, at(62)), None);
        assert!(mic.check(true, false, busy, at(64)).unwrap().contains("cannot be opened"), "again after it worked");

        let mut mic = MicWatch::default();
        assert!([0, 5, 60].iter().all(|s| mic.check(true, false, missing, at(*s)).is_none()), "a PC without a microphone");
        assert_eq!(mic.check(true, true, "", at(61)), None);
        assert_eq!(mic.check(true, false, missing, at(62)), None);
        assert!(mic.check(true, false, missing, at(64)).is_some(), "unplugged while recording");

        let mut mic = MicWatch::default();
        assert!([0, 5].iter().all(|s| mic.check(false, false, denied, at(*s)).is_none()), "turned off");
    }

    #[test]
    fn levels_describe_what_arrived_and_what_was_clipped() {
        let timeline = Timeline { start: 0, frames: 0, skipped: 480, silent: 4800 };
        let mut levels = Levels::default();
        levels.received(&pcm(&[16384; 96_000]));
        levels.recorded(&pcm(&[i16::MAX, 5, i16::MIN]));
        assert_eq!(levels.describe(&timeline), "seconds=1 peak_db=-6.0 rms_db=-6.0 clipped=2 discontinuities=0 skipped_ms=10 silent_ms=100");
        assert!(Levels::default().describe(&timeline).contains("peak_db=-99.0 rms_db=-99.0"));
    }

    /// Real devices. Run with `--ignored`.
    #[test]
    #[ignore]
    fn real_devices_are_listed_with_unique_names() {
        let devices = list_devices().unwrap();
        for device in &devices {
            println!("{device:?}");
            assert!(!device.name.is_empty());
            assert_eq!(devices.iter().filter(|d| (d.output, &d.name) == (device.output, &device.name)).count(), 1);
            assert_eq!(device.id.starts_with("{0.0.0."), device.output);
        }
        assert!(devices.iter().any(|d| d.output));
    }
}
