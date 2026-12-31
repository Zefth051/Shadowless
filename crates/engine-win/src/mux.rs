//! `IMFSinkWriter` MP4 muxer with direct video stream-copy and independent AAC audio tracks.
//!
//! Stream 0: Video (H.264 / HEVC, zero re-encode).
//! Stream 1: System audio (AAC-LC 48 kHz stereo 192 kbps).
//! Stream 2: Microphone audio (AAC-LC 48 kHz stereo 192 kbps, when present).

use crate::audio::{BLOCK_ALIGN, CHANNELS, SAMPLE_RATE};
use crate::ring::{AudioPacket, Snapshot, VideoFormat, VideoPacket};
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
) -> Result<()> {
    let early_bytes = ((base_pts - pkt.pts).max(0) * SAMPLE_RATE / SECOND * BLOCK_ALIGN) as usize;
    if early_bytes >= pkt.data.len() {
        return Ok(());
    }
    let slice = &pkt.data[early_bytes..];
    let duration = (slice.len() as i64 / BLOCK_ALIGN) * SECOND / SAMPLE_RATE;
    let pts = (pkt.pts - base_pts).max(0);
    unsafe { writer.WriteSample(stream, &create_sample(pts, duration, false, slice)?) }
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

/// Saves a replay `Snapshot` into an MP4 with direct video stream-copy and independent AAC tracks.
pub fn save_snapshot_mp4(path: &Path, snapshot: &Snapshot) -> Result<()> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.unwrap();
        attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
        let writer = MFCreateSinkWriterFromURL(&HSTRING::from(path), None, &attrs)?;

        let video_stream = configure_video_stream(&writer, &snapshot.format)?;
        let mut audio_streams = Vec::with_capacity(snapshot.audio_tracks.len());
        for track in &snapshot.audio_tracks {
            if !track.is_empty() {
                audio_streams.push((add_aac_track(&writer)?, track));
            }
        }
        writer.BeginWriting()?;

        let frame_dur = SECOND / snapshot.format.fps.max(1) as i64;
        let mut base_pts: Option<i64> = None;
        let mut audio_cursors = vec![0usize; audio_streams.len()];

        for frame in &snapshot.video {
            let pkt: VideoPacket = frame.load().map_err(|e| {
                windows::core::Error::new(
                    windows::Win32::Foundation::E_FAIL,
                    format!("disk segment read failed: {e}"),
                )
            })?;
            if base_pts.is_none() && !pkt.key {
                continue;
            }
            let base = *base_pts.get_or_insert(pkt.pts);
            let rel_pts = (pkt.pts - base).max(0);
            writer.WriteSample(video_stream, &create_sample(rel_pts, frame_dur, pkt.key, &pkt.data)?)?;

            for (idx, (stream_id, track)) in audio_streams.iter().enumerate() {
                while let Some(apkt) = track.get(audio_cursors[idx]) {
                    if apkt.pts <= pkt.pts {
                        write_audio_packet(&writer, *stream_id, base, apkt)?;
                        audio_cursors[idx] += 1;
                    } else {
                        break;
                    }
                }
            }
        }

        if let Some(base) = base_pts {
            let last_video_pts = snapshot.video.last().map_or(base, |v| v.pts);
            for (idx, (stream_id, track)) in audio_streams.iter().enumerate() {
                while let Some(apkt) = track.get(audio_cursors[idx]) {
                    if apkt.pts <= last_video_pts + frame_dur {
                        write_audio_packet(&writer, *stream_id, base, apkt)?;
                        audio_cursors[idx] += 1;
                    } else {
                        break;
                    }
                }
            }
        }

        writer.Finalize()
    }
}
