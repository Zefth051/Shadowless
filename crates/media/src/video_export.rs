use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::{process, CancellationToken, ExportSettings, MediaError, VideoCodec};

#[cfg(test)]
#[path = "video_export/precise_tests.rs"]
mod precise_tests;

#[derive(Clone, Copy, Default)]
struct VideoEncoders {
    x264: bool,
    openh264: bool,
    x265: bool,
    kvazaar: bool,
}

impl VideoEncoders {
    fn detect(ffmpeg: &Path, cancel: &CancellationToken) -> Result<Self, MediaError> {
        // Core creates a new MediaService for each request, so share the cache across services.
        static CACHE: OnceLock<Mutex<HashMap<PathBuf, VideoEncoders>>> = OnceLock::new();
        let mut cache = CACHE.get_or_init(Mutex::default).lock().unwrap();
        cancel.check()?;
        if let Some(&encoders) = cache.get(ffmpeg) {
            return Ok(encoders);
        }
        let mut command = Command::new(ffmpeg);
        command.args(["-hide_banner", "-encoders"]);
        let output = process::run(
            command,
            cancel,
            Duration::from_secs(5),
            process::read_probe,
            || {},
        )?;
        let encoders = Self::parse(&String::from_utf8_lossy(&output));
        cache.insert(ffmpeg.to_owned(), encoders);
        Ok(encoders)
    }

    fn parse(list: &str) -> Self {
        let mut encoders = Self::default();
        for line in list.lines() {
            let mut columns = line.split_whitespace();
            if !columns.next().is_some_and(|flags| flags.starts_with('V')) {
                continue;
            }
            match columns.next() {
                Some("libx264") => encoders.x264 = true,
                Some("libopenh264") => encoders.openh264 = true,
                Some("libx265") => encoders.x265 = true,
                Some("libkvazaar") => encoders.kvazaar = true,
                _ => {}
            }
        }
        encoders
    }

    fn select(self, requested: Option<VideoCodec>) -> Result<VideoEncoder, MediaError> {
        if requested == Some(VideoCodec::Hevc) && self.x265 {
            Ok(VideoEncoder::X265)
        } else if requested == Some(VideoCodec::Hevc) && self.kvazaar {
            Ok(VideoEncoder::Kvazaar)
        } else if self.x264 {
            Ok(VideoEncoder::X264)
        } else if self.openh264 {
            Ok(VideoEncoder::OpenH264)
        } else {
            Err(MediaError::Invalid(
                "FFmpeg has no supported video encoder for this export",
            ))
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum VideoEncoder {
    X264,
    OpenH264,
    X265,
    /// HEVC of the LGPL FFmpeg that Shadowless ships. It only accepts sizes that are multiples of 8.
    Kvazaar,
    Vp9,
}

impl VideoEncoder {
    pub(crate) fn for_export(
        ffmpeg: &Path,
        format: &str,
        requested: Option<VideoCodec>,
        cancel: &CancellationToken,
    ) -> Result<Self, MediaError> {
        if format == "webm" {
            return Ok(Self::Vp9);
        }
        VideoEncoders::detect(ffmpeg, cancel)?.select(requested)
    }

    pub(crate) fn add_args(
        self,
        command: &mut Command,
        format: &str,
        settings: &ExportSettings,
        openh264_bps: Option<u64>,
    ) {
        match self {
            Self::X264 => command.args(["-c:v", "libx264", "-preset", "veryfast"]),
            Self::X265 => command.args(["-c:v", "libx265", "-preset", "veryfast"]),
            Self::Kvazaar => command.args(["-c:v", "libkvazaar"]),
            Self::OpenH264 => command.args([
                "-c:v",
                "libopenh264",
                "-profile:v",
                "high",
                "-allow_skip_frames",
                "0",
            ]),
            Self::Vp9 => {
                command.args(["-c:v", "libvpx-vp9", "-deadline", "good", "-cpu-used", "4"])
            }
        };
        command.args(["-pix_fmt", "yuv420p"]);
        match (settings.video_kbps, &self) {
            (_, Self::OpenH264) => command
                .arg("-b:v")
                .arg(openh264_bps.expect("OpenH264 bitrate").to_string()),
            (Some(kbps), _) => command.arg("-b:v").arg(format!("{kbps}k")),
            (None, Self::X264) => command.args(["-crf", "18"]),
            (None, Self::X265) => command.args(["-crf", "22"]),
            (None, Self::Vp9) => command.args(["-crf", "30", "-b:v", "0"]),
            (None, Self::Kvazaar) => command.args(["-kvazaar-params", "preset=ultrafast,qp=22"]),
        };
        if matches!(self, Self::Kvazaar) {
            let height = settings.max_height.map_or("ih".to_owned(), |height| format!("min(ih,{height})"));
            command.arg("-vf").arg(format!("scale='trunc(iw*{height}/ih/8)*8':'trunc({height}/8)*8'"));
        } else if let Some(height) = settings.max_height {
            command
                .arg("-vf")
                .arg(format!("scale=-2:'min(ih,{height})'"));
        }
        if matches!(self, Self::X265 | Self::Kvazaar) && format == "mp4" {
            command.args(["-tag:v", "hvc1"]);
        }
    }

    pub(crate) fn openh264_bitrate(
        self,
        settings: &ExportSettings,
        source_height: u32,
        stream_bitrate: Option<&str>,
        container_bitrate: Option<u64>,
    ) -> Option<u64> {
        if !matches!(self, Self::OpenH264) {
            return None;
        }
        if let Some(kbps) = settings.video_kbps {
            return Some(u64::from(kbps) * 1000);
        }
        let height = source_height.min(settings.max_height.unwrap_or(u32::MAX));
        // Floor by output height for high-motion captures. Leave headroom for source bitrates up to 60 Mb/s.
        let floor = match height {
            1440.. => 28_000_000,
            1080.. => 16_000_000,
            720.. => 8_000_000,
            _ => 500_000,
        };
        let bitrate = stream_bitrate
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|&bps| bps > 0)
            .or(container_bitrate.filter(|&bps| bps > 0))
            .unwrap_or(5_000_000);
        Some(bitrate.clamp(floor, 60_000_000))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const X264: &str = " V....D libx264   H.264 / AVC (codec h264)\n";
    const OPENH264: &str = " V..... libopenh264   OpenH264 H.264 (codec h264)\n";
    const KVAZAAR: &str = " V....D libkvazaar   libkvazaar H.265 / HEVC (codec hevc)\n";
    const X265: &str = " V....D libx265   H.265 / HEVC (codec hevc)\n";

    fn args(
        list: &str,
        settings: &ExportSettings,
        stream: Option<&str>,
        container: Option<u64>,
    ) -> Vec<String> {
        let encoder = VideoEncoders::parse(list)
            .select(settings.video_codec)
            .unwrap();
        let mut command = Command::new("ffmpeg");
        let bitrate = encoder.openh264_bitrate(settings, 480, stream, container);
        encoder.add_args(&mut command, "mp4", settings, bitrate);
        command
            .get_args()
            .map(|arg| arg.to_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn prefers_x264_with_existing_quality_and_explicit_bitrate_options() {
        let list = format!("Encoders:\n{OPENH264}{X264}");
        let settings = ExportSettings::default();
        assert_eq!(
            args(&list, &settings, Some("1200000"), None),
            ["-c:v", "libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p", "-crf", "18"]
        );
        let settings = ExportSettings {
            video_kbps: Some(1500),
            ..settings
        };
        assert_eq!(
            args(&list, &settings, None, None),
            ["-c:v", "libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p", "-b:v", "1500k"]
        );
    }

    #[test]
    fn openh264_uses_bitrate_without_x264_options() {
        let list = format!("Encoders:\n V....D libx264rgb  H.264 RGB\n{OPENH264}");
        let defaults = ExportSettings::default();
        let explicit = ExportSettings {
            video_kbps: Some(400),
            max_height: Some(720),
            ..Default::default()
        };
        assert_eq!(
            args(&list, &explicit, Some("2400000"), Some(3_000_000)),
            [
                "-c:v",
                "libopenh264",
                "-profile:v",
                "high",
                "-allow_skip_frames",
                "0",
                "-pix_fmt",
                "yuv420p",
                "-b:v",
                "400000",
                "-vf",
                "scale=-2:'min(ih,720)'"
            ]
        );

        for (stream, container, target) in [
            (Some("2400000"), Some(3_000_000), "2400000"),
            (Some("N/A"), Some(3_000_000), "3000000"),
            (Some("0"), Some(3_000_000), "3000000"),
            (Some("15000"), None, "500000"),
            (None, Some(100_000_000), "60000000"),
            (None, None, "5000000"),
        ] {
            assert_eq!(
                args(&list, &defaults, stream, container),
                [
                    "-c:v",
                    "libopenh264",
                    "-profile:v",
                    "high",
                    "-allow_skip_frames",
                    "0",
                    "-pix_fmt",
                    "yuv420p",
                    "-b:v",
                    target
                ]
            );
        }
    }

    #[test]
    fn hevc_uses_x265_when_available_and_falls_back_to_h264() {
        let settings = ExportSettings {
            video_codec: Some(VideoCodec::Hevc),
            ..Default::default()
        };
        assert_eq!(
            args(&format!("{OPENH264}{X265}"), &settings, None, None),
            [
                "-c:v", "libx265", "-preset", "veryfast", "-pix_fmt", "yuv420p", "-crf", "22",
                "-tag:v", "hvc1"
            ]
        );
        assert_eq!(
            args(&format!("{OPENH264}{KVAZAAR}"), &settings, None, None),
            [
                "-c:v", "libkvazaar", "-pix_fmt", "yuv420p", "-kvazaar-params", "preset=ultrafast,qp=22",
                "-vf", "scale='trunc(iw*ih/ih/8)*8':'trunc(ih/8)*8'", "-tag:v", "hvc1"
            ]
        );
        assert_eq!(
            args(X264, &settings, None, None),
            ["-c:v", "libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p", "-crf", "18"]
        );
        assert_eq!(
            args(OPENH264, &settings, None, None),
            [
                "-c:v",
                "libopenh264",
                "-profile:v",
                "high",
                "-allow_skip_frames",
                "0",
                "-pix_fmt",
                "yuv420p",
                "-b:v",
                "5000000"
            ]
        );
        assert!(VideoEncoders::parse(" A..... libx264")
            .select(settings.video_codec)
            .is_err());
    }

    #[test]
    fn openh264_keeps_headroom_for_high_motion_hd() {
        let settings = ExportSettings::default();
        for (height, source, target) in [
            (1080, "8000000", 16_000_000),
            (1440, "20000000", 28_000_000),
            (1440, "42000000", 42_000_000),
        ] {
            assert_eq!(
                VideoEncoder::OpenH264.openh264_bitrate(&settings, height, Some(source), None),
                Some(target)
            );
        }
    }
}
