//! Decides how a running session recovers from a display mode change or a lost GPU device.
//! Pure logic: the session owns the D3D objects and reports what happened.

use crate::{CaptureMethod, SECOND};

/// Time without a new frame (not counting time Windows denies access) before giving up.
pub const LIMIT: i64 = 10 * SECOND;
const RETRY: i64 = SECOND / 4;
/// Failed attempts before the device and the encoder are rebuilt too.
const CAPTURE_ATTEMPTS: u32 = 4;
/// Failed attempts before `Auto` may leave the backend that was working.
const SAME_BACKEND_ATTEMPTS: u32 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// Reopen capture and converter. Encoder and buffer are untouched.
    Capture,
    /// Rebuild device, capture, converter and encoder.
    Device,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Wait,
    Try(Level),
    GiveUp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// UAC prompt, lock screen: lasts as long as the user wants, so it does not use up `LIMIT`.
    Denied,
    /// Rebuilding the device cannot bring the monitor back.
    MonitorMissing,
    Other,
}

#[derive(Debug)]
pub struct Recovery {
    pub level: Level,
    pub reason: String,
    pub started: i64,
    spent: i64,
    last_step: i64,
    next_try: i64,
    failures: u32,
    denied: bool,
}

impl Recovery {
    pub fn new(level: Level, reason: String, now: i64) -> Self {
        Self { level, reason, started: now, spent: 0, last_step: now, next_try: now, failures: 0, denied: false }
    }

    /// `open`: capture was reopened and only its first frame is missing.
    pub fn step(&mut self, now: i64, open: bool) -> Step {
        // Clamped so that waking from sleep does not count as waiting.
        let elapsed = (now - self.last_step).clamp(0, SECOND);
        self.last_step = now;
        if !self.denied {
            self.spent += elapsed;
        }
        if self.spent >= LIMIT {
            Step::GiveUp
        } else if open || now < self.next_try {
            Step::Wait
        } else {
            Step::Try(self.level)
        }
    }

    pub fn opened(&mut self) {
        self.denied = false;
    }

    pub fn failed(&mut self, failure: Failure, now: i64) {
        self.denied = failure == Failure::Denied;
        self.next_try = now + RETRY;
        if failure == Failure::Other {
            self.failures += 1;
            if self.failures >= CAPTURE_ATTEMPTS {
                self.level = Level::Device;
            }
        }
    }

    /// Lost again before recovering. The time already spent still counts.
    pub fn lost_again(&mut self, level: Level, reason: String, now: i64) {
        self.failed(Failure::Other, now);
        self.level = self.level.max(level);
        self.reason = reason;
    }

    /// `Auto` stays on the working backend at first: a mode change makes DXGI fail for a moment.
    pub fn method(&self, configured: CaptureMethod, working: CaptureMethod) -> CaptureMethod {
        if configured == CaptureMethod::Auto && self.failures < SAME_BACKEND_ATTEMPTS {
            working
        } else {
            configured
        }
    }

    pub fn final_error(&self) -> String {
        let kind = match self.level {
            Level::Capture => "capture-source-lost",
            Level::Device => "device-lost",
        };
        format!("{kind}: {}", self.reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lost(level: Level) -> Recovery {
        Recovery::new(level, "test".into(), 0)
    }

    #[test]
    fn first_attempt_is_immediate_then_every_250_ms() {
        let mut r = lost(Level::Capture);
        assert_eq!(r.step(0, false), Step::Try(Level::Capture));
        r.failed(Failure::Other, 0);
        assert_eq!(r.step(RETRY - 1, false), Step::Wait);
        assert_eq!(r.step(RETRY, false), Step::Try(Level::Capture));
        assert_eq!(r.step(RETRY, true), Step::Wait);
    }

    #[test]
    fn repeated_failures_escalate_but_a_missing_monitor_does_not() {
        let mut r = lost(Level::Capture);
        for _ in 0..20 {
            r.failed(Failure::MonitorMissing, 0);
        }
        assert_eq!(r.level, Level::Capture);
        for _ in 0..CAPTURE_ATTEMPTS {
            r.failed(Failure::Other, 0);
        }
        assert_eq!(r.step(RETRY, false), Step::Try(Level::Device));
    }

    #[test]
    fn gives_up_after_the_limit_with_the_right_reason() {
        for (level, text) in [(Level::Capture, "capture-source-lost: test"), (Level::Device, "device-lost: test")] {
            let mut r = lost(level);
            // An open source that never delivers a frame must not wait forever either.
            let steps = (1..).take_while(|i| r.step(i * RETRY, true) != Step::GiveUp).count() as i64;
            assert_eq!((steps + 1) * RETRY, LIMIT);
            assert_eq!(r.final_error(), text);
        }
    }

    #[test]
    fn denied_access_and_sleep_do_not_use_up_the_limit() {
        let mut r = lost(Level::Capture);
        r.failed(Failure::Denied, 0);
        for s in 1..600 {
            assert_eq!(r.step(s * SECOND, false), Step::Try(Level::Capture));
            r.failed(Failure::Denied, s * SECOND);
        }
        r.opened();
        assert_eq!(r.step(100_000 * SECOND, true), Step::Wait);
    }

    #[test]
    fn losing_it_again_keeps_the_clock_and_never_lowers_the_level() {
        let mut r = lost(Level::Device);
        for i in 1..=36 {
            r.step(i * RETRY, true);
        }
        r.lost_again(Level::Capture, "again".into(), 9 * SECOND);
        assert_eq!(r.level, Level::Device);
        assert_eq!(r.step(10 * SECOND, false), Step::GiveUp);
    }

    #[test]
    fn auto_keeps_the_working_backend_before_falling_back() {
        let mut r = lost(Level::Capture);
        assert_eq!(r.method(CaptureMethod::Auto, CaptureMethod::Dxgi), CaptureMethod::Dxgi);
        assert_eq!(r.method(CaptureMethod::Auto, CaptureMethod::Wgc), CaptureMethod::Wgc);
        for _ in 0..SAME_BACKEND_ATTEMPTS {
            r.failed(Failure::Other, 0);
        }
        assert_eq!(r.method(CaptureMethod::Auto, CaptureMethod::Dxgi), CaptureMethod::Auto);
        assert_eq!(r.method(CaptureMethod::Dxgi, CaptureMethod::Dxgi), CaptureMethod::Dxgi);
    }
}
