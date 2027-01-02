//! Compressed replay ring buffer with disk-backed segments (default) and RAM mode.
//!
//! Guarantees:
//! - Temporary disk segments are created with `FILE_FLAG_DELETE_ON_CLOSE | FILE_ATTRIBUTE_HIDDEN |
//!   FILE_ATTRIBUTE_TEMPORARY` on Windows so crashes leave zero orphan files.
//! - Live `set_replay_secs(new_secs)` immediately prunes excess video GOPs (always keeping a
//!   leading keyframe) and excess audio chunks.
//! - `snapshot()` returns a keyframe-aligned slice strictly bounded to `replay_secs`.

use crate::{ReplayStorage, SECOND};
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Target duration of each temporary disk segment file.
pub const SEGMENT_SECONDS: i64 = 5;
/// How long a recording's audio waits for video: longer than recovery tries before it gives up. In a longer
/// stall (a locked screen has no limit) it goes to the file, so it never piles up in RAM.
const HELD_AUDIO: i64 = 30 * SECOND;
/// A recording without picture for longer than this continues in a new part.
pub const PART_GAP: i64 = 60 * SECOND;
const TEMP_PREFIX: &str = "shadowless-replay-";

#[derive(Clone)]
pub struct VideoPacket {
    pub pts: i64,
    pub dts: i64,
    pub key: bool,
    pub data: Arc<[u8]>,
}

#[derive(Clone)]
pub struct AudioPacket {
    pub pts: i64,
    pub data: Arc<[u8]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoFormat {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub hevc: bool,
    /// Annex-B parameter sets (SPS+PPS for H.264, VPS+SPS+PPS for HEVC).
    pub header: Vec<u8>,
}

#[derive(Clone)]
struct DiskPlace {
    file: Arc<Mutex<File>>,
    offset: u64,
    len: usize,
}

impl DiskPlace {
    fn read(&self) -> io::Result<Arc<[u8]>> {
        let mut guard = self.file.lock().unwrap();
        guard.seek(SeekFrom::Start(self.offset))?;
        let mut buf = vec![0u8; self.len];
        guard.read_exact(&mut buf)?;
        Ok(buf.into())
    }
}

#[derive(Clone)]
enum FramePayload {
    Memory(Arc<[u8]>),
    Disk(DiskPlace),
}

#[derive(Clone)]
pub struct BufferedFrame {
    pub pts: i64,
    pub dts: i64,
    pub key: bool,
    payload: FramePayload,
}

impl BufferedFrame {
    pub fn load(&self) -> io::Result<VideoPacket> {
        let data = match &self.payload {
            FramePayload::Memory(d) => d.clone(),
            FramePayload::Disk(p) => p.read()?,
        };
        Ok(VideoPacket {
            pts: self.pts,
            dts: self.dts,
            key: self.key,
            data,
        })
    }
}

struct DiskSegment {
    file: Arc<Mutex<File>>,
    start_pts: i64,
    size: u64,
}

struct DiskWriter {
    dir: PathBuf,
    segments: Vec<DiskSegment>,
    counter: u64,
}

impl DiskWriter {
    fn new(dir: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        // Best-effort sweep of stale files from power loss.
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name.to_string_lossy().starts_with(TEMP_PREFIX) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        Ok(Self {
            dir: dir.to_owned(),
            segments: Vec::new(),
            counter: 0,
        })
    }

    fn open_segment(&mut self, start_pts: i64) -> io::Result<()> {
        let path = self.dir.join(format!(
            "{TEMP_PREFIX}{}-{}.tmp",
            std::process::id(),
            self.counter
        ));
        self.counter += 1;

        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create_new(true);

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows::Win32::Storage::FileSystem::{
                FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_TEMPORARY, FILE_FLAG_DELETE_ON_CLOSE,
            };
            opts.share_mode(0)
                .attributes(FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_TEMPORARY.0)
                .custom_flags(FILE_FLAG_DELETE_ON_CLOSE.0);
        }

        let file = opts.open(&path)?;

        // On Unix, immediately unlink so crashes never leave orphan files.
        #[cfg(unix)]
        {
            let _ = std::fs::remove_file(&path);
        }

        self.segments.push(DiskSegment {
            file: Arc::new(Mutex::new(file)),
            start_pts,
            size: 0,
        });
        Ok(())
    }

    fn write(&mut self, pts: i64, data: &[u8]) -> io::Result<DiskPlace> {
        let need_new = self
            .segments
            .last()
            .is_none_or(|s| pts.saturating_sub(s.start_pts) >= SEGMENT_SECONDS * SECOND);
        if need_new {
            self.open_segment(pts)?;
        }
        let seg = self.segments.last_mut().unwrap();
        let offset = seg.size;
        {
            let mut guard = seg.file.lock().unwrap();
            guard.seek(SeekFrom::Start(offset))?;
            guard.write_all(data)?;
        }
        seg.size += data.len() as u64;
        Ok(DiskPlace {
            file: seg.file.clone(),
            offset,
            len: data.len(),
        })
    }

    fn drop_unused(&mut self) {
        let last = self.segments.len().saturating_sub(1);
        let mut idx = 0usize;
        self.segments.retain(|seg| {
            let keep = idx == last || Arc::strong_count(&seg.file) > 1;
            idx += 1;
            keep
        });
    }
}

pub struct Snapshot {
    pub format: Arc<VideoFormat>,
    pub video: Vec<BufferedFrame>,
    /// One chronological packet list per audio track (0 = system, 1 = mic, ...).
    pub audio_tracks: Vec<Vec<AudioPacket>>,
}

pub struct ReplayRing {
    storage: ReplayStorage,
    keep_ticks: i64,
    format: Option<Arc<VideoFormat>>,
    video: VecDeque<BufferedFrame>,
    audio_tracks: Vec<VecDeque<AudioPacket>>,
    disk: Option<DiskWriter>,
    last_video_pts: Option<i64>,
    /// A recording: nothing is dropped, `drain` takes it. Holds the parts an encoder change closed.
    parts: Option<Vec<Snapshot>>,
    /// A write to disk failed and its frame stayed in RAM. Never reset: a nearly full disk flips at every frame.
    disk_failed: bool,
    disk_error: Option<String>,
}

impl ReplayRing {
    pub fn new(
        storage: ReplayStorage,
        replay_secs: u32,
        num_audio_tracks: usize,
        temp_dir: &Path,
    ) -> io::Result<Self> {
        let disk = match storage {
            ReplayStorage::Disk => Some(DiskWriter::new(temp_dir)?),
            ReplayStorage::Ram => None,
        };
        Ok(Self {
            storage,
            keep_ticks: replay_secs.max(1) as i64 * SECOND,
            format: None,
            video: VecDeque::new(),
            audio_tracks: (0..num_audio_tracks).map(|_| VecDeque::new()).collect(),
            disk,
            last_video_pts: None,
            parts: None,
            disk_failed: false,
            disk_error: None,
        })
    }

    /// A queue in RAM that `drain` has to empty regularly.
    pub fn for_recording(num_audio_tracks: usize) -> Self {
        Self {
            storage: ReplayStorage::Ram,
            keep_ticks: i64::MAX / 2,
            format: None,
            video: VecDeque::new(),
            audio_tracks: (0..num_audio_tracks).map(|_| VecDeque::new()).collect(),
            disk: None,
            last_video_pts: None,
            parts: Some(Vec::new()),
            disk_failed: false,
            disk_error: None,
        }
    }

    /// Takes what was buffered since the last call, one entry per video format. Audio later than the video
    /// waits: it may belong to the next part, or to nothing if this is the `last` call.
    pub fn drain(&mut self, last: bool) -> Vec<Snapshot> {
        let mut parts = self.parts.as_mut().map(std::mem::take).unwrap_or_default();
        parts.extend(self.take_part(if last { i64::MAX } else { HELD_AUDIO }));
        parts
    }

    /// Takes the audio up to the last frame, and any that has waited longer than `held`.
    /// Before the first keyframe there is no format, and everything waits.
    fn take_part(&mut self, held: i64) -> Option<Snapshot> {
        let video_end = self.last_video_pts?;
        Some(Snapshot {
            format: self.format.clone()?,
            video: self.video.drain(..).collect(),
            audio_tracks: self
                .audio_tracks
                .iter_mut()
                .map(|track| {
                    let until = video_end.max(track.back().map_or(0, |a| a.pts.saturating_sub(held)));
                    track.drain(..track.partition_point(|a| a.pts <= until)).collect()
                })
                .collect(),
        })
    }

    pub fn replay_secs(&self) -> u32 {
        (self.keep_ticks / SECOND).max(1) as u32
    }

    /// Changes the retained replay duration live and immediately prunes excess GOPs and audio.
    pub fn set_replay_secs(&mut self, new_secs: u32) {
        self.keep_ticks = new_secs.max(1) as i64 * SECOND;
        self.prune_video();
        self.prune_audio();
        if let Some(d) = &mut self.disk {
            d.drop_unused();
        }
    }

    pub fn set_format(&mut self, format: VideoFormat) {
        self.video.clear();
        for track in &mut self.audio_tracks {
            track.clear();
        }
        if let Some(d) = &mut self.disk {
            d.drop_unused();
        }
        self.format = Some(Arc::new(format));
    }

    pub fn last_video_pts(&self) -> Option<i64> {
        self.last_video_pts
    }

    /// Accepts the first packet of a new or recreated encoder. It must be a keyframe later than everything
    /// buffered, otherwise nothing changes and `None` is returned. Returns whether the buffer was kept:
    /// one MP4 track has one set of parameter sets, so a different format has to start over.
    /// A recording keeps the old part for `drain` instead.
    pub fn begin_stream(&mut self, format: VideoFormat, first: &VideoPacket) -> Option<bool> {
        let after_buffer = self.last_video_pts().is_none_or(|last| first.pts > last);
        if !first.key || format.header.is_empty() || !after_buffer {
            return None;
        }
        let gap = self.last_video_pts.map_or(0, |last| first.pts - last);
        let kept = self.format.as_deref() == Some(&format) && (self.parts.is_none() || gap <= PART_GAP);
        if !kept {
            if self.parts.is_some() {
                if let Some(old) = self.take_part(i64::MAX) {
                    self.parts.as_mut().expect("checked above").push(old);
                }
                // The sound of the gap has no picture in either part.
                for track in &mut self.audio_tracks {
                    track.retain(|a| a.pts >= first.pts - SECOND / 5);
                }
                self.format = Some(Arc::new(format));
            } else {
                self.set_format(format);
            }
        }
        Some(kept)
    }

    pub fn format(&self) -> Option<Arc<VideoFormat>> {
        self.format.clone()
    }

    pub fn push_video(&mut self, packet: VideoPacket) {
        let payload = if self.storage == ReplayStorage::Disk {
            if let Some(disk) = &mut self.disk {
                match disk.write(packet.pts, &packet.data) {
                    Ok(place) => FramePayload::Disk(place),
                    Err(error) => {
                        if !std::mem::replace(&mut self.disk_failed, true) {
                            self.disk_error = Some(error.to_string());
                        }
                        FramePayload::Memory(packet.data)
                    }
                }
            } else {
                FramePayload::Memory(packet.data)
            }
        } else {
            FramePayload::Memory(packet.data)
        };

        self.last_video_pts = Some(packet.pts);
        let is_key = packet.key;
        self.video.push_back(BufferedFrame {
            pts: packet.pts,
            dts: packet.dts,
            key: is_key,
            payload,
        });

        if is_key {
            self.prune_video();
            if let Some(d) = &mut self.disk {
                d.drop_unused();
            }
        }
    }

    /// Why the disk did not take video, only the first time.
    pub fn take_disk_error(&mut self) -> Option<String> {
        self.disk_error.take()
    }

    pub fn push_audio(&mut self, track_index: usize, packet: AudioPacket) {
        if let Some(track) = self.audio_tracks.get_mut(track_index) {
            track.push_back(packet);
            self.prune_audio_track(track_index);
        }
    }

    /// Approximate compressed bytes currently held in RAM (excludes disk-offloaded video).
    pub fn memory_bytes(&self) -> usize {
        let video_bytes: usize = self
            .video
            .iter()
            .map(|f| match &f.payload {
                FramePayload::Memory(d) => d.len(),
                FramePayload::Disk(_) => 0,
            })
            .sum();
        let audio_bytes: usize = self
            .audio_tracks
            .iter()
            .flat_map(|t| t.iter())
            .map(|a| a.data.len())
            .sum();
        video_bytes + audio_bytes
    }

    /// Active disk segment file count.
    pub fn disk_segment_count(&self) -> usize {
        self.disk.as_ref().map_or(0, |d| d.segments.len())
    }

    pub fn buffered_duration_secs(&self) -> f64 {
        match (self.video.front(), self.video.back()) {
            (Some(first), Some(last)) => (last.pts - first.pts).max(0) as f64 / SECOND as f64,
            _ => 0.0,
        }
    }

    /// Returns a keyframe-aligned snapshot covering at most `replay_secs` (plus up to 1 GOP margin).
    pub fn snapshot(&self) -> Option<Snapshot> {
        let format = self.format.clone()?;
        let last = self.video.back()?;
        let cutoff = last.pts - self.keep_ticks;

        let start_idx = self.start_index(cutoff)?;
        let start_pts = self.video[start_idx].pts;
        let video: Vec<BufferedFrame> = self.video.iter().skip(start_idx).cloned().collect();
        let audio_tracks = self
            .audio_tracks
            .iter()
            .map(|t| {
                t.iter()
                    .filter(|a| a.pts >= start_pts - SECOND / 5)
                    .cloned()
                    .collect()
            })
            .collect();

        Some(Snapshot {
            format,
            video,
            audio_tracks,
        })
    }

    /// Adds to `snap` what arrived after it was taken: the frames before `until`, and the sound up to the end of the
    /// last one. `false`: some of it is still to come.
    pub fn extend(&self, snap: &mut Snapshot, until: i64) -> bool {
        // Another format started the buffer over.
        if !self.format.as_ref().is_some_and(|format| Arc::ptr_eq(format, &snap.format)) {
            return true;
        }
        let Some(first) = snap.video.first().map(|frame| frame.pts) else { return true };
        let frame = SECOND / i64::from(snap.format.fps.max(1));
        let last = snap.video.last().map_or(first, |frame| frame.pts);
        let new = self.video.partition_point(|frame| frame.pts <= last);
        snap.video.extend(self.video.range(new..).take_while(|frame| frame.pts < until).cloned());

        let end = snap.video.last().map_or(first, |frame| frame.pts) + frame;
        let mut complete = self.last_video_pts.is_some_and(|last| last + frame >= until);
        for (track, taken) in self.audio_tracks.iter().zip(&mut snap.audio_tracks) {
            let last = taken.last().map_or(first - SECOND / 5, |packet| packet.pts);
            let new = track.partition_point(|packet| packet.pts <= last);
            taken.extend(track.range(new..).take_while(|packet| packet.pts < end).cloned());
            complete &= taken.last().is_some_and(|packet| packet.end() >= end);
        }
        complete
    }

    /// The keyframe to start from: the one `cutoff` plays from, or the first one buffered. If `cutoff` falls
    /// where there is no picture, the one after the hole, or a clip would begin with a frozen image.
    fn start_index(&self, cutoff: i64) -> Option<usize> {
        let mut start = self.video.iter().position(|f| f.key)?;
        for (i, f) in self.video.iter().enumerate().skip(start + 1).filter(|(_, f)| f.key) {
            if f.pts > cutoff && self.video[i - 1].pts >= cutoff - SECOND / 5 {
                break;
            }
            start = i;
            if f.pts > cutoff {
                break;
            }
        }
        Some(start)
    }

    fn prune_video(&mut self) {
        // Only `drain` takes frames from a recording: a batch can begin in the middle of a GOP.
        if self.parts.is_some() {
            return;
        }
        let Some(newest) = self.video.back().map(|f| f.pts) else {
            return;
        };
        let oldest_wanted = newest - self.keep_ticks;
        // Playback must begin at a keyframe, so drop whole GOPs only.
        if let Some(start) = self.start_index(oldest_wanted) {
            self.video.drain(..start);
        }
    }

    fn prune_audio(&mut self) {
        for i in 0..self.audio_tracks.len() {
            self.prune_audio_track(i);
        }
    }

    fn prune_audio_track(&mut self, track_index: usize) {
        // `drain` empties a recording, and its audio outlives the video while capture recovers.
        if self.parts.is_some() {
            return;
        }
        let track = &mut self.audio_tracks[track_index];
        let Some(newest) = track.back().map(|a| a.pts) else {
            return;
        };
        let recent = newest - self.keep_ticks - SECOND;
        let Some((first, last)) = self.video.front().zip(self.video.back()).map(|(f, l)| (f.pts, l.pts)) else {
            track.drain(..track.partition_point(|a| a.pts < recent));
            return;
        };
        track.drain(..track.partition_point(|a| a.pts < first - SECOND));
        // While video is stopped (a locked screen has no time limit) keep the sound of the buffered picture and
        // the newest `replay_secs`, and drop what is between them.
        let after_video = track.partition_point(|a| a.pts <= last + SECOND);
        let recent = track.partition_point(|a| a.pts < recent);
        if after_video < recent {
            track.drain(after_video..recent);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_format() -> VideoFormat {
        VideoFormat {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_bps: 20_000_000,
            hevc: false,
            header: vec![0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3],
        }
    }

    fn push_synthetic(ring: &mut ReplayRing, total_secs: u32, payload_len: usize) {
        let payload: Arc<[u8]> = vec![0xAB; payload_len].into();
        for s in 0..total_secs {
            let pts = s as i64 * SECOND;
            ring.push_video(VideoPacket {
                pts,
                dts: pts,
                key: true, // 1 s GOP
                data: payload.clone(),
            });
            ring.push_audio(
                0,
                AudioPacket {
                    pts,
                    data: Arc::from(vec![1u8; 480].as_slice()),
                },
            );
            ring.push_audio(
                1,
                AudioPacket {
                    pts,
                    data: Arc::from(vec![2u8; 480].as_slice()),
                },
            );
        }
    }

    #[test]
    fn a_snapshot_takes_what_arrives_later_up_to_the_moment_it_was_asked_for() {
        let mut ring = ReplayRing::new(ReplayStorage::Ram, 60, 2, Path::new("")).unwrap();
        ring.set_format(test_format());
        let frame = |n: i64| VideoPacket { pts: n * SECOND / 60, dts: n * SECOND / 60, key: n % 60 == 0, data: vec![0; 8].into() };
        // 20 ms each.
        let sound = |n: i64| AudioPacket { pts: n * SECOND / 50, data: vec![0; 3840].into() };
        (0..60).for_each(|n| ring.push_video(frame(n)));
        (0..48).for_each(|n| ring.push_audio(0, sound(n)));
        // The second track has nothing yet.
        let mut snap = ring.snapshot().unwrap();
        let asked = 62 * SECOND / 60 + 1;
        assert!(!ring.extend(&mut snap, asked));
        (60..66).for_each(|n| ring.push_video(frame(n)));
        (48..60).for_each(|n| ring.push_audio(0, sound(n)));
        assert!(!ring.extend(&mut snap, asked), "the second track is still missing");
        (0..60).for_each(|n| ring.push_audio(1, sound(n)));
        assert!(ring.extend(&mut snap, asked));
        assert!(ring.extend(&mut snap, asked), "nothing is added twice");
        assert_eq!(snap.video.iter().map(|frame| frame.pts).collect::<Vec<_>>(), (0..63).map(|n| n * SECOND / 60).collect::<Vec<_>>());
        for track in &snap.audio_tracks {
            assert_eq!(track.iter().map(|packet| packet.pts).collect::<Vec<_>>(), (0..53).map(|n| n * SECOND / 50).collect::<Vec<_>>());
        }
        // A new encoder with other settings: the old clip is as complete as it will be.
        ring.set_format(test_format());
        assert!(ring.extend(&mut snap, 10 * SECOND));
        assert_eq!(snap.video.len(), 63);
    }

    #[test]
    fn disk_mode_keeps_ram_minimal_and_reads_back_identical() {
        let tmp = tempfile::tempdir().unwrap();
        let mut ring = ReplayRing::new(ReplayStorage::Disk, 300, 2, tmp.path()).unwrap();
        ring.set_format(test_format());
        push_synthetic(&mut ring, 60, 4096);

        assert!(ring.disk_segment_count() >= 10);
        // Video payload (60 * 4096 = 245 KB) must be offloaded to disk, not in RAM.
        assert!(ring.memory_bytes() < 64 * 1024, "unexpected RAM bytes: {}", ring.memory_bytes());

        let snap = ring.snapshot().unwrap();
        assert!(snap.video[0].key);
        let first = snap.video[0].load().unwrap();
        assert_eq!(first.data.len(), 4096);
        assert_eq!(first.data[0], 0xAB);
        assert_eq!(snap.audio_tracks.len(), 2);
        assert_eq!(snap.audio_tracks[0].len(), snap.audio_tracks[1].len());
    }

    #[test]
    fn live_shrink_replay_secs_prunes_immediately_and_bounds_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let mut ring = ReplayRing::new(ReplayStorage::Disk, 300, 2, tmp.path()).unwrap();
        ring.set_format(test_format());
        push_synthetic(&mut ring, 120, 2048);

        assert!((ring.buffered_duration_secs() - 119.0).abs() < 0.01);

        // Shrink live from 300 s -> 10 s: excess GOPs and disk segments must vanish immediately.
        ring.set_replay_secs(10);
        let dur = ring.buffered_duration_secs();
        assert!((10.0..=12.0).contains(&dur), "expected ~10-12s after shrink, got {dur}");
        assert!(ring.disk_segment_count() <= 4, "stale segments kept: {}", ring.disk_segment_count());

        let snap = ring.snapshot().unwrap();
        let snap_dur = (snap.video.last().unwrap().pts - snap.video[0].pts) as f64 / SECOND as f64;
        assert!((10.0..=12.0).contains(&snap_dur), "snapshot duration out of bounds: {snap_dur}");
        assert!(snap.video[0].key);
    }

    fn packet(pts: i64, key: bool) -> VideoPacket {
        VideoPacket { pts, dts: pts, key, data: Arc::from([7u8; 64].as_slice()) }
    }

    #[test]
    fn recreated_encoder_with_the_same_header_continues_the_buffer() {
        let tmp = tempfile::tempdir().unwrap();
        let mut ring = ReplayRing::new(ReplayStorage::Disk, 300, 2, tmp.path()).unwrap();
        assert_eq!(ring.begin_stream(test_format(), &packet(0, true)), Some(false));
        push_synthetic(&mut ring, 20, 1024);

        // Not a keyframe, or not later than the buffer: refused and nothing is lost.
        assert_eq!(ring.begin_stream(test_format(), &packet(22 * SECOND, false)), None);
        assert_eq!(ring.begin_stream(test_format(), &packet(19 * SECOND, true)), None);

        // Audio never stopped during the 3 s without video.
        for s in 20..23 {
            for track in 0..2 {
                ring.push_audio(track, AudioPacket { pts: s * SECOND, data: Arc::from([1u8; 480].as_slice()) });
            }
        }
        let first = packet(22 * SECOND, true);
        assert_eq!(ring.begin_stream(test_format(), &first), Some(true));
        ring.push_video(first);
        ring.push_video(packet(22 * SECOND + SECOND / 60, false));

        let snap = ring.snapshot().unwrap();
        assert_eq!(snap.video[0].pts, 0);
        assert!(snap.video.windows(2).all(|w| w[1].pts > w[0].pts));
        assert!(snap.video[20].key && snap.video[20].pts == 22 * SECOND);
        for track in &snap.audio_tracks {
            assert!(track.windows(2).all(|w| w[1].pts > w[0].pts));
            assert_eq!((track[0].pts, track.last().unwrap().pts), (0, 22 * SECOND));
        }
    }

    #[test]
    fn recreated_encoder_with_another_header_starts_over() {
        let tmp = tempfile::tempdir().unwrap();
        let mut ring = ReplayRing::new(ReplayStorage::Ram, 300, 2, tmp.path()).unwrap();
        ring.set_format(test_format());
        push_synthetic(&mut ring, 20, 1024);
        let mut other = test_format();
        other.header.push(9);
        let first = packet(22 * SECOND, true);
        assert_eq!(ring.begin_stream(other, &first), Some(false));
        ring.push_video(first);
        let snap = ring.snapshot().unwrap();
        assert_eq!((snap.video.len(), snap.video[0].pts), (1, 22 * SECOND));
    }

    #[test]
    fn a_recording_loses_nothing_when_the_header_changes() {
        let mut ring = ReplayRing::for_recording(2);
        let audio = |ring: &mut ReplayRing, pts| (0..2).for_each(|t| ring.push_audio(t, AudioPacket { pts, data: Arc::from([1u8; 480].as_slice()) }));
        // Audio from before the first keyframe waits for a part to belong to.
        audio(&mut ring, SECOND);
        assert!(ring.drain(false).is_empty());
        assert_eq!(ring.begin_stream(test_format(), &packet(SECOND, true)), Some(false));
        ring.push_video(packet(SECOND, true));
        let parts = ring.drain(false);
        assert_eq!((parts.len(), parts[0].video.len(), parts[0].audio_tracks[1].len()), (1, 1, 1));

        // Emptied, but a frame that is not later than the last one is still refused.
        assert_eq!(ring.begin_stream(test_format(), &packet(SECOND, true)), None);
        ring.push_video(packet(2 * SECOND, false));
        audio(&mut ring, 2 * SECOND);
        audio(&mut ring, 3 * SECOND);
        audio(&mut ring, 5 * SECOND);
        // Drained before the new encoder's first keyframe arrives: its audio must still be there for it.
        let parts = ring.drain(false);
        assert_eq!((parts.len(), parts[0].video[0].pts, parts[0].audio_tracks[0].len()), (1, 2 * SECOND, 1));
        let mut other = test_format();
        other.header.push(9);
        let first = packet(5 * SECOND, true);
        assert_eq!(ring.begin_stream(other.clone(), &first), Some(false));
        ring.push_video(first);
        let parts = ring.drain(false);
        assert_eq!(parts.len(), 2);
        assert_eq!((&*parts[0].format, parts[0].video.len(), parts[0].audio_tracks[0].len()), (&test_format(), 0, 0));
        assert_eq!((&*parts[1].format, parts[1].video[0].pts, parts[1].audio_tracks[0].len()), (&other, 5 * SECOND, 1));
        assert_eq!(ring.memory_bytes(), 0);

        // A batch that begins in the middle of a GOP keeps the frames before its keyframe.
        ring.push_video(packet(5 * SECOND + 1, false));
        ring.push_video(packet(5 * SECOND + 2, true));
        assert_eq!(ring.drain(false)[0].video.len(), 2);

        // No more video: the sound waits, but not for ever, and the end has none without a picture.
        (6..60).for_each(|s| audio(&mut ring, s * SECOND));
        let parts = ring.drain(false);
        assert_eq!(parts[0].audio_tracks[0].last().unwrap().pts, 29 * SECOND);
        assert!(ring.drain(true)[0].audio_tracks[0].is_empty());

        // The same encoder settings after a long gap (the PC slept) also begin a new part.
        assert_eq!(ring.begin_stream(other.clone(), &packet(64 * SECOND, true)), Some(true));
        assert_eq!(ring.begin_stream(other, &packet(66 * SECOND, true)), Some(false));
    }

    fn push_second(ring: &mut ReplayRing, s: i64, with_video: bool) {
        if with_video {
            ring.push_video(packet(s * SECOND, true));
        }
        (0..2).for_each(|t| ring.push_audio(t, AudioPacket { pts: s * SECOND, data: Arc::from([1u8; 480].as_slice()) }));
    }

    #[test]
    fn a_long_stall_bounds_the_audio_and_leaves_no_frozen_picture() {
        let tmp = tempfile::tempdir().unwrap();
        let mut ring = ReplayRing::new(ReplayStorage::Ram, 30, 2, tmp.path()).unwrap();
        ring.set_format(test_format());
        (0..60).for_each(|s| push_second(&mut ring, s, true));
        let normal = ring.memory_bytes();
        // One hour locked. A clip saved meanwhile still has the sound of its picture.
        (60..3660).for_each(|s| push_second(&mut ring, s, false));
        assert!(ring.memory_bytes() < normal * 3, "{} against {normal}", ring.memory_bytes());
        let snap = ring.snapshot().unwrap();
        assert_eq!((snap.video[0].pts, snap.audio_tracks[0][0].pts), (29 * SECOND, 29 * SECOND));
        assert!(snap.audio_tracks[0].iter().filter(|a| a.pts < 60 * SECOND).count() == 31);

        // Back: the old picture is an hour away from this one, so it is not part of the last 30 s.
        (3660..3670).for_each(|s| push_second(&mut ring, s, true));
        let snap = ring.snapshot().unwrap();
        assert_eq!((snap.video[0].pts, snap.video.len()), (3660 * SECOND, 10));
        assert_eq!(snap.audio_tracks[1][0].pts, 3660 * SECOND);
    }

    #[test]
    fn a_short_stall_inside_the_window_keeps_both_sides() {
        let tmp = tempfile::tempdir().unwrap();
        let mut ring = ReplayRing::new(ReplayStorage::Ram, 30, 2, tmp.path()).unwrap();
        ring.set_format(test_format());
        (0..60).for_each(|s| push_second(&mut ring, s, !(45..50).contains(&s)));
        let snap = ring.snapshot().unwrap();
        assert_eq!((snap.video[0].pts, snap.video.len()), (29 * SECOND, 26));
        assert!(snap.audio_tracks[0].windows(2).all(|w| w[1].pts - w[0].pts == SECOND));
    }

    #[test]
    fn a_disk_failure_is_reported_once_and_loses_no_frame() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("gone");
        let mut ring = ReplayRing::new(ReplayStorage::Disk, 30, 2, &dir).unwrap();
        ring.set_format(test_format());
        std::fs::remove_dir(&dir).unwrap();
        ring.push_video(packet(0, true));
        ring.push_video(packet(SECOND, false));
        assert!(ring.take_disk_error().is_some() && ring.take_disk_error().is_none());
        assert_eq!((ring.snapshot().unwrap().video.len(), ring.memory_bytes()), (2, 128));
        std::fs::create_dir(&dir).unwrap();
        ring.push_video(packet(2 * SECOND, false));
        assert_eq!((ring.memory_bytes(), ring.disk_segment_count()), (128, 1));
        // Failing again after a good write is not news.
        ring.disk = Some(DiskWriter { dir: tmp.path().join("missing"), segments: Vec::new(), counter: 0 });
        ring.push_video(packet(3 * SECOND, false));
        assert_eq!((ring.take_disk_error(), ring.memory_bytes()), (None, 192));
    }

    #[test]
    fn ram_mode_shrink_30_to_10_seconds() {
        let tmp = tempfile::tempdir().unwrap();
        let mut ring = ReplayRing::new(ReplayStorage::Ram, 30, 2, tmp.path()).unwrap();
        ring.set_format(test_format());
        push_synthetic(&mut ring, 35, 1024);

        let before = ring.buffered_duration_secs();
        assert!((30.0..=32.0).contains(&before), "got {before}");

        ring.set_replay_secs(10);
        let after = ring.buffered_duration_secs();
        assert!((10.0..=12.0).contains(&after), "got {after}");
        assert_eq!(ring.disk_segment_count(), 0);
    }
}
