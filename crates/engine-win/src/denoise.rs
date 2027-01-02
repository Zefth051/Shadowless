//! Noise suppression for the microphone: RNNoise (`nnnoiseless`), 48 kHz in frames of 10 ms.

use crate::audio::{BLOCK_ALIGN, DRIFT_TOLERANCE, SAMPLE_RATE};
use crate::SECOND;
use nnnoiseless::DenoiseState;

const FRAME: usize = DenoiseState::FRAME_SIZE;

/// Takes stereo S16LE of any length and returns the same sound, later but with the time it was captured.
pub(crate) struct Denoiser {
    /// One per channel: the model remembers what it heard. Its samples are `f32` in the range of an `i16`.
    states: [Box<DenoiseState<'static>>; 2],
    /// Less than one frame, per channel.
    pending: [Vec<f32>; 2],
    /// The model returns each frame one frame late. Its first output is only a fade-in and is left out.
    primed: bool,
    /// Time of the next packet when none is missing.
    next_ts: i64,
}

impl Denoiser {
    pub fn new() -> Self {
        Self { states: [DenoiseState::new(), DenoiseState::new()], pending: Default::default(), primed: false, next_ts: 0 }
    }

    /// Frames that came in and did not go out yet.
    fn held(&self) -> usize {
        self.pending[0].len() + if self.primed { FRAME } else { 0 }
    }

    /// What can go out now, as the time of its first frame and the sound. After a gap, what was held goes first.
    pub fn push(&mut self, ts: i64, pcm: &[u8]) -> Vec<(i64, Vec<u8>)> {
        let mut out = Vec::new();
        if self.held() > 0 && (ts - self.next_ts).abs() > DRIFT_TOLERANCE {
            out.push(self.flush());
        }
        let start = ts - frames_to_time(self.held());
        for frame in pcm.chunks_exact(BLOCK_ALIGN as usize) {
            self.pending[0].push(f32::from(i16::from_le_bytes([frame[0], frame[1]])));
            self.pending[1].push(f32::from(i16::from_le_bytes([frame[2], frame[3]])));
        }
        self.next_ts = ts + frames_to_time(pcm.len() / BLOCK_ALIGN as usize);
        out.push((start, self.run()));
        out.retain(|(_, pcm)| !pcm.is_empty());
        out
    }

    /// Ends the sound so far and starts again without any memory of it.
    fn flush(&mut self) -> (i64, Vec<u8>) {
        let held = self.held();
        let start = self.next_ts - frames_to_time(held);
        for channel in &mut self.pending {
            channel.resize(channel.len().next_multiple_of(FRAME) + FRAME, 0.0);
        }
        let mut pcm = self.run();
        pcm.truncate(held * BLOCK_ALIGN as usize);
        *self = Self::new();
        (start, pcm)
    }

    /// Runs every complete frame.
    fn run(&mut self) -> Vec<u8> {
        let ready = self.pending[0].len() / FRAME * FRAME;
        let mut pcm = Vec::with_capacity(ready * BLOCK_ALIGN as usize);
        for at in (0..ready).step_by(FRAME) {
            let mut clean = [[0f32; FRAME]; 2];
            for ((state, pending), clean) in self.states.iter_mut().zip(&self.pending).zip(&mut clean) {
                state.process_frame(clean, &pending[at..at + FRAME]);
            }
            if std::mem::replace(&mut self.primed, true) {
                for (left, right) in clean[0].iter().zip(&clean[1]) {
                    // The cast saturates.
                    pcm.extend_from_slice(&(left.round() as i16).to_le_bytes());
                    pcm.extend_from_slice(&(right.round() as i16).to_le_bytes());
                }
            }
        }
        for channel in &mut self.pending {
            channel.drain(..ready);
        }
        pcm
    }
}

fn frames_to_time(frames: usize) -> i64 {
    frames as i64 * SECOND / SAMPLE_RATE
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A voice-like sound: a gliding pitch with harmonics shaped by two formants, in syllables of 300 ms with pauses of
    /// 100 ms. Peaks close to `peak`.
    pub(crate) fn voice(frame: u64, peak: f32) -> f32 {
        let t = frame as f32 / SAMPLE_RATE as f32;
        let syllable = t % 0.4;
        if syllable >= 0.3 {
            return 0.0;
        }
        let envelope = (syllable / 0.03).min((0.3 - syllable) / 0.05).min(1.0);
        // The integral of a pitch that moves between 110 and 150 Hz.
        let phase = 130.0 * t - 20.0 / (std::f32::consts::TAU * 1.5) * (std::f32::consts::TAU * 1.5 * t).cos();
        let sum: f32 = (1..=24)
            .map(|n| {
                let hz = 130.0 * n as f32;
                let formant = |center: f32, width: f32| (-((hz - center) / width).powi(2)).exp();
                let level = formant(600.0, 250.0) + 0.5 * formant(1300.0, 300.0) + 0.05;
                level * (std::f32::consts::TAU * (phase * n as f32).fract()).sin()
            })
            .sum();
        (sum / 4.0).clamp(-1.0, 1.0) * envelope * peak
    }

    /// Steady room noise, softer towards the high notes and the same on every run.
    pub(crate) fn noise(peak: f32) -> impl FnMut() -> f32 {
        let (mut seed, mut last) = (1u32, 0.0);
        move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            last = 0.8 * last + 0.2 * (seed as f32 / u32::MAX as f32 * 2.0 - 1.0) * peak;
            last
        }
    }

    fn stereo(samples: impl Iterator<Item = [f32; 2]>) -> Vec<u8> {
        samples.flatten().flat_map(|s| (s as i16).to_le_bytes()).collect()
    }

    fn channel(pcm: &[u8], index: usize) -> Vec<f32> {
        pcm.chunks_exact(4).map(|f| f32::from(i16::from_le_bytes([f[index * 2], f[index * 2 + 1]]))).collect()
    }

    pub(crate) fn rms(samples: &[f32]) -> f32 {
        (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
    }

    /// Pushes everything in packets of `size` frames and checks that the times leave no gap.
    fn denoise(pcm: &[u8], size: usize) -> Vec<u8> {
        let (mut denoiser, mut out, mut ts) = (Denoiser::new(), Vec::new(), 7 * SECOND);
        for packet in pcm.chunks(size * 4) {
            for (start, clean) in denoiser.push(ts, packet) {
                let expected = 7 * SECOND + frames_to_time(out.len() / 4);
                assert!((start - expected).abs() < SECOND / 10_000, "{start} instead of {expected}");
                out.extend(clean);
            }
            ts += frames_to_time(packet.len() / 4);
        }
        let held = denoiser.held();
        assert!(held < 2 * FRAME, "at most 20 ms late");
        out.extend(denoiser.flush().1);
        assert_eq!(out.len(), pcm.len(), "nothing lost and nothing added");
        out
    }

    #[test]
    fn voice_keeps_its_level_and_its_time_and_noise_goes_away() {
        let mut room = noise(1500.0);
        let noisy = stereo((0..4 * 48_000).map(|i| [voice(i, 16_000.0) + room(); 2]));
        let clean = channel(&denoise(&noisy, 441), 0);
        let original: Vec<f32> = (0..4 * 48_000).map(|i| voice(i, 16_000.0)).collect();
        // The model needs a moment to learn the noise.
        let (clean, original) = (&clean[96_000..], &original[96_000..]);
        let level = rms(clean) / rms(original);
        assert!((0.7..1.2).contains(&level), "level {level}");
        let score = |lag: i64| -> f32 {
            (2_000..40_000i64).map(|i| clean[(i + lag) as usize] * original[i as usize]).sum()
        };
        let best = (-960..=960).max_by(|a, b| score(*a).total_cmp(&score(*b))).unwrap();
        assert!(best.abs() <= 48, "voice moved by {best} samples");

        let mut room = noise(1500.0);
        let hiss = stereo((0..3 * 48_000).map(|_| [room(); 2]));
        let (before, after) = (rms(&channel(&hiss, 0)[96_000..]), rms(&channel(&denoise(&hiss, 480), 0)[96_000..]));
        assert!(after < before / 10.0, "noise {before} became {after}");
    }

    #[test]
    fn the_channels_do_not_hear_each_other() {
        let left = stereo((0..48_000).map(|i| [voice(i, 16_000.0), 0.0]));
        let both = stereo((0..48_000).map(|i| [voice(i, 16_000.0); 2]));
        let (left, both) = (denoise(&left, 480), denoise(&both, 333));
        assert_eq!(channel(&left, 0), channel(&both, 0), "the other channel and the packet size change nothing");
        assert!(channel(&left, 1).iter().all(|s| *s == 0.0));
    }

    #[test]
    fn a_gap_sends_what_was_held_with_its_own_time() {
        let mut denoiser = Denoiser::new();
        let packet = stereo((0..700).map(|i| [voice(i, 16_000.0); 2]));
        assert!(denoiser.push(0, &packet).is_empty(), "the first frame is only the fade-in");
        let out = denoiser.push(SECOND, &packet);
        assert_eq!(out.iter().map(|(ts, pcm)| (*ts, pcm.len())).collect::<Vec<_>>(), [(0, packet.len())]);
        assert_eq!(denoiser.push(SECOND + frames_to_time(700), &packet)[0].0, SECOND);
    }
}
