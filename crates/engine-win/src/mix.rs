//! Adds several audio inputs into one recorded track.
//!
//! Each input arrives after its own gain, as 48 kHz stereo S16LE with the time of its first frame.

use crate::audio::{BLOCK_ALIGN, SAMPLE_RATE};
use crate::ring::AudioPacket;
use crate::SECOND;
use std::collections::VecDeque;

/// Longest packet sent out, 20 ms.
const CHUNK: usize = SAMPLE_RATE as usize / 50;
/// A longer jump (the PC slept) starts a new timeline instead of being filled with silence.
const MAX_GAP: i64 = 5 * SAMPLE_RATE;
const LIMIT: f32 = 32768.0;
/// The limiter lets go in about 100 ms.
const RELEASE: f32 = 1.0 / (SAMPLE_RATE as f32 / 10.0);

/// Lowers the level at once when a sum does not fit in 16 bits, and brings it back slowly. Sound that fits is not touched.
struct Limiter(f32);

impl Limiter {
    fn apply(&mut self, frame: [i32; 2]) -> [i16; 2] {
        let peak = frame[0].unsigned_abs().max(frame[1].unsigned_abs()) as f32;
        let allowed = if peak > LIMIT { LIMIT / peak } else { 1.0 };
        let released = self.0 + (1.0 - self.0) * RELEASE;
        // Close to 1 the steps are too small for an `f32` to move: 0.999 is 0.01 dB.
        self.0 = allowed.min(if released > 0.999 { 1.0 } else { released });
        // The cast saturates.
        frame.map(|sample| if self.0 == 1.0 { sample as f32 } else { sample as f32 * self.0 }.round() as i16)
    }
}

pub(crate) struct Mixer {
    origin: i64,
    /// Frame of `pending[0]`: everything before it was sent.
    next: i64,
    pending: VecDeque<[i32; 2]>,
    /// The frame each input has reached; `None` while it takes no part.
    ends: Vec<Option<i64>>,
    limiter: Limiter,
}

impl Mixer {
    pub(crate) fn new(origin: i64, inputs: usize) -> Self {
        Self { origin, next: 0, pending: VecDeque::new(), ends: vec![None; inputs], limiter: Limiter(1.0) }
    }

    fn frame(&self, pts: i64) -> i64 {
        ((pts - self.origin) * SAMPLE_RATE + SECOND / 2).div_euclid(SECOND)
    }

    /// The track waits for this input from `pts` on.
    pub(crate) fn join(&mut self, input: usize, pts: i64) {
        self.ends[input] = Some(self.frame(pts).max(self.next));
    }

    /// The track no longer waits for this input.
    pub(crate) fn leave(&mut self, input: usize) {
        self.ends[input] = None;
    }

    pub(crate) fn push(&mut self, input: usize, packet: &AudioPacket, out: &mut impl FnMut(AudioPacket)) {
        let mut at = self.frame(packet.pts);
        if at - (self.next + self.pending.len() as i64) > MAX_GAP {
            self.flush(out);
            (self.origin, self.next, at) = (packet.pts, 0, 0);
            self.ends.iter_mut().flatten().for_each(|end| *end = 0);
        }
        for (index, frame) in (at..).zip(packet.data.chunks_exact(BLOCK_ALIGN as usize)) {
            // Too late: that moment was already sent.
            let Ok(slot) = usize::try_from(index - self.next) else { continue };
            if slot >= self.pending.len() {
                self.pending.resize(slot + 1, [0; 2]);
            }
            self.pending[slot][0] += i32::from(i16::from_le_bytes([frame[0], frame[1]]));
            self.pending[slot][1] += i32::from(i16::from_le_bytes([frame[2], frame[3]]));
        }
        let end = at + packet.data.len() as i64 / BLOCK_ALIGN;
        self.ends[input] = Some(self.ends[input].map_or(end, |before| before.max(end)));
    }

    /// Sends what every input has already reached.
    pub(crate) fn drain(&mut self, out: &mut impl FnMut(AudioPacket)) {
        if let Some(end) = self.ends.iter().flatten().min() {
            self.send(end - self.next, out);
        }
    }

    /// Sends everything, also what some input has not reached.
    pub(crate) fn flush(&mut self, out: &mut impl FnMut(AudioPacket)) {
        self.send(self.pending.len() as i64, out);
    }

    fn send(&mut self, frames: i64, out: &mut impl FnMut(AudioPacket)) {
        let mut left = (frames.max(0) as usize).min(self.pending.len());
        while left > 0 {
            let count = left.min(CHUNK);
            let limiter = &mut self.limiter;
            let data = self.pending.drain(..count).flat_map(|frame| limiter.apply(frame)).flat_map(i16::to_le_bytes).collect();
            out(AudioPacket { pts: self.origin + self.next * SECOND / SAMPLE_RATE, data });
            self.next += count as i64;
            left -= count;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORIGIN: i64 = 1_234_567;

    fn at(frame: i64) -> i64 {
        ORIGIN + frame * SECOND / SAMPLE_RATE
    }

    fn packet(frame: i64, samples: &[i16]) -> AudioPacket {
        AudioPacket { pts: at(frame), data: samples.iter().flat_map(|s| [*s, *s]).flat_map(i16::to_le_bytes).collect() }
    }

    /// The left channel of everything `run` sent, after checking that the times have no gap.
    fn sent(run: impl FnOnce(&mut Mixer, &mut dyn FnMut(AudioPacket))) -> Vec<i16> {
        let mut mixer = Mixer::new(ORIGIN, 2);
        let mut samples = Vec::new();
        run(&mut mixer, &mut |p| {
            assert_eq!(p.pts, at(samples.len() as i64));
            samples.extend(p.data.chunks_exact(4).map(|f| i16::from_le_bytes([f[0], f[1]])));
        });
        samples
    }

    #[test]
    fn one_input_passes_through_unchanged() {
        let input: Vec<i16> = (0..3000).map(|n| (n * 37 % 65536 - 32768) as i16).collect();
        let out = sent(|mixer, mut out| {
            for (n, part) in input.chunks(441).enumerate() {
                mixer.push(0, &packet(n as i64 * 441, part), &mut out);
                mixer.drain(&mut out);
            }
        });
        assert_eq!(out, input);
    }

    #[test]
    fn inputs_are_added_at_their_own_time_and_only_when_all_have_arrived() {
        let out = sent(|mixer, mut out| {
            mixer.join(0, at(0));
            mixer.join(1, at(0));
            mixer.push(0, &packet(0, &[100; 6]), &mut out);
            mixer.drain(&mut |_| panic!("the other input has not arrived"));
            mixer.push(1, &packet(2, &[10; 2]), &mut out);
            mixer.drain(&mut out);
            // It left: nothing waits for it, and what comes late is not added to what was sent.
            mixer.leave(1);
            mixer.drain(&mut out);
            mixer.push(1, &packet(4, &[7; 4]), &mut out);
            mixer.flush(&mut out);
        });
        assert_eq!(out, [100, 100, 110, 110, 100, 100, 7, 7]);
    }

    #[test]
    fn a_sum_that_does_not_fit_is_lowered_and_the_level_comes_back() {
        let frames = SAMPLE_RATE as usize;
        let out = sent(|mixer, mut out| {
            let mut loud = vec![30_000; 100];
            loud.resize(frames, 10_000);
            mixer.push(0, &packet(0, &loud), &mut out);
            mixer.push(1, &packet(0, &vec![30_000; 100]), &mut out);
            mixer.flush(&mut out);
        });
        assert!(out[..100].iter().all(|s| *s >= 32_766), "no wrap: {:?}", &out[..4]);
        assert!(out[100] < 6_000 && out[100..].windows(2).all(|w| w[0] <= w[1]), "no jump back: {}", out[100]);
        assert_eq!(out[frames - 1], 10_000);
    }

    #[test]
    fn a_long_jump_starts_a_new_timeline_without_filling_it() {
        let mut mixer = Mixer::new(ORIGIN, 2);
        let mut out = Vec::new();
        let hour = 3600 * SAMPLE_RATE;
        mixer.push(0, &packet(0, &[1; 4]), &mut |p| out.push(p));
        mixer.push(1, &packet(0, &[1; 2]), &mut |p| out.push(p));
        mixer.push(0, &packet(hour, &[5; 4]), &mut |p| out.push(p));
        mixer.push(1, &packet(hour + 1, &[5; 3]), &mut |p| out.push(p));
        mixer.drain(&mut |p| out.push(p));
        let seen: Vec<_> = out.iter().map(|p| (p.pts, p.data.len() / 4)).collect();
        assert_eq!(seen, [(at(0), 4), (at(hour), 4)]);
    }
}
