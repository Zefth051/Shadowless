//! Linux audio discovery while capture or a control subscription is active.
use crate::audio_devices::CatalogSnapshot;
use contracts::{AudioEntry, AudioEntryKind, BackendError};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_secs(5);
const QUIET_INTERVAL: Duration = Duration::from_secs(15);
const QUIET_POLLS: u8 = 3;

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct CatalogDiff {
    pub(crate) added: Vec<AudioEntry>,
    pub(crate) removed: Vec<AudioEntry>,
    /// Current metadata for a source that was already present.
    pub(crate) changed: Vec<AudioEntry>,
}

impl CatalogDiff {
    pub(crate) fn between(old: &[AudioEntry], new: &[AudioEntry]) -> Self {
        let old = by_identity(old);
        let new = by_identity(new);
        let mut diff = Self::default();
        for (key, &entry) in &new {
            match old.get(key) {
                None => diff.added.push(entry.clone()),
                Some(previous)
                    if previous.label != entry.label || previous.is_default != entry.is_default =>
                {
                    diff.changed.push(entry.clone());
                }
                Some(_) => {}
            }
        }
        for (key, &entry) in &old {
            if !new.contains_key(key) {
                diff.removed.push(entry.clone());
            }
        }
        diff
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }
}

fn by_identity(entries: &[AudioEntry]) -> BTreeMap<(AudioEntryKind, Cow<'_, str>), &AudioEntry> {
    let mut sources = BTreeMap::new();
    for entry in entries {
        // Device ids are exact. GSR application names are case-insensitive.
        let id = match entry.kind {
            AudioEntryKind::Application => Cow::Owned(entry.id.to_ascii_lowercase()),
            _ => Cow::Borrowed(entry.id.as_str()),
        };
        sources.entry((entry.kind, id)).or_insert(entry);
    }
    sources
}

pub(crate) type Sample = Result<CatalogSnapshot, BackendError>;

pub(crate) struct AudioWatch {
    provider: Arc<dyn Fn() -> Sample + Send + Sync>,
    worker: Option<JoinHandle<()>>,
    next_poll: Option<Instant>,
    previous: Option<Vec<AudioEntry>>,
    quiet_polls: u8,
}

impl AudioWatch {
    pub(crate) fn new(provider: impl Fn() -> Sample + Send + Sync + 'static) -> Self {
        Self {
            provider: Arc::new(provider),
            worker: None,
            next_poll: None,
            previous: None,
            quiet_polls: 0,
        }
    }

    pub(crate) fn deadline(&self, now: Instant, active: bool) -> Option<Instant> {
        (active && self.worker.is_none()).then(|| self.next_poll.unwrap_or(now))
    }

    /// Leave the IPC owner free to process commands while discovery runs.
    pub(crate) fn start(&mut self, now: Instant, complete: impl FnOnce(Sample) + Send + 'static) {
        if !self
            .deadline(now, true)
            .is_some_and(|deadline| now >= deadline)
        {
            return;
        }
        let provider = Arc::clone(&self.provider);
        match thread::Builder::new()
            .name("audio-watch".into())
            .spawn(move || complete(provider()))
        {
            Ok(worker) => self.worker = Some(worker),
            Err(_) => self.schedule_next(now),
        }
    }

    pub(crate) fn finish(&mut self, now: Instant, result: Sample) -> CatalogDiff {
        self.join();
        let mut diff = CatalogDiff::default();
        if let Ok(CatalogSnapshot {
            mut entries,
            applications_known,
        }) = result
        {
            if let Some(previous) = &self.previous {
                // A failed optional application probe provides no evidence of removals.
                if !applications_known {
                    entries.extend(
                        previous
                            .iter()
                            .filter(|entry| entry.kind == AudioEntryKind::Application)
                            .cloned(),
                    );
                }
                diff = CatalogDiff::between(previous, &entries);
                self.quiet_polls = if diff.is_empty() {
                    (self.quiet_polls + 1).min(QUIET_POLLS)
                } else {
                    0
                };
            }
            self.previous = Some(entries);
        }
        self.schedule_next(now);
        diff
    }

    pub(crate) fn join(&mut self) {
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }

    fn schedule_next(&mut self, now: Instant) {
        let interval = if self.quiet_polls >= QUIET_POLLS {
            QUIET_INTERVAL
        } else {
            POLL_INTERVAL
        };
        self.next_poll = Some(now + interval);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{mpsc, Mutex};
    use AudioEntryKind::{Application, Input, Output};

    fn entry(kind: AudioEntryKind, id: &str, label: &str) -> AudioEntry {
        AudioEntry {
            kind,
            id: id.into(),
            label: label.into(),
            is_default: false,
        }
    }

    #[test]
    fn diff_ignores_reordering_duplicates_and_case_of_application_identity() {
        let mic = entry(Input, "Mic", "Microphone");
        let app = entry(Application, "Chat", "Chat");
        let lowercase_app = entry(Application, "chat", "Chat");
        assert_eq!(CatalogDiff::between(&[], &[]), CatalogDiff::default());
        assert!(
            CatalogDiff::between(&[mic.clone(), app], &[lowercase_app, mic.clone(), mic])
                .is_empty()
        );
    }

    #[test]
    fn diff_reports_new_and_removed_identities_and_metadata_changes() {
        let mic = entry(Input, "MIC", "USB");
        let new_mic = entry(Input, "mic", "USB");
        let output = entry(Output, "shared", "Studio");
        let renamed_output = entry(Output, "shared", "Headphones");
        let app = entry(Application, "shared", "Studio");
        let default_app = AudioEntry {
            is_default: true,
            ..app.clone()
        };
        let new_app = entry(Application, "Browser", "Browser");
        assert_eq!(
            CatalogDiff::between(
                &[mic.clone(), output, app],
                &[
                    new_app.clone(),
                    default_app.clone(),
                    new_mic.clone(),
                    renamed_output.clone()
                ],
            ),
            CatalogDiff {
                added: vec![new_mic, new_app],
                removed: vec![mic],
                changed: vec![renamed_output, default_app],
            },
        );
    }

    #[test]
    fn diff_reports_all_sources_when_one_side_is_empty() {
        let mic = entry(Input, "mic", "Microphone");
        assert_eq!(
            CatalogDiff::between(&[], std::slice::from_ref(&mic)),
            CatalogDiff {
                added: vec![mic.clone()],
                ..CatalogDiff::default()
            }
        );
        assert_eq!(
            CatalogDiff::between(std::slice::from_ref(&mic), &[]),
            CatalogDiff {
                removed: vec![mic.clone()],
                ..CatalogDiff::default()
            }
        );
    }

    #[test]
    fn watcher_gates_polls_backs_off_and_returns_to_normal_on_change() {
        let mic = entry(Input, "mic", "Microphone");
        let app = entry(Application, "Chat", "Chat");
        let entries = vec![mic.clone(), app.clone()];
        let full = || {
            Ok(CatalogSnapshot {
                entries: entries.clone(),
                applications_known: true,
            })
        };
        let apps_unknown = || {
            Ok(CatalogSnapshot {
                entries: vec![mic.clone()],
                applications_known: false,
            })
        };
        let samples = Mutex::new(VecDeque::from([
            full(),
            full(),
            apps_unknown(),
            full(),
            Err(BackendError::Transient("probe failed".into())),
            Ok(CatalogSnapshot {
                entries: vec![],
                applications_known: false,
            }),
            full(),
            Ok(CatalogSnapshot {
                entries: vec![mic.clone()],
                applications_known: true,
            }),
        ]));
        let mut watch = AudioWatch::new(move || samples.lock().unwrap().pop_front().unwrap());
        let start = Instant::now();
        let (send, receive) = mpsc::channel();
        let mut poll = |seconds| {
            let now = start + Duration::from_secs(seconds);
            assert_eq!(watch.deadline(now, false), None);
            let deadline = watch.deadline(now, true).unwrap();
            assert!(now >= deadline);
            let send_sample = send.clone();
            watch.start(now, move |result| send_sample.send(result).unwrap());
            assert_eq!(watch.deadline(now, true), None);
            let sample = receive.recv_timeout(Duration::from_secs(2)).unwrap();
            let diff = watch.finish(now, sample);
            let until_next = watch.deadline(now, true).unwrap() - now;
            watch.start(now, |_| panic!("probe started before its deadline"));
            assert_eq!(watch.deadline(now, true), Some(now + until_next));
            (diff, until_next)
        };
        for seconds in [0, 5, 10] {
            assert_eq!(poll(seconds), (CatalogDiff::default(), POLL_INTERVAL));
        }
        for seconds in [15, 30] {
            assert_eq!(poll(seconds), (CatalogDiff::default(), QUIET_INTERVAL));
        }
        let (removed, delay) = poll(45);
        assert_eq!(removed.removed, vec![mic.clone()]);
        assert_eq!(delay, POLL_INTERVAL);
        let (added, delay) = poll(50);
        assert_eq!(added.added, vec![mic]);
        assert_eq!(delay, POLL_INTERVAL);
        let (app_removed, delay) = poll(55);
        assert_eq!(app_removed.removed, vec![app]);
        assert_eq!(delay, POLL_INTERVAL);
    }
}
