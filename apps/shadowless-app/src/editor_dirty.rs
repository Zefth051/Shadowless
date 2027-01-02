//! Unsaved-edit tracking for the Quick Editor (pure logic, unit tested).
//!
//! Only state that changes what an export produces counts: trim, track selection, audio merge and added audio. Playback, seeking, preview volume, zoom, scroll and panel visibility never do, and markers are persisted by Core
//! the moment they change, so they are not "unsaved edits" either.
//!
//! The baseline is the untouched state of the opened clip, or, after a successful export, the exact state that export was
//! started with. Edits made while the export ran therefore stay dirty, and failed or cancelled exports change nothing.

#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub start: i64,
    pub end: i64,
    pub rows: Vec<bool>,
    pub merge: bool,
    pub added: Vec<shadowless_client::ImportedAudioItem>,
    /// Export gains of the mixer, `None` when nothing was changed. Leaving the editor keeps them (the player remembers
    /// each clip's mix), closing the program loses them: only the shutdown decision looks at them.
    pub mix: Option<MixGains>,
}

/// Master gain and, per track, its gain (`None` = muted), in tenths of a dB.
pub type MixGains = (i16, Vec<Option<i16>>);

impl Snapshot {
    /// 50 ms buckets: slider noise below that is not an edit.
    pub fn bucket(ms: f32) -> i64 { (ms / 50.0).round() as i64 }

    /// The untouched state of a clip of `duration_ms` with `rows` audio rows.
    pub fn untouched(duration_ms: f32, rows: usize) -> Snapshot {
        Snapshot { start: 0, end: Self::bucket(duration_ms), rows: vec![false; rows], merge: false, added: Vec::new(), mix: None }
    }
}

#[derive(Default)]
pub struct Tracker {
    exported: Option<Snapshot>,
    /// The export this editor submitted: (job id, the exact state it was submitted with).
    in_flight: Option<(u64, Snapshot)>,
}

impl Tracker {
    /// A different clip was opened: nothing carries over.
    pub fn reset(&mut self) { *self = Tracker::default(); }
    /// An export starts with the state `at_start`.
    pub fn export_started(&mut self, job: u64, at_start: Snapshot) { self.in_flight = Some((job, at_start)); }
    /// Core confirmed publication of `job`: the state that job was submitted with is now saved. Any other job (another
    /// client's, an earlier one, one for a clip that is no longer open) changes nothing.
    pub fn export_done(&mut self, job: u64) {
        if self.in_flight.as_ref().is_some_and(|(id, _)| *id == job) {
            self.exported = self.in_flight.take().map(|(_, snapshot)| snapshot);
        }
    }
    /// Failed or cancelled: the edits are still unsaved.
    pub fn export_failed(&mut self, job: u64) {
        if self.in_flight.as_ref().is_some_and(|(id, _)| *id == job) { self.in_flight = None; }
    }
    /// For a shutdown decision: edits that are exactly what a running export was submitted with are being saved right
    /// now, so they are not a reason to ask "discard?" (the export dialog already decides that job's fate; if the job
    /// fails the quit is abandoned and the edits are still here).
    pub fn is_dirty_for_quit(&self, current: &Snapshot, untouched: &Snapshot) -> bool {
        if self.in_flight.as_ref().is_some_and(|(_, submitted)| submitted == current) { return false; }
        current != self.exported.as_ref().unwrap_or(untouched)
    }

    /// For leaving the editor while the program stays open.
    pub fn is_dirty(&self, current: &Snapshot, untouched: &Snapshot) -> bool {
        let saved = self.exported.as_ref().unwrap_or(untouched);
        *current != Snapshot { mix: current.mix.clone(), ..saved.clone() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Snapshot { Snapshot::untouched(20_000.0, 2) }

    #[test]
    fn editing_and_reverting_to_the_baseline_clears_dirty() {
        let t = Tracker::default();
        let mut s = base();
        assert!(!t.is_dirty(&s, &base()));
        s.start = Snapshot::bucket(2_000.0);
        assert!(t.is_dirty(&s, &base()));
        s.start = 0;
        assert!(!t.is_dirty(&s, &base()));
        s.rows[1] = true;
        assert!(t.is_dirty(&s, &base()));
        s.rows[1] = false;
        assert!(!t.is_dirty(&s, &base()));
    }

    #[test]
    fn slider_noise_below_the_bucket_is_not_an_edit() {
        let t = Tracker::default();
        let s = base();
        assert!(!t.is_dirty(&s, &Snapshot::untouched(20_010.0, 2)));
    }

    #[test]
    fn failed_and_cancelled_exports_keep_the_edits_dirty() {
        let mut t = Tracker::default();
        let mut s = base();
        s.end = Snapshot::bucket(9_000.0);
        t.export_started(1, s.clone());
        t.export_failed(1);
        assert!(t.is_dirty(&s, &base()));
        t.export_done(1); // a late/duplicate Done with nothing in flight changes nothing
        assert!(t.is_dirty(&s, &base()));
    }

    #[test]
    fn a_successful_export_saves_only_the_state_it_started_with() {
        let mut t = Tracker::default();
        let mut s = base();
        s.end = Snapshot::bucket(9_000.0);
        t.export_started(1, s.clone());
        s.merge = true; // edited while the export was running
        t.export_done(1);
        assert!(t.is_dirty(&s, &base()), "newer edits must stay unsaved");
        s.merge = false;
        assert!(!t.is_dirty(&s, &base()), "back to exactly what was exported");
    }

    #[test]
    fn merge_choice_is_an_export_edit() {
        let t = Tracker::default();
        let mut s = base();
        s.merge = true;
        assert!(t.is_dirty(&s, &base()));
    }

    #[test]
    fn added_audio_is_an_export_edit() {
        let mut t = Tracker::default();
        let mut s = base();
        s.added.push(shadowless_client::ImportedAudioItem::new("/m/a.mp3", 500));
        assert!(t.is_dirty(&s, &base()));
        t.export_started(1, s.clone());
        t.export_done(1);
        assert!(!t.is_dirty(&s, &base()));
        s.added[0].volume = 0.5;
        assert!(t.is_dirty(&s, &base()));
    }

    #[test]
    fn a_changed_mix_only_matters_when_the_program_closes() {
        let mut t = Tracker::default();
        let mut s = base();
        s.mix = Some((0, vec![Some(-60), None]));
        assert!(t.is_dirty_for_quit(&s, &base()));
        assert!(!t.is_dirty(&s, &base()), "the player remembers the mix of each clip");
        t.export_started(1, s.clone());
        t.export_done(1);
        assert!(!t.is_dirty_for_quit(&s, &base()));
        s.mix = None;
        assert!(t.is_dirty_for_quit(&s, &base()));
    }

    #[test]
    fn edits_that_a_running_export_is_saving_do_not_block_a_quit_but_newer_ones_do() {
        let mut t = Tracker::default();
        let mut s = base();
        s.end = Snapshot::bucket(9_000.0);
        t.export_started(1, s.clone());
        assert!(t.is_dirty(&s, &base()));
        assert!(!t.is_dirty_for_quit(&s, &base()));
        s.merge = true;
        assert!(t.is_dirty_for_quit(&s, &base()), "edited after submission");
    }

    #[test]
    fn another_clients_or_an_older_job_never_updates_this_editors_baseline() {
        let mut t = Tracker::default();
        let mut s = base();
        s.end = Snapshot::bucket(9_000.0);
        t.export_started(7, s.clone());
        t.export_done(6); // unrelated job finished first
        assert!(t.is_dirty(&s, &base()));
        t.export_failed(6);
        t.export_done(7);
        assert!(!t.is_dirty(&s, &base()), "its own job did");
        // A rejected submission (busy) must not be promoted by somebody else's success.
        let mut t = Tracker::default();
        t.export_started(8, s.clone());
        t.export_failed(8);
        t.export_done(8);
        assert!(t.is_dirty(&s, &base()));
    }

    #[test]
    fn a_job_finishing_after_another_clip_was_opened_changes_nothing() {
        let mut t = Tracker::default();
        let mut s = base();
        s.end = Snapshot::bucket(9_000.0);
        t.export_started(3, s.clone());
        t.reset();
        t.export_done(3);
        assert!(t.is_dirty(&s, &base()));
    }

    #[test]
    fn opening_another_clip_forgets_the_old_baseline() {
        let mut t = Tracker::default();
        let mut s = base();
        s.end = Snapshot::bucket(9_000.0);
        t.export_started(1, s.clone());
        t.export_done(1);
        t.reset();
        assert!(t.is_dirty(&s, &base()));
        assert!(!t.is_dirty(&base(), &base()));
    }
}
