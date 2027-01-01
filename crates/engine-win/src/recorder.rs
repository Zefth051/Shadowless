//! Writes a recording to fragmented MP4 while it happens.
//!
//! A thread of its own empties the ring, so memory stays flat and the file is finished even if the capture
//! thread dies. Each fragment is playable once written: a killed process loses only the last one.
//!
//! shortcut: H.264 only, Media Foundation refuses HEVC in fragmented MP4. HEVC needs a writer of our own.

use crate::mux::Mp4Writer;
use crate::ring::{ReplayRing, Snapshot, VideoFormat};
use crate::session::MediaRuntime;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const INTERVAL: Duration = Duration::from_millis(250);

/// What a recording left on disk. With an `error`, `files` still holds what was written before it.
#[derive(Debug, Default)]
pub struct Recorded {
    pub files: Vec<PathBuf>,
    pub error: Option<String>,
}

pub struct Recorder {
    /// Dropped to ask the thread to finish.
    stop: Sender<()>,
    thread: JoinHandle<Recorded>,
}

impl Recorder {
    pub fn start(ring: Arc<Mutex<ReplayRing>>, path: PathBuf) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let (stop, stopped) = mpsc::channel::<()>();
        let thread = thread::Builder::new().name("engine-win-recorder".into()).spawn(move || {
            let _runtime = match MediaRuntime::start() {
                Ok(runtime) => runtime,
                Err(error) => return Recorded { files: Vec::new(), error: Some(error) },
            };
            let mut parts = Parts { path, open: None, files: Vec::new() };
            let mut result = Ok(());
            while result.is_ok() {
                let last = stopped.recv_timeout(INTERVAL) == Err(RecvTimeoutError::Disconnected);
                // A capture thread that panicked can leave the lock poisoned; what it buffered is still good.
                let batch = ring.lock().unwrap_or_else(PoisonError::into_inner).drain(last);
                result = batch.iter().try_for_each(|part| parts.write(part));
                if last {
                    break;
                }
            }
            let closed = parts.close();
            Recorded { files: parts.files, error: result.and(closed).err().map(|e| e.to_string()) }
        })?;
        Ok(Self { stop, thread })
    }

    /// The thread ended by itself, which only a write error causes.
    pub fn failed(&self) -> bool {
        self.thread.is_finished()
    }

    /// Writes what is still buffered and closes the file.
    pub fn finish(self) -> Recorded {
        drop(self.stop);
        self.thread.join().unwrap_or_else(|_| Recorded {
            files: Vec::new(),
            error: Some("the recorder thread panicked".into()),
        })
    }
}

/// One MP4 track has one set of parameter sets, so a recreated encoder with others continues in a new file.
/// So does a recording after a long gap. The ring makes a new format object for each part.
struct Parts {
    path: PathBuf,
    open: Option<(Arc<VideoFormat>, Mp4Writer)>,
    files: Vec<PathBuf>,
}

impl Parts {
    fn write(&mut self, part: &Snapshot) -> windows::core::Result<()> {
        if self.open.as_ref().is_some_and(|(format, _)| !Arc::ptr_eq(format, &part.format)) {
            self.close()?;
        }
        if self.open.is_none() {
            if part.video.is_empty() {
                return Ok(());
            }
            let path = part_path(&self.path, self.files.len() + 1);
            let writer = Mp4Writer::create(&path, &part.format, part.audio_tracks.len(), true)?;
            self.files.push(path);
            self.open = Some((part.format.clone(), writer));
        }
        let (_, writer) = self.open.as_mut().expect("opened above");
        let tracks: Vec<_> = part.audio_tracks.iter().collect();
        writer.write(&part.video, &tracks, i64::MAX)
    }

    fn close(&mut self) -> windows::core::Result<()> {
        self.open.take().map_or(Ok(()), |(_, writer)| writer.finish())
    }
}

/// `name.mp4`, then `name_part2.mp4`, skipping files that exist.
fn part_path(path: &Path, number: usize) -> PathBuf {
    if number == 1 {
        return path.to_owned();
    }
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    (number..)
        .map(|n| path.with_file_name(format!("{stem}_part{n}.mp4")))
        .find(|candidate| !candidate.exists())
        .expect("unbounded")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::create_d3d11_device_for_monitor;
    use crate::encode::{extract_parameter_sets, EncoderSettings, GpuConverter, VideoEncoder};
    use crate::ring::AudioPacket;
    use crate::{display, VideoCodec, SECOND};
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

    const FPS: i64 = 60;

    /// `secs` of a changing colour and silence, as fast as the encoder takes it.
    fn feed(ring: &Mutex<ReplayRing>, (width, height): (u32, u32), from: i64, secs: i64) {
        let (device, context, _) = create_d3d11_device_for_monitor(display::find_monitor("").0).unwrap();
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            ..Default::default()
        };
        let (mut texture, mut view) = (None, None);
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)).unwrap() };
        let texture = texture.unwrap();
        unsafe { device.CreateRenderTargetView(&texture, None, Some(&mut view)).unwrap() };
        let mut converter = GpuConverter::new(&device, &context, width, height, width, height, FPS as u32).unwrap();
        converter.set_input(&texture).unwrap();
        let settings = EncoderSettings { width, height, fps: FPS as u32, bitrate_bps: 4_000_000, codec: VideoCodec::H264 };
        let mut encoder = VideoEncoder::new(&device, settings).unwrap();
        let (hevc, bitrate_bps) = (encoder.hevc, encoder.bitrate_bps);
        let (mut started, mut sent, mut received) = (false, 0, 0);
        while received < secs * FPS {
            encoder
                .poll(|pkt| {
                    let mut ring = ring.lock().unwrap();
                    if !started {
                        let header = extract_parameter_sets(&pkt.data, hevc);
                        let format = VideoFormat { width, height, fps: FPS as u32, bitrate_bps, hevc, header };
                        started = ring.begin_stream(format, &pkt).is_some();
                    }
                    let pts = pkt.pts;
                    ring.push_video(pkt);
                    // Without holes: one packet for each frame time up to this one.
                    let data: Arc<[u8]> = vec![0u8; 800 * 4].into();
                    while from + received * SECOND / FPS <= pts {
                        let pts = from + received * SECOND / FPS;
                        // The microphone has a hole of two seconds.
                        (0..if (120..240).contains(&received) { 1 } else { 2 }).for_each(|track| ring.push_audio(track, AudioPacket { pts, data: data.clone() }));
                        received += 1;
                    }
                })
                .unwrap();
            let shade = (sent % 240) as f32 / 240.0;
            unsafe { context.ClearRenderTargetView(view.as_ref().unwrap(), &[shade, 1.0 - shade, 0.5, 1.0]) };
            // A few more than asked for, to push the last ones out of the encoder.
            if encoder.encode(&converter, true, from + sent * SECOND / FPS).unwrap() {
                // Missing frames all over, so some fall between two fragments.
                sent += if sent % 7 == 0 { 4 } else { 1 };
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// Seconds of each track (video, system, mic), added up as a player does: fragments carry no times.
    fn track_seconds(path: &Path) -> [f64; 3] {
        let data = std::fs::read(path).unwrap();
        let word = |at: usize| u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
        let (mut total, mut track, mut at) = ([0usize; 3], 0, 0);
        while at + 8 <= data.len() {
            match &data[at + 4..at + 8] {
                b"moof" | b"traf" => {
                    at += 8;
                    continue;
                }
                b"tfhd" => track = word(at + 12) - 1,
                b"trun" => {
                    assert_eq!(word(at + 8) & 0xfff, 0xf01, "duration, size, flags and offset for each sample");
                    total[track] += (0..word(at + 12)).map(|i| word(at + 20 + i * 16)).sum::<usize>();
                }
                _ => {}
            }
            at += word(at).max(8);
        }
        [total[0] as f64 / 60_000.0, total[1] as f64 / 48_000.0, total[2] as f64 / 48_000.0]
    }

    /// Real encoder, no screen capture. `SHADOWLESS_TEST_OUT` keeps the files for ffprobe and mpv.
    #[test]
    #[ignore]
    fn real_recording_is_readable_while_open_and_continues_in_a_second_file() {
        let _runtime = MediaRuntime::start().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let dir = std::env::var_os("SHADOWLESS_TEST_OUT").map_or(tmp.path().to_owned(), PathBuf::from);
        let ring = Arc::new(Mutex::new(ReplayRing::for_recording(2)));
        let recorder = Recorder::start(ring.clone(), dir.join("rec.mp4")).unwrap();
        feed(&ring, (1280, 720), 0, 20);
        thread::sleep(INTERVAL * 4);
        // What a killed process would leave.
        std::fs::copy(dir.join("rec.mp4"), dir.join("cut.mp4")).unwrap();
        feed(&ring, (1920, 1080), 21 * SECOND, 5);
        // The same settings, but after the PC slept.
        feed(&ring, (1920, 1080), 7200 * SECOND, 5);
        let recorded = recorder.finish();
        assert_eq!(recorded.error, None);
        assert_eq!(recorded.files, ["rec.mp4", "rec_part2.mp4", "rec_part3.mp4"].map(|name| dir.join(name)));
        assert_eq!(ring.lock().unwrap().memory_bytes(), 0);
        for (name, secs) in [("rec.mp4", 20.0), ("rec_part2.mp4", 5.0), ("rec_part3.mp4", 5.0)] {
            let tracks = track_seconds(&dir.join(name));
            assert!(tracks.iter().all(|t| (t - secs).abs() < 0.1), "{name}: {tracks:?}");
        }
        let size = |name| std::fs::metadata(dir.join(name)).unwrap().len();
        println!("rec={} cut={} part2={}", size("rec.mp4"), size("cut.mp4"), size("rec_part2.mp4"));
        assert!(size("cut.mp4") > size("rec.mp4") / 2 && size("rec_part2.mp4") > 0);
    }
}
