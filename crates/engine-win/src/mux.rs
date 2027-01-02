//! `IMFSinkWriter` MP4 muxer with direct video stream-copy and independent AAC audio tracks.
//!
//! Stream 0: Video (H.264 / HEVC, zero re-encode).
//! Stream 1: System audio (AAC-LC 48 kHz stereo 192 kbps).
//! Stream 2: Microphone audio (AAC-LC 48 kHz stereo 192 kbps, when present).

use crate::audio::{BLOCK_ALIGN, CHANNELS, SAMPLE_RATE};
use crate::ring::{AudioPacket, BufferedFrame, Snapshot, VideoFormat, VideoPacket};
use crate::SECOND;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use windows::core::{Result, HSTRING};
use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVE_FILE_FLAGS};

const AAC_BYTES_PER_SEC: u32 = 24_000; // 192 kbps

pub fn pack_u32_pair(high: u32, low: u32) -> u64 {
    ((high as u64) << 32) | (low as u64)
}

pub fn set_video_attributes(t: &IMFMediaType, width: u32, height: u32, fps: u32) -> Result<()> {
    unsafe {
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height))?;
        t.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps.max(1), 1))?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)
    }
}

fn create_sample(pts: i64, duration: i64, key: bool, data: &[u8]) -> Result<IMFSample> {
    unsafe {
        let buf = MFCreateMemoryBuffer(data.len() as u32)?;
        let mut dst = std::ptr::null_mut();
        buf.Lock(&mut dst, None, None)?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
        buf.Unlock()?;
        buf.SetCurrentLength(data.len() as u32)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buf)?;
        sample.SetSampleTime(pts)?;
        sample.SetSampleDuration(duration)?;
        if key {
            sample.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
        }
        Ok(sample)
    }
}

unsafe fn add_aac_track(writer: &IMFSinkWriter) -> Result<u32> {
    let make_type = |subtype, avg_bytes| -> Result<IMFMediaType> {
        let t = unsafe { MFCreateMediaType()? };
        unsafe {
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
            t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS as u32)?;
            t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, SAMPLE_RATE as u32)?;
            t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes)?;
        }
        Ok(t)
    };
    let out_type = make_type(&MFAudioFormat_AAC, AAC_BYTES_PER_SEC)?;
    let stream = unsafe { writer.AddStream(&out_type)? };
    let in_type = make_type(&MFAudioFormat_PCM, (SAMPLE_RATE * BLOCK_ALIGN) as u32)?;
    unsafe {
        in_type.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, BLOCK_ALIGN as u32)?;
        writer.SetInputMediaType(stream, &in_type, None)?;
    }
    Ok(stream)
}

fn silence(pts: i64, duration: i64) -> AudioPacket {
    AudioPacket { pts, data: vec![0u8; (duration * SAMPLE_RATE / SECOND * BLOCK_ALIGN) as usize].into() }
}

impl AudioPacket {
    pub(crate) fn end(&self) -> i64 {
        self.pts + self.data.len() as i64 / BLOCK_ALIGN * SECOND / SAMPLE_RATE
    }
}

fn write_audio_packet(
    writer: &IMFSinkWriter,
    stream: u32,
    base_pts: i64,
    pkt: &AudioPacket,
) -> Result<bool> {
    let early_bytes = ((base_pts - pkt.pts).max(0) * SAMPLE_RATE / SECOND * BLOCK_ALIGN) as usize;
    if early_bytes >= pkt.data.len() {
        return Ok(false);
    }
    let slice = &pkt.data[early_bytes..];
    let duration = (slice.len() as i64 / BLOCK_ALIGN) * SECOND / SAMPLE_RATE;
    let pts = (pkt.pts - base_pts).max(0);
    unsafe { writer.WriteSample(stream, &create_sample(pts, duration, false, slice)?)? };
    Ok(true)
}

fn configure_video_stream(writer: &IMFSinkWriter, fmt: &VideoFormat) -> Result<u32> {
    unsafe {
        let t = MFCreateMediaType()?;
        set_video_attributes(&t, fmt.width, fmt.height, fmt.fps)?;
        t.SetGUID(
            &MF_MT_SUBTYPE,
            if fmt.hevc {
                &MFVideoFormat_HEVC
            } else {
                &MFVideoFormat_H264
            },
        )?;
        t.SetUINT32(&MF_MT_AVG_BITRATE, fmt.bitrate_bps)?;
        t.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &fmt.header)?;
        let stream = writer.AddStream(&t)?;
        writer.SetInputMediaType(stream, &t, None)?;
        Ok(stream)
    }
}

pub(crate) struct Mp4Writer {
    writer: IMFSinkWriter,
    video_stream: u32,
    audio_streams: Vec<u32>,
    /// Where the sound of each stream ends so far, once it has any.
    audio_end: Vec<Option<i64>>,
    frame_dur: i64,
    /// Time zero of the file: the first keyframe written.
    base: Option<i64>,
    /// Waits for the next frame, which tells how long it lasts. Fragments store durations but no times, so a
    /// gap that is in no duration would move everything after it.
    pending: Option<VideoPacket>,
}

impl Mp4Writer {
    /// `fragmented`: playable up to the last fragment even if `finish` never runs.
    pub(crate) fn create(path: &Path, format: &VideoFormat, audio_tracks: usize, fragmented: bool) -> Result<Self> {
        unsafe {
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 2)?;
            let attrs = attrs.unwrap();
            attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
            // Named for both, because a replay is written to a file that does not end in `.mp4`.
            let container = if fragmented { &MFTranscodeContainerType_FMPEG4 } else { &MFTranscodeContainerType_MPEG4 };
            attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, container)?;
            let writer = MFCreateSinkWriterFromURL(&HSTRING::from(path), None, &attrs)?;
            let video_stream = configure_video_stream(&writer, format)?;
            let audio_streams = (0..audio_tracks).map(|_| add_aac_track(&writer)).collect::<Result<_>>()?;
            writer.BeginWriting()?;
            Ok(Self {
                writer,
                video_stream,
                audio_end: vec![None; audio_tracks],
                audio_streams,
                frame_dur: SECOND / format.fps.max(1) as i64,
                base: None,
                pending: None,
            })
        }
    }

    /// Appends `video` and `audio` (one list per track), leaving out audio later than `audio_end`.
    pub(crate) fn write(&mut self, video: &[BufferedFrame], audio: &[&Vec<AudioPacket>], audio_end: i64) -> Result<()> {
        let mut cursors = vec![0usize; self.audio_streams.len()];
        for frame in video {
            let pkt: VideoPacket = frame.load().map_err(|e| {
                windows::core::Error::new(
                    windows::Win32::Foundation::E_FAIL,
                    format!("disk segment read failed: {e}"),
                )
            })?;
            if self.base.is_none() && !pkt.key {
                continue;
            }
            let (base, pts) = (*self.base.get_or_insert(pkt.pts), pkt.pts);
            if let Some(previous) = self.pending.replace(pkt) {
                self.write_video(base, &previous, pts - previous.pts)?;
            }
            self.write_audio(audio, &mut cursors, base, pts)?;
        }
        match self.base {
            Some(base) => self.write_audio(audio, &mut cursors, base, audio_end),
            None => Ok(()),
        }
    }

    fn write_video(&self, base: i64, pkt: &VideoPacket, duration: i64) -> Result<()> {
        let sample = create_sample(pkt.pts - base, duration, pkt.key, &pkt.data)?;
        unsafe { self.writer.WriteSample(self.video_stream, &sample) }
    }

    fn write_audio(&mut self, audio: &[&Vec<AudioPacket>], cursors: &mut [usize], base: i64, until: i64) -> Result<()> {
        for (i, ((stream, track), cursor)) in self.audio_streams.iter().zip(audio).zip(cursors).enumerate() {
            while let Some(pkt) = track.get(*cursor).filter(|pkt| pkt.pts <= until) {
                // A hole (the PC slept) is not in the file either: see `pending`.
                let mut end = self.audio_end[i].unwrap_or(base);
                while pkt.pts - end > SECOND / 25 {
                    let silence = silence(end, (pkt.pts - end).min(SECOND));
                    write_audio_packet(&self.writer, *stream, base, &silence)?;
                    end = silence.end();
                    self.audio_end[i] = Some(end);
                }
                if write_audio_packet(&self.writer, *stream, base, pkt)? {
                    self.audio_end[i] = Some(pkt.end());
                }
                *cursor += 1;
            }
        }
        Ok(())
    }

    pub(crate) fn finish(mut self) -> Result<()> {
        if let (Some(base), Some(last)) = (self.base, self.pending.take()) {
            self.write_video(base, &last, self.frame_dur)?;
        }
        // A track without samples cannot be finalized: a file shorter than the first audio packet has one.
        for (stream, _) in self.audio_streams.iter().zip(&self.audio_end).filter(|(_, end)| end.is_none()) {
            write_audio_packet(&self.writer, *stream, 0, &silence(0, SECOND / 50))?;
        }
        unsafe { self.writer.Finalize() }
    }
}

/// Starts the name of a replay that is still being written. Core removes the ones a crash left behind.
pub const UNFINISHED_REPLAY: &str = ".shadowless-replay-";

/// Saves a replay `Snapshot` into an MP4 with direct video stream-copy and independent AAC tracks.
/// The file has its name only once it is complete, so no other program sees half a clip.
pub fn save_snapshot_mp4(path: &Path, snapshot: &Snapshot) -> Result<()> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    write_then_rename(path, |unfinished| {
        let tracks: Vec<_> = snapshot.audio_tracks.iter().filter(|track| !track.is_empty()).collect();
        let mut writer = Mp4Writer::create(unfinished, &snapshot.format, tracks.len(), false)?;
        let audio_end = snapshot.video.last().map_or(0, |last| last.pts) + writer.frame_dur;
        writer.write(&snapshot.video, &tracks, audio_end)?;
        writer.finish()
    })
}

fn write_then_rename(path: &Path, write: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    // Short, so it fits wherever the name of the clip does.
    static SAVES: AtomicU32 = AtomicU32::new(0);
    let unfinished = path.with_file_name(format!("{UNFINISHED_REPLAY}{}.part", SAVES.fetch_add(1, Ordering::Relaxed)));
    let result = write(&unfinished).and_then(|()| {
        // The content reaches the disk before the name does, also when the power fails. Not worth losing the clip for.
        let _ = std::fs::OpenOptions::new().write(true).open(&unfinished).and_then(|file| file.sync_all());
        // A program that holds the file can stop the rename, but the clip is complete: it is copied instead.
        rename_new(&unfinished, path).or_else(|e| copy_new(&unfinished, path).map_err(|_| e))
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&unfinished);
    }
    result
}

/// Never replaces a file, and leaves nothing if it fails.
fn copy_new(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut source = std::fs::File::open(from)?;
    let mut target = std::fs::OpenOptions::new().write(true).create_new(true).open(to)?;
    let copied = std::io::copy(&mut source, &mut target).and_then(|_| target.sync_all());
    drop(target);
    if copied.is_err() {
        let _ = std::fs::remove_file(to);
    }
    copied
}

/// Never replaces a file. Tries for about a second, because an antivirus may hold a file that was just written.
fn rename_new(from: &Path, to: &Path) -> Result<()> {
    let (from, to) = (HSTRING::from(from), HSTRING::from(to));
    let mut tries = 0;
    loop {
        let Err(e) = (unsafe { MoveFileExW(&from, &to, MOVE_FILE_FLAGS(0)) }) else { return Ok(()) };
        tries += 1;
        if tries == 20 || ![ERROR_SHARING_VIOLATION.to_hresult(), ERROR_ACCESS_DENIED.to_hresult()].contains(&e.code()) {
            return Err(e);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, E_FAIL};

    #[test]
    fn a_replay_has_its_name_only_when_it_is_complete() {
        let dir = std::env::temp_dir().join(format!("shadowless-mux-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let files = || {
            let mut names: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            names.sort();
            names
        };
        let clip = dir.join("Clip 1.mp4");

        let failed = write_then_rename(&clip, |path| {
            std::fs::write(path, b"half")?;
            Err(E_FAIL.into())
        });
        assert_eq!(failed.unwrap_err().code(), E_FAIL);
        assert!(files().is_empty(), "nothing is left of a failed one");

        write_then_rename(&clip, |path| {
            std::fs::write(path, b"whole")?;
            assert!(files().len() == 1 && files()[0].starts_with(UNFINISHED_REPLAY));
            Ok(())
        })
        .unwrap();
        assert_eq!(files(), ["Clip 1.mp4"]);

        // Another program reads it and does not let anyone rename it.
        let (held, mut reader) = (dir.join("Held.mp4"), None);
        write_then_rename(&held, |path| {
            std::fs::write(path, b"held")?;
            reader = Some(std::fs::OpenOptions::new().read(true).share_mode(1).open(path)?);
            Ok(())
        })
        .unwrap();
        assert_eq!(std::fs::read(&held).unwrap(), b"held", "a complete clip is not lost");
        drop(reader);
        std::fs::remove_file(held).unwrap();
        files().iter().filter(|name| name.starts_with(UNFINISHED_REPLAY)).for_each(|name| std::fs::remove_file(dir.join(name)).unwrap());

        let taken = write_then_rename(&clip, |path| Ok(std::fs::write(path, b"other")?));
        assert_eq!(taken.unwrap_err().code(), ERROR_ALREADY_EXISTS.to_hresult());
        assert_eq!((files().len(), std::fs::read(&clip).unwrap()), (1, b"whole".to_vec()), "another clip is never replaced");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
