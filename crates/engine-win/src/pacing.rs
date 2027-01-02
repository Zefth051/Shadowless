//! Counts what happens to every frame slot, so a log tells whether a choppy clip lost its frames in the capture, in
//! this loop or in the encoder.

use crate::SECOND;

/// Between two lines in the log. The first one comes earlier.
const REPORT: i64 = 60 * SECOND;
const FIRST_REPORT: i64 = 10 * SECOND;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Acquire,
    Convert,
    Poll,
}

#[derive(Debug)]
pub struct Pacing {
    fps: u32,
    started: i64,
    next_report: i64,
    last_packet: Option<i64>,
    counts: Counts,
}

#[derive(Debug, Default)]
struct Counts {
    /// Frame slots that went by.
    slots: u64,
    /// New images the screen delivered.
    captured: u64,
    /// Images handed to the encoder, and how many of them repeat the previous one (nothing moved).
    submitted: u64,
    repeated: u64,
    /// Packets the encoder returned.
    encoded: u64,
    /// Slots without a frame: the encoder took nothing, or the loop itself was late.
    busy: u64,
    late: u64,
    /// Longest distance between two packets, and longest time in each stage.
    gap: i64,
    stages: [i64; 3],
}

impl Pacing {
    pub fn new(fps: u32, now: i64) -> Self {
        Self { fps, started: now, next_report: now + FIRST_REPORT, last_packet: None, counts: Counts::default() }
    }

    /// The loop moved on by `slots` frame slots; more than one means it was late.
    pub fn slots(&mut self, slots: i64) {
        self.counts.slots += slots.max(0) as u64;
        self.counts.late += (slots - 1).max(0) as u64;
    }

    pub fn captured(&mut self) {
        self.counts.captured += 1;
    }

    pub fn submitted(&mut self, is_new: bool) {
        self.counts.submitted += 1;
        self.counts.repeated += u64::from(!is_new);
    }

    pub fn encoder_busy(&mut self) {
        self.counts.busy += 1;
    }

    pub fn packet(&mut self, pts: i64) {
        self.counts.encoded += 1;
        if let Some(last) = self.last_packet.replace(pts) {
            self.counts.gap = self.counts.gap.max(pts - last);
        }
    }

    pub fn spent(&mut self, stage: Stage, time: i64) {
        let longest = &mut self.counts.stages[stage as usize];
        *longest = time.max(*longest);
    }

    /// The line to log when one is due.
    pub fn due(&mut self, now: i64) -> Option<String> {
        (now >= self.next_report).then(|| self.report(now))
    }

    /// Describes the time since the last report and starts over.
    pub fn report(&mut self, now: i64) -> String {
        let c = std::mem::take(&mut self.counts);
        let seconds = ((now - self.started) as f64 / SECOND as f64).max(0.001);
        self.started = now;
        self.next_report = now + REPORT;
        let ms = |time: i64| time as f64 / 10_000.0;
        format!(
            "pacing {seconds:.0}s: target={} encoded={:.1} fps captured={} submitted={} repeated={} packets={} \
             dropped={} (encoder_busy={} late={}) of {} longest_gap={:.0}ms max_ms acquire={:.1} convert={:.1} poll={:.1}",
            self.fps,
            c.encoded as f64 / seconds,
            c.captured,
            c.submitted,
            c.repeated,
            c.encoded,
            c.busy + c.late,
            c.busy,
            c.late,
            c.slots,
            ms(c.gap),
            ms(c.stages[0]),
            ms(c.stages[1]),
            ms(c.stages[2]),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_tells_where_frames_were_lost_and_starts_over() {
        let mut pacing = Pacing::new(60, 0);
        for i in 0..600 {
            pacing.slots(1);
            pacing.captured();
            if i % 4 == 0 {
                pacing.submitted(true);
                pacing.packet(i * SECOND / 60);
            } else {
                pacing.encoder_busy();
            }
        }
        pacing.slots(3);
        pacing.spent(Stage::Convert, 250_000);
        assert_eq!(pacing.due(FIRST_REPORT - 1), None);
        let line = pacing.due(FIRST_REPORT).unwrap();
        assert!(line.contains("target=60 encoded=15.0 fps captured=600 submitted=150 repeated=0 packets=150"), "{line}");
        assert!(line.contains("dropped=452 (encoder_busy=450 late=2) of 603 longest_gap=67ms"), "{line}");
        assert!(line.contains("convert=25.0") && line.len() < 300, "{line}");
        assert_eq!(pacing.due(FIRST_REPORT + 1), None);
        assert!(pacing.due(FIRST_REPORT + REPORT).unwrap().contains("captured=0"));
    }
}
