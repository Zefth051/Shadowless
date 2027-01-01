//! `IMFSinkWriter` MP4 muxer with direct video stream-copy and independent AAC audio tracks.
//!
//! Stream 0: Video (H.264 / HEVC, zero re-encode).
//! Stream 1: System audio (AAC-LC 48 kHz stereo 192 kbps).
//! Stream 2: Microphone audio (AAC-LC 48 kHz stereo 192 kbps, when present).

use crate::audio::{BLOCK_ALIGN, CHANNELS, SAMPLE_RATE};
use crate::ring::{AudioPacket, BufferedFrame, Snapshot, VideoFormat, VideoPacket};
use crate::SECOND;
use std::path::Path;
use windows::core::{Result, HSTRING};
use windows::Win32::Media::MediaFoundation::*;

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
    /// Streams that have a sample.
    sounded: Vec<bool>,
    frame_dur: i64,
    /// Time zero of the file: the first keyframe written.
    base: Option<i64>,
}

impl Mp4Writer {
    /// `fragmented`: playable up to the last fragment even if `finish` never runs.
    pub(crate) fn create(path: &Path, format: &VideoFormat, audio_tracks: usize, fragmented: bool) -> Result<Self> {
        unsafe {
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 2)?;
            let attrs = attrs.unwrap();
            attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
            if fragmented {
                attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_FMPEG4)?;
            }
            let writer = MFCreateSinkWriterFromURL(&HSTRING::from(path), None, &attrs)?;
            let video_stream = configure_video_stream(&writer, format)?;
            let audio_streams = (0..audio_tracks).map(|_| add_aac_track(&writer)).collect::<Result<_>>()?;
            writer.BeginWriting()?;
            Ok(Self {
                writer,
                video_stream,
                sounded: vec![false; audio_tracks],
                audio_streams,
                frame_dur: SECOND / format.fps.max(1) as i64,
                base: None,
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
            let base = *self.base.get_or_insert(pkt.pts);
            let sample = create_sample((pkt.pts - base).max(0), self.frame_dur, pkt.key, &pkt.data)?;
            unsafe { self.writer.WriteSample(self.video_stream, &sample)? };
            self.write_audio(audio, &mut cursors, base, pkt.pts)?;
        }
        match self.base {
            Some(base) => self.write_audio(audio, &mut cursors, base, audio_end),
            None => Ok(()),
        }
    }

    fn write_audio(&mut self, audio: &[&Vec<AudioPacket>], cursors: &mut [usize], base: i64, until: i64) -> Result<()> {
        for (i, ((stream, track), cursor)) in self.audio_streams.iter().zip(audio).zip(cursors).enumerate() {
            while let Some(pkt) = track.get(*cursor).filter(|pkt| pkt.pts <= until) {
                self.sounded[i] |= write_audio_packet(&self.writer, *stream, base, pkt)?;
                *cursor += 1;
            }
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> Result<()> {
        // A track without samples cannot be finalized: a file shorter than the first audio packet has one.
        let silence = AudioPacket { pts: 0, data: vec![0u8; (SAMPLE_RATE / 50 * BLOCK_ALIGN) as usize].into() };
        for (stream, _) in self.audio_streams.iter().zip(&self.sounded).filter(|(_, sounded)| !**sounded) {
            write_audio_packet(&self.writer, *stream, 0, &silence)?;
        }
        unsafe { self.writer.Finalize() }
    }
}

/// Saves a replay `Snapshot` into an MP4 with direct video stream-copy and independent AAC tracks.
pub fn save_snapshot_mp4(path: &Path, snapshot: &Snapshot) -> Result<()> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tracks: Vec<_> = snapshot.audio_tracks.iter().filter(|track| !track.is_empty()).collect();
    let mut writer = Mp4Writer::create(path, &snapshot.format, tracks.len(), false)?;
    let audio_end = snapshot.video.last().map_or(0, |last| last.pts) + writer.frame_dur;
    writer.write(&snapshot.video, &tracks, audio_end)?;
    writer.finish()
}
