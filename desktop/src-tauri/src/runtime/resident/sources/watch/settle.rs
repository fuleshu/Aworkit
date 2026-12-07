//! Debounce aggregation for one watch source.
//!
//! A watched folder is noisy: one editor save is several events, and a build is
//! thousands. The specification asks for one queued pass per quiet period, so
//! this aggregator collects events until nothing new arrived for `settleMs` and
//! then hands out exactly one batch.
//!
//! The aggregator owns no thread and reads no clock of its own. Everything it
//! needs — the arrival time of an event and the current time of a settle check —
//! is supplied by the caller, which is what makes a burst testable without
//! waiting on a filesystem.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use super::WatchConfig;
use super::glob::GlobSet;

/// One observation, either reported by the OS watcher or injected by a test.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WatchInput {
    /// Something changed at `path`, relative to the watched root.
    Event {
        at_epoch_ms: i64,
        kind: String,
        path: String,
    },
    /// The watcher itself failed; the source can no longer be trusted.
    Error { detail: String },
}

/// One de-duplicated change, in the payload shape the queue stores.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub(crate) struct WatchEvent {
    pub(crate) kind: String,
    pub(crate) path: String,
}

/// A settled burst: everything one queued pass has to know about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WatchBatch {
    /// Changed paths, relative to the root, de-duplicated and sorted.
    pub(crate) paths: Vec<String>,
    /// De-duplicated `(kind, path)` pairs, sorted by path then kind.
    pub(crate) events: Vec<WatchEvent>,
    /// The time the quiet period completed.
    pub(crate) settled_at_epoch_ms: i64,
}

/// Collects the events of one source until the folder is quiet.
pub(crate) struct Aggregator {
    settle_ms: i64,
    ignore: GlobSet,
    last_event_at: Option<i64>,
    /// path -> kinds. A map and a set de-duplicate in one step and iterate
    /// sorted, so the payload never depends on event arrival order.
    events: BTreeMap<String, BTreeSet<String>>,
    error: Option<String>,
}

impl Aggregator {
    pub(crate) fn new(config: &WatchConfig) -> Self {
        Self {
            settle_ms: config.settle_ms,
            ignore: GlobSet::new(config.ignore_globs.iter()),
            last_event_at: None,
            events: BTreeMap::new(),
            error: None,
        }
    }

    /// Absorbs one observation.
    ///
    /// An ignored path is dropped before it can extend the quiet period, so a
    /// busy `.git` folder can never keep a real change from settling.
    pub(crate) fn ingest(&mut self, input: WatchInput) {
        match input {
            WatchInput::Event {
                at_epoch_ms,
                kind,
                path,
            } => self.push(at_epoch_ms, kind, path),
            WatchInput::Error { detail } => self.error = Some(detail),
        }
    }

    fn push(&mut self, at_epoch_ms: i64, kind: String, path: String) {
        let relative = path.trim_start_matches('/').replace('\\', "/");
        if relative.is_empty() || self.ignore.is_ignored(&relative) {
            return;
        }
        self.last_event_at = Some(match self.last_event_at {
            Some(last) => last.max(at_epoch_ms),
            None => at_epoch_ms,
        });
        self.events.entry(relative).or_default().insert(kind);
    }

    /// Whether nothing new arrived for the whole settle window.
    pub(crate) fn is_settled(&self, now_epoch_ms: i64) -> bool {
        let Some(last) = self.last_event_at else {
            return false;
        };
        !self.events.is_empty() && now_epoch_ms.saturating_sub(last) >= self.settle_ms
    }

    /// Takes the settled batch, leaving the aggregator ready for the next one.
    pub(crate) fn take_batch(&mut self, now_epoch_ms: i64) -> Option<WatchBatch> {
        if !self.is_settled(now_epoch_ms) {
            return None;
        }
        let events = self
            .events
            .iter()
            .flat_map(|(path, kinds)| {
                kinds.iter().map(|kind| WatchEvent {
                    kind: kind.clone(),
                    path: path.clone(),
                })
            })
            .collect::<Vec<_>>();
        let paths = self.events.keys().cloned().collect::<Vec<_>>();
        self.events.clear();
        self.last_event_at = None;
        Some(WatchBatch {
            paths,
            events,
            settled_at_epoch_ms: now_epoch_ms,
        })
    }

    /// Takes a reported watcher failure, if any.
    pub(crate) fn take_error(&mut self) -> Option<String> {
        self.error.take()
    }

    /// Number of distinct paths waiting for the quiet period to end.
    #[cfg(test)]
    pub(crate) fn pending_paths(&self) -> usize {
        self.events.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn config(settle_ms: i64) -> WatchConfig {
        WatchConfig {
            root: PathBuf::from("/tmp/watched"),
            recursive: true,
            ignore_globs: super::super::DEFAULT_IGNORE_GLOBS
                .iter()
                .map(|glob| (*glob).to_owned())
                .collect(),
            settle_ms,
        }
    }

    fn event(at: i64, kind: &str, path: &str) -> WatchInput {
        WatchInput::Event {
            at_epoch_ms: at,
            kind: kind.into(),
            path: path.into(),
        }
    }

    #[test]
    fn a_burst_settles_into_one_batch_after_the_quiet_period() {
        let mut aggregator = Aggregator::new(&config(800));
        aggregator.ingest(event(1_000, "create", "a.txt"));
        aggregator.ingest(event(1_100, "modify", "b.txt"));
        aggregator.ingest(event(1_400, "modify", "a.txt"));

        assert!(
            aggregator.take_batch(2_000).is_none(),
            "200 ms of quiet is not the 800 ms window"
        );
        assert!(aggregator.take_batch(2_199).is_none());
        let batch = aggregator.take_batch(2_200).expect("the burst settles");
        assert_eq!(batch.paths, vec!["a.txt".to_owned(), "b.txt".to_owned()]);
        assert_eq!(
            batch.events,
            vec![
                WatchEvent {
                    kind: "create".into(),
                    path: "a.txt".into()
                },
                WatchEvent {
                    kind: "modify".into(),
                    path: "a.txt".into()
                },
                WatchEvent {
                    kind: "modify".into(),
                    path: "b.txt".into()
                },
            ]
        );
        assert_eq!(batch.settled_at_epoch_ms, 2_200);
        assert!(
            aggregator.take_batch(9_000).is_none(),
            "one batch per burst"
        );
        assert_eq!(aggregator.pending_paths(), 0);
    }

    #[test]
    fn two_bursts_separated_by_more_than_the_window_produce_two_batches() {
        let mut aggregator = Aggregator::new(&config(500));
        aggregator.ingest(event(1_000, "modify", "first.txt"));
        let first = aggregator.take_batch(1_500).expect("first burst");
        assert_eq!(first.paths, vec!["first.txt".to_owned()]);

        aggregator.ingest(event(2_000, "modify", "second.txt"));
        assert!(aggregator.take_batch(2_400).is_none());
        let second = aggregator.take_batch(2_500).expect("second burst");
        assert_eq!(second.paths, vec!["second.txt".to_owned()]);
    }

    #[test]
    fn ignored_paths_are_filtered_before_they_can_extend_the_burst() {
        let mut aggregator = Aggregator::new(&config(800));
        aggregator.ingest(event(1_000, "modify", "src/main.rs"));
        aggregator.ingest(event(1_600, "modify", ".git/HEAD"));
        aggregator.ingest(event(1_600, "modify", "node_modules/pkg/index.js"));
        aggregator.ingest(event(1_600, "create", "scratch.tmp"));
        aggregator.ingest(event(1_600, "create", ".DS_Store"));

        let batch = aggregator
            .take_batch(1_800)
            .expect("the real change settles");
        assert_eq!(batch.paths, vec!["src/main.rs".to_owned()]);
        assert_eq!(batch.events.len(), 1);
    }

    #[test]
    fn paths_and_event_kinds_are_deduplicated() {
        let mut aggregator = Aggregator::new(&config(100));
        aggregator.ingest(event(1_000, "modify", "src/main.rs"));
        aggregator.ingest(event(1_000, "modify", "src/main.rs"));
        aggregator.ingest(event(1_000, "create", "src/main.rs"));

        let batch = aggregator.take_batch(1_100).expect("batch");
        assert_eq!(batch.paths, vec!["src/main.rs".to_owned()]);
        assert_eq!(batch.events.len(), 2, "one row per kind");
    }

    #[test]
    fn a_watcher_error_is_reported_once() {
        let mut aggregator = Aggregator::new(&config(800));
        aggregator.ingest(WatchInput::Error {
            detail: "inotify watch limit reached".into(),
        });
        assert_eq!(
            aggregator.take_error().as_deref(),
            Some("inotify watch limit reached")
        );
        assert_eq!(aggregator.take_error(), None);
        assert!(aggregator.take_batch(9_999).is_none());
    }
}
