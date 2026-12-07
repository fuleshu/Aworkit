//! The filesystem watch trigger source.
//!
//! Unlike the interval source, a watch source cannot be evaluated from stored
//! cursors alone: the operating system owns the change stream. This module is
//! therefore split in two halves that meet in the supervisor tick.
//!
//! * A [`RecommendedWatcher`] per enabled source is started by
//!   [`reconcile`] and feeds a per-source [`Aggregator`] through a channel.
//!   The watcher holds no runtime lock and never admits anything itself.
//! * The same reconciliation pass drains those channels, asks each aggregator
//!   whether its quiet period has elapsed, and admits exactly one queue item per
//!   settled burst. Admission therefore happens on the supervisor thread, in the
//!   same tick that could claim it, and a burst during a running pass merges
//!   into the pending item through the store's `watch:` group rule.
//!
//! Lifecycle rules (specification §6):
//!
//! - one watcher per enabled watch source of a Resident in `idle` or `running`;
//! - a paused, completed, disabled or deleted source loses its watcher, and an
//!   edited source is restarted rather than reused;
//! - a missing root or a watcher runtime error pauses the Resident with
//!   `dependency` and appends `chat.resident-state-changed`. There is no retry
//!   loop: the Resident is paused, so no tick starts the watcher again until a
//!   Resume;
//! - starting a watcher never scans the tree, so nothing that happened while the
//!   application was closed is replayed. The in-memory registry reports
//!   `watchingSince` so the UI can state when the current window began.
//!
//! The watcher threads are owned by the `notify` crate's watcher values, which
//! live in [`WatchRegistry`] on the desktop runtime. Dropping the runtime (or
//! explicitly stopping a Resident's watchers) drops them, so no thread outlives
//! its runtime — including in tests.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        mpsc::{self, Receiver, Sender},
    },
};

use aworkit_local_store::{
    AdmitError, NewQueueItem, PauseReason, QueueOrigin, ResidentSource, ResidentSourceKind,
    ResidentState, ResidentStore, now_epoch_ms,
};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde_json::{Value, json};

use super::super::super::digest::{canonical_digest, digest_bytes};
use super::super::super::history::now_label;
use super::super::super::service::DesktopRuntime;
use super::super::pass;
use super::super::types::RESIDENT_BRANCH_ID;
use super::prompt::render_prompt;
pub(crate) use settle::WatchInput;
use settle::{Aggregator, WatchBatch};

mod glob;
mod settle;

/// The ignore globs a new watch source starts with (specification §6).
pub(crate) const DEFAULT_IGNORE_GLOBS: [&str; 4] =
    [".git/**", "node_modules/**", "*.tmp", ".DS_Store"];
/// The quiet period a new watch source starts with, in milliseconds.
pub(crate) const DEFAULT_SETTLE_MS: u64 = 800;
/// The bounds the store validates `settleMs` against.
const MIN_SETTLE_MS: u64 = 100;
const MAX_SETTLE_MS: u64 = 10_000;
/// Longest pause detail kept from a watcher error, in bytes.
const MAX_PAUSE_DETAIL_BYTES: usize = 2 * 1024;
/// How many changed paths a rendered prompt lists before summarising the rest.
const MAX_PROMPT_PATHS: usize = 20;

/// A validated `{root, recursive, ignoreGlobs, settleMs}` watch configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WatchConfig {
    pub(crate) root: PathBuf,
    pub(crate) recursive: bool,
    pub(crate) ignore_globs: Vec<String>,
    pub(crate) settle_ms: i64,
}

impl WatchConfig {
    /// Reads a stored config, applying the documented defaults.
    ///
    /// The store has already validated the shape; this re-reads it defensively
    /// because a stored row is not a Rust type and a source may predate a
    /// default.
    pub(crate) fn parse(config: &Value) -> Result<Self, String> {
        let root = config
            .get("root")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|root| !root.is_empty())
            .ok_or_else(|| "the watch source has no root folder".to_owned())?;
        let root = PathBuf::from(root);
        if !root.is_absolute() {
            return Err(format!(
                "the watch root '{}' is not an absolute path",
                root.display()
            ));
        }
        let recursive = match config.get("recursive") {
            Some(value) => value
                .as_bool()
                .ok_or_else(|| "the watch source's recursive flag is not a boolean".to_owned())?,
            None => true,
        };
        let ignore_globs = match config.get("ignoreGlobs") {
            Some(Value::Array(entries)) => entries
                .iter()
                .map(|entry| {
                    entry.as_str().map(str::to_owned).ok_or_else(|| {
                        "the watch source's ignoreGlobs must contain only strings".to_owned()
                    })
                })
                .collect::<Result<Vec<_>, _>>()?,
            None => default_ignore_globs(),
            Some(_) => {
                return Err("the watch source's ignoreGlobs must be an array of globs".to_owned());
            }
        };
        let settle_ms = match config.get("settleMs") {
            Some(value) => {
                let millis = value
                    .as_u64()
                    .ok_or_else(|| "the watch source's settleMs must be an integer".to_owned())?;
                if !(MIN_SETTLE_MS..=MAX_SETTLE_MS).contains(&millis) {
                    return Err(format!(
                        "the watch source's settleMs must be between {MIN_SETTLE_MS} and {MAX_SETTLE_MS}"
                    ));
                }
                i64::try_from(millis).unwrap_or(i64::MAX)
            }
            None => i64::try_from(DEFAULT_SETTLE_MS).unwrap_or(800),
        };
        Ok(Self {
            root,
            recursive,
            ignore_globs,
            settle_ms,
        })
    }

    /// A digest of everything that changes how the watcher is armed.
    ///
    /// Used only to notice that a stored source was edited, so the old watcher
    /// is stopped and a new one started instead of silently keeping the old
    /// root or settle window.
    fn digest(&self) -> String {
        canonical_digest(&json!({
            "root": self.root.to_string_lossy(),
            "recursive": self.recursive,
            "ignoreGlobs": self.ignore_globs,
            "settleMs": self.settle_ms,
        }))
        .unwrap_or_default()
    }
}

/// Fills the documented defaults into a watch source configuration.
///
/// Applied when a source is created or updated, so a stored watch source states
/// its own settle window and ignore list instead of relying on a reader's
/// default. Any key the caller supplied keeps its value, and no key outside
/// `{root, recursive, ignoreGlobs, settleMs}` is invented.
pub(crate) fn normalize_config(kind: ResidentSourceKind, config: Value) -> Value {
    if kind != ResidentSourceKind::Watch {
        return config;
    }
    let Value::Object(mut object) = config else {
        return config;
    };
    object
        .entry("recursive")
        .or_insert_with(|| Value::Bool(true));
    object
        .entry("ignoreGlobs")
        .or_insert_with(|| json!(DEFAULT_IGNORE_GLOBS));
    object
        .entry("settleMs")
        .or_insert_with(|| json!(DEFAULT_SETTLE_MS));
    Value::Object(object)
}

/// The running watchers, keyed by source id.
///
/// This lives on [`DesktopRuntime`] rather than on the supervisor so the
/// `resident_snapshot` read model can report `watchingSinceEpochMs` without
/// persisting it: a restart begins a new watching window, and nothing about a
/// window is historical evidence.
#[derive(Clone, Default)]
pub(crate) struct WatchRegistry {
    watchers: Arc<Mutex<BTreeMap<String, RunningWatch>>>,
}

impl WatchRegistry {
    /// When the watcher for this source started, or `None` when it is not
    /// running. A paused Resident therefore reports no active window.
    pub(crate) fn watching_since(&self, source_id: &str) -> Option<i64> {
        self.lock()
            .get(source_id)
            .map(|watch| watch.started_at_epoch_ms)
    }

    /// Stops every watcher of one Resident. Pausing dispatch also stops the
    /// change stream, so a paused Resident cannot queue work it will not run.
    pub(crate) fn stop_resident(&self, chat_id: &str) {
        self.lock().retain(|_, watch| watch.chat_id != chat_id);
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, RunningWatch>> {
        self.watchers
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Number of running watchers. Used by the lifecycle tests to prove that a
    /// second tick never arms a duplicate.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.lock().len()
    }

    /// The injected input channel of one running watcher.
    ///
    /// Tests send synthetic events here so a burst is decided by the aggregator
    /// alone and never by filesystem timing.
    #[cfg(test)]
    pub(crate) fn sender(&self, source_id: &str) -> Option<Sender<WatchInput>> {
        self.lock().get(source_id).map(|watch| watch.input.clone())
    }
}

/// One started watcher plus everything its settled batch needs to be admitted.
struct RunningWatch {
    chat_id: String,
    title: String,
    prompt: Option<String>,
    root: String,
    config_digest: String,
    started_at_epoch_ms: i64,
    /// The watcher's input channel. The OS callback holds the sending half; the
    /// registry keeps one too so a test can inject a synthetic burst instead of
    /// waiting on real filesystem timing.
    #[cfg_attr(not(test), allow(dead_code))]
    input: Sender<WatchInput>,
    receiver: Receiver<WatchInput>,
    aggregator: Aggregator,
    /// Dropping this stops the OS watch and releases its thread.
    _watcher: RecommendedWatcher,
}

/// A source that should be watching right now.
struct DesiredWatch {
    chat_id: String,
    title: String,
    source: ResidentSource,
}

/// Why a watcher could not run. Always pauses the owning Resident.
struct WatchFailure {
    chat_id: String,
    title: String,
    source_id: String,
    detail: String,
}

/// One settled burst, detached from the registry so it can be admitted without
/// holding the watcher lock.
struct Settled {
    chat_id: String,
    title: String,
    prompt: Option<String>,
    root: String,
    source_id: String,
    batch: WatchBatch,
}

/// Reconciles desired and running watchers for one supervisor tick, then admits
/// every settled burst.
pub(crate) fn reconcile(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    now_epoch_ms: i64,
) -> Result<(), String> {
    let (store, desired) = desired_watches(runtime)?;
    let mut wanted = Vec::with_capacity(desired.len());
    let mut failures = Vec::new();
    for candidate in desired {
        match WatchConfig::parse(&candidate.source.config) {
            Ok(config) => wanted.push((candidate, config)),
            Err(detail) => failures.push(WatchFailure {
                chat_id: candidate.chat_id,
                title: candidate.title,
                source_id: candidate.source.source_id,
                detail,
            }),
        }
    }

    {
        let core = runtime
            .lock()
            .map_err(|_| "desktop runtime lock unavailable".to_owned())?;
        let mut watchers = core.watchers.lock();
        // Stop what is no longer wanted — paused, completed, disabled, deleted —
        // and restart anything whose configuration changed.
        watchers.retain(|source_id, watch| {
            wanted.iter().any(|(candidate, config)| {
                &candidate.source.source_id == source_id
                    && watch.chat_id == candidate.chat_id
                    && watch.config_digest == config.digest()
            })
        });
        for (candidate, config) in &wanted {
            let source_id = &candidate.source.source_id;
            if watchers.contains_key(source_id) {
                continue;
            }
            match start_watcher(candidate, config, now_epoch_ms) {
                Ok(watch) => {
                    watchers.insert(source_id.clone(), watch);
                }
                Err(detail) => failures.push(WatchFailure {
                    chat_id: candidate.chat_id.clone(),
                    title: candidate.title.clone(),
                    source_id: source_id.clone(),
                    detail,
                }),
            }
        }
    }

    let (settled, watch_errors) = drain(runtime, now_epoch_ms)?;
    for batch in settled {
        admit_batch(runtime, &store, batch);
    }
    for failure in failures.into_iter().chain(watch_errors) {
        pause_for_dependency(runtime, &failure);
    }
    Ok(())
}

/// The watch sources that should be running right now.
fn desired_watches(
    runtime: &Arc<Mutex<DesktopRuntime>>,
) -> Result<(ResidentStore, Vec<DesiredWatch>), String> {
    let core = runtime
        .lock()
        .map_err(|_| "desktop runtime lock unavailable".to_owned())?;
    let mut desired = Vec::new();
    for record in core
        .residents
        .list_residents()
        .map_err(|error| error.to_string())?
    {
        if !accepts_watch_triggers(record.state) {
            continue;
        }
        for source in core
            .residents
            .list_sources(&record.chat_id, RESIDENT_BRANCH_ID)
            .map_err(|error| error.to_string())?
        {
            if source.kind != ResidentSourceKind::Watch || !source.enabled {
                continue;
            }
            desired.push(DesiredWatch {
                chat_id: record.chat_id.clone(),
                title: record.title.clone(),
                source,
            });
        }
    }
    Ok((core.residents.clone(), desired))
}

/// Starts one OS watcher and its aggregation channel.
///
/// The root is checked here, once, when the watcher starts: a folder that is
/// absent is a dependency failure, not a reason to poll for it.
fn start_watcher(
    candidate: &DesiredWatch,
    config: &WatchConfig,
    started_at_epoch_ms: i64,
) -> Result<RunningWatch, String> {
    let metadata = std::fs::metadata(&config.root).map_err(|error| {
        format!(
            "the watch root '{}' is not available: {error}",
            config.root.display()
        )
    })?;
    if !metadata.is_dir() {
        return Err(format!(
            "the watch root '{}' is not a folder",
            config.root.display()
        ));
    }
    let canonical_root = config
        .root
        .canonicalize()
        .unwrap_or_else(|_| config.root.clone());
    let (input, receiver) = mpsc::channel();
    let callback_input = input.clone();
    let callback_canonical = canonical_root.clone();
    let callback_configured = config.root.clone();
    let mut watcher =
        notify::recommended_watcher(move |result: notify::Result<notify::Event>| match result {
            Ok(event) => {
                let at = now_epoch_ms();
                let kind = event_kind(&event.kind).to_owned();
                for path in event.paths {
                    if let Some(relative) =
                        relative_path(&path, &callback_canonical, &callback_configured)
                    {
                        let _ = callback_input.send(WatchInput::Event {
                            at_epoch_ms: at,
                            kind: kind.clone(),
                            path: relative,
                        });
                    }
                }
            }
            Err(error) => {
                let _ = callback_input.send(WatchInput::Error {
                    detail: error.to_string(),
                });
            }
        })
        .map_err(|error| format!("the filesystem watcher could not start: {error}"))?;
    let mode = if config.recursive {
        RecursiveMode::Recursive
    } else {
        RecursiveMode::NonRecursive
    };
    watcher.watch(&canonical_root, mode).map_err(|error| {
        format!(
            "the filesystem watcher could not watch '{}': {error}",
            config.root.display()
        )
    })?;
    Ok(RunningWatch {
        chat_id: candidate.chat_id.clone(),
        title: candidate.title.clone(),
        prompt: candidate.source.prompt.clone(),
        root: candidate.source.config["root"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| config.root.to_string_lossy().into_owned()),
        config_digest: config.digest(),
        started_at_epoch_ms,
        input,
        receiver,
        aggregator: Aggregator::new(config),
        _watcher: watcher,
    })
}

/// Drains every running watcher, stops the failed ones, and returns settled
/// bursts plus dependency failures.
fn drain(
    runtime: &Arc<Mutex<DesktopRuntime>>,
    now_epoch_ms: i64,
) -> Result<(Vec<Settled>, Vec<WatchFailure>), String> {
    let core = runtime
        .lock()
        .map_err(|_| "desktop runtime lock unavailable".to_owned())?;
    let mut watchers = core.watchers.lock();
    let mut settled = Vec::new();
    let mut failures = Vec::new();
    let mut finished = Vec::new();
    for (source_id, watch) in watchers.iter_mut() {
        while let Ok(input) = watch.receiver.try_recv() {
            watch.aggregator.ingest(input);
        }
        if let Some(detail) = watch.aggregator.take_error() {
            failures.push(WatchFailure {
                chat_id: watch.chat_id.clone(),
                title: watch.title.clone(),
                source_id: source_id.clone(),
                detail: format!("the filesystem watcher failed: {detail}"),
            });
            // The watch is no longer trustworthy, so it stops rather than
            // reporting the same failure on every tick.
            finished.push(source_id.clone());
            continue;
        }
        if let Some(batch) = watch.aggregator.take_batch(now_epoch_ms) {
            settled.push(Settled {
                chat_id: watch.chat_id.clone(),
                title: watch.title.clone(),
                prompt: watch.prompt.clone(),
                root: watch.root.clone(),
                source_id: source_id.clone(),
                batch,
            });
        }
    }
    for source_id in finished {
        watchers.remove(&source_id);
    }
    Ok((settled, failures))
}

/// Admits one settled burst as exactly one queue item.
///
/// The group key is `watch:<source_id>`, so a burst that settles while a pass is
/// running supersedes the earlier pending item and the store merges both path
/// unions into the new payload — no observation is lost and the queue never
/// grows a second watch item for the same source.
fn admit_batch(runtime: &Arc<Mutex<DesktopRuntime>>, store: &ResidentStore, settled: Settled) {
    let path_count = settled.batch.paths.len();
    let fact_chat_id = settled.chat_id.clone();
    // The standing prompt is read now, not cached with the watcher: its owner
    // may edit it while a burst is settling, and the pass that runs must use
    // what is stored. A read failure falls back to the trigger default, just
    // like a Resident that has no standing prompt.
    let resident_prompt = match store.load_resident(&settled.chat_id, RESIDENT_BRANCH_ID) {
        Ok(record) => record.and_then(|record| record.prompt),
        Err(error) => {
            eprintln!(
                "aworkit: could not read Resident '{}' standing prompt: {error}",
                settled.chat_id
            );
            None
        }
    };
    let listing = path_listing(&settled.batch.paths);
    let prompt = render_prompt(
        settled.prompt.as_deref(),
        resident_prompt.as_deref(),
        &settled.title,
        None,
        Some(&listing),
        || default_prompt(&settled.title, &listing),
    );
    let item_id = watch_item_id(&settled.chat_id, &settled.source_id, &settled.batch);
    let group_key = format!("watch:{}", settled.source_id);
    let item = NewQueueItem {
        item_id: item_id.clone(),
        chat_id: settled.chat_id.clone(),
        branch_id: RESIDENT_BRANCH_ID.into(),
        source_id: Some(settled.source_id.clone()),
        origin: QueueOrigin::Watch,
        group_key: Some(group_key.clone()),
        prompt,
        payload: json!({
            "kind": "watch",
            "root": settled.root,
            "paths": settled.batch.paths,
            "events": settled.batch.events,
        }),
        prompt_id: None,
        idempotency_key: None,
        callback_url: None,
        created_at_epoch_ms: settled.batch.settled_at_epoch_ms,
    };
    match store.admit(&item) {
        Ok(outcome) => {
            if let Err(error) =
                store.mark_source_fired(&settled.source_id, settled.batch.settled_at_epoch_ms)
            {
                // The queue row is durable; the last-fired stamp is
                // informational, so a failure here must not drop the pass.
                eprintln!("aworkit: could not stamp Resident source fired time: {error}");
            }
            let fact = (
                "chat.resident-trigger-accepted",
                json!({
                    "residentId": settled.chat_id,
                    "itemId": item_id,
                    "sourceId": settled.source_id,
                    "origin": "watch",
                    "groupKey": group_key,
                    "coalescedItemIds": outcome.superseded_item_ids,
                    "paths": path_count,
                    "settledAtEpochMs": settled.batch.settled_at_epoch_ms,
                    "createdAt": now_label(),
                }),
            );
            if let Err(error) = pass::append_facts(
                runtime,
                &fact_chat_id,
                &format!("resident.watch.{item_id}"),
                vec![fact],
            ) {
                // A lost audit append never stops the pass it announced.
                eprintln!("aworkit: could not record an accepted watch trigger: {error}");
            }
        }
        Err(AdmitError::QueueFull { limit }) => {
            // The batch is dropped, not retried: keeping it would spin against a
            // queue that only a running or user action can drain.
            eprintln!(
                "aworkit: Resident '{}' queue is full ({limit}); watch batch for source '{}' is dropped",
                settled.title, settled.source_id
            );
        }
        Err(error) => {
            eprintln!(
                "aworkit: could not admit a watch batch for Resident '{}': {error}",
                settled.title
            );
        }
    }
}

/// Pauses a Resident on a watch dependency failure and records the audit fact.
///
/// A Resident that is already paused or completed keeps its state: the failure
/// of a watcher that should not be running must not rewrite a pause reason the
/// operator can see.
fn pause_for_dependency(runtime: &Arc<Mutex<DesktopRuntime>>, failure: &WatchFailure) {
    let now = now_epoch_ms();
    let detail = truncate(&failure.detail, MAX_PAUSE_DETAIL_BYTES);
    let record = {
        let core = match runtime.lock() {
            Ok(core) => core,
            Err(_) => {
                eprintln!(
                    "aworkit: cannot pause Resident '{}': desktop runtime lock unavailable",
                    failure.title
                );
                return;
            }
        };
        let current = match core
            .residents
            .load_resident(&failure.chat_id, RESIDENT_BRANCH_ID)
        {
            Ok(Some(record)) => record,
            _ => return,
        };
        if !accepts_watch_triggers(current.state) {
            return;
        }
        match core.residents.set_resident_state(
            &failure.chat_id,
            RESIDENT_BRANCH_ID,
            ResidentState::Paused,
            Some(PauseReason::Dependency),
            Some(&detail),
            now,
        ) {
            Ok(record) => record,
            Err(error) => {
                eprintln!(
                    "aworkit: could not pause Resident '{}' on a watch failure: {error}",
                    failure.title
                );
                return;
            }
        }
    };
    let command_id = format!(
        "resident.watch-error.{}",
        &digest_bytes(
            format!(
                "aworkit-resident-watch-error-v1:{}:{}:{now}",
                failure.chat_id, failure.source_id
            )
            .as_bytes()
        )[..40]
    );
    let fact = (
        "chat.resident-state-changed",
        json!({
            "residentId": record.chat_id,
            "state": "paused",
            "reason": "dependency",
            "detail": detail,
            "cause": "watch_error",
            "sourceId": failure.source_id,
            "passCancelled": false,
            "createdAt": now_label(),
        }),
    );
    if let Err(error) = pass::append_facts(runtime, &failure.chat_id, &command_id, vec![fact]) {
        eprintln!("aworkit: could not record a Resident watch failure: {error}");
    }
}

/// Whether a Resident in this state still wants its watchers.
fn accepts_watch_triggers(state: ResidentState) -> bool {
    matches!(state, ResidentState::Idle | ResidentState::Running)
}

/// The durable queue identity of one settled burst.
///
/// Derived from the source, the settle time and the changed paths, so two
/// different bursts can never share an item identity while a re-delivery of the
/// same batch stays recognisable.
fn watch_item_id(chat_id: &str, source_id: &str, batch: &WatchBatch) -> String {
    let digest = digest_bytes(
        format!(
            "aworkit-resident-watch-v1:{chat_id}:{source_id}:{}:{}",
            batch.settled_at_epoch_ms,
            batch.paths.join("\u{1f}")
        )
        .as_bytes(),
    );
    format!("queue.{}", &digest[..24])
}

/// The deterministic default for a burst that found no template anywhere.
fn default_prompt(resident_title: &str, listing: &str) -> String {
    format!(
        "Files changed in the watched folder of Resident \"{resident_title}\":\n{listing}\n\nReview the changes and continue the Resident's work."
    )
}

/// Truncates `text` to at most `limit` bytes on a character boundary.
fn truncate(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// The changed paths as a bounded, newline-separated list.
fn path_listing(paths: &[String]) -> String {
    if paths.is_empty() {
        return "(no changed path was reported)".to_owned();
    }
    let mut lines = paths
        .iter()
        .take(MAX_PROMPT_PATHS)
        .cloned()
        .collect::<Vec<_>>();
    if paths.len() > MAX_PROMPT_PATHS {
        lines.push(format!("… and {} more", paths.len() - MAX_PROMPT_PATHS));
    }
    lines.join("\n")
}

/// The short name of one OS event kind, as the payload records it.
fn event_kind(kind: &EventKind) -> &'static str {
    match kind {
        EventKind::Create(_) => "create",
        EventKind::Modify(_) => "modify",
        EventKind::Remove(_) => "remove",
        EventKind::Access(_) => "access",
        _ => "other",
    }
}

/// The event path relative to the root, `/`-separated.
///
/// The OS may report either the path that was watched or its canonical form, so
/// both are tried. A path outside the root is not this source's change.
fn relative_path(path: &Path, canonical_root: &Path, configured_root: &Path) -> Option<String> {
    let relative = path
        .strip_prefix(canonical_root)
        .or_else(|_| path.strip_prefix(configured_root))
        .ok()?;
    let joined = relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/");
    (!joined.is_empty()).then_some(joined)
}

fn default_ignore_globs() -> Vec<String> {
    DEFAULT_IGNORE_GLOBS
        .iter()
        .map(|glob| (*glob).to_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(settle_ms: i64) -> WatchConfig {
        WatchConfig {
            root: PathBuf::from("/tmp/watched"),
            recursive: true,
            ignore_globs: default_ignore_globs(),
            settle_ms,
        }
    }

    #[test]
    fn a_stored_config_without_the_optional_keys_gets_the_documented_defaults() {
        let parsed = WatchConfig::parse(&json!({"root": "/tmp/watched"})).expect("config");
        assert_eq!(parsed.root, PathBuf::from("/tmp/watched"));
        assert!(parsed.recursive, "recursive is the default");
        assert_eq!(parsed.ignore_globs, default_ignore_globs());
        assert_eq!(parsed.settle_ms, 800);
    }

    #[test]
    fn a_stored_config_keeps_its_explicit_values() {
        let parsed = WatchConfig::parse(&json!({
            "root": "/tmp/watched",
            "recursive": false,
            "ignoreGlobs": ["build/**"],
            "settleMs": 2_500
        }))
        .expect("config");
        assert!(!parsed.recursive);
        assert_eq!(parsed.ignore_globs, vec!["build/**".to_owned()]);
        assert_eq!(parsed.settle_ms, 2_500);
    }

    #[test]
    fn an_unusable_config_is_rejected_with_a_readable_reason() {
        assert!(WatchConfig::parse(&json!({})).is_err());
        assert!(WatchConfig::parse(&json!({"root": "relative/dir"})).is_err());
        assert!(WatchConfig::parse(&json!({"root": "/tmp", "settleMs": 50})).is_err());
        assert!(WatchConfig::parse(&json!({"root": "/tmp", "settleMs": 20_000})).is_err());
        assert!(WatchConfig::parse(&json!({"root": "/tmp", "recursive": "yes"})).is_err());
        assert!(WatchConfig::parse(&json!({"root": "/tmp", "ignoreGlobs": [1]})).is_err());
    }

    #[test]
    fn normalization_adds_only_the_documented_defaults() {
        let normalized = normalize_config(
            ResidentSourceKind::Watch,
            json!({"root": "/tmp/watched", "settleMs": 400}),
        );
        assert_eq!(normalized["root"], "/tmp/watched");
        assert_eq!(normalized["recursive"], true);
        assert_eq!(normalized["settleMs"], 400, "an explicit value wins");
        assert_eq!(normalized["ignoreGlobs"], json!(DEFAULT_IGNORE_GLOBS));
        assert_eq!(
            normalized.as_object().map(|object| object.len()),
            Some(4),
            "no key outside the documented shape is invented"
        );

        // Another kind is untouched.
        let interval = json!({"intervalSeconds": 60});
        assert_eq!(
            normalize_config(ResidentSourceKind::Interval, interval.clone()),
            interval
        );
    }

    #[test]
    fn a_change_digest_ignores_the_prompt_and_reacts_to_the_config() {
        assert_eq!(config(800).digest(), config(800).digest());
        assert_ne!(config(800).digest(), config(400).digest());
        let mut deeper = config(800);
        deeper.recursive = false;
        assert_ne!(config(800).digest(), deeper.digest());
    }

    #[test]
    fn the_default_prompt_names_the_resident_and_lists_the_paths() {
        let paths = vec!["src/main.rs".to_owned(), "notes.txt".to_owned()];
        let listing = path_listing(&paths);
        let prompt = render_prompt(None, None, "Nightly triage", None, Some(&listing), || {
            default_prompt("Nightly triage", &listing)
        });
        assert!(prompt.contains("Nightly triage"));
        assert!(prompt.contains("src/main.rs\nnotes.txt"));
    }

    #[test]
    fn the_resident_prompt_is_used_unless_the_source_overrides_it() {
        let listing = "a.txt";
        let standing = render_prompt(
            None,
            Some("{source}: {paths}"),
            "Triage",
            None,
            Some(listing),
            || default_prompt("Triage", listing),
        );
        assert_eq!(standing, "Triage: a.txt");
        assert_eq!(
            render_prompt(
                Some("source wins"),
                Some("{source}: {paths}"),
                "Triage",
                None,
                Some(listing),
                || default_prompt("Triage", listing),
            ),
            "source wins"
        );
    }

    #[test]
    fn a_template_renders_source_and_paths_and_keeps_unknown_placeholders() {
        let paths = vec!["a.txt".to_owned(), "b.txt".to_owned()];
        let listing = path_listing(&paths);
        assert_eq!(
            render_prompt(
                Some("{source}: {paths}; {unknown} stays."),
                None,
                "Triage",
                None,
                Some(&listing),
                || default_prompt("Triage", &listing),
            ),
            "Triage: a.txt\nb.txt; {unknown} stays."
        );
    }

    #[test]
    fn a_long_path_list_is_capped_with_an_omitted_count() {
        let paths = (0..25)
            .map(|index| format!("file{index:02}.txt"))
            .collect::<Vec<_>>();
        let listing = path_listing(&paths);
        assert_eq!(listing.lines().count(), MAX_PROMPT_PATHS + 1);
        assert!(listing.ends_with("… and 5 more"));
        assert!(!listing.contains("file24.txt"));
    }

    #[test]
    fn a_rendered_prompt_is_bounded_to_eight_kibibytes() {
        let paths = (0..20)
            .map(|index| format!("{index}-{}", "€".repeat(200)))
            .collect::<Vec<_>>();
        let listing = path_listing(&paths);
        let prompt = render_prompt(None, None, "Nightly triage", None, Some(&listing), || {
            default_prompt("Nightly triage", &listing)
        });
        assert!(
            prompt.len() <= super::super::prompt::MAX_RENDERED_PROMPT_BYTES,
            "{}",
            prompt.len()
        );
        assert!(prompt.is_char_boundary(prompt.len()));
    }

    #[test]
    fn an_event_path_is_relative_to_either_root_form() {
        assert_eq!(
            relative_path(
                Path::new("/srv/root/src/main.rs"),
                Path::new("/srv/root"),
                Path::new("/srv/root")
            )
            .as_deref(),
            Some("src/main.rs")
        );
        // The OS reported a canonical path while the config kept a symlinked one.
        assert_eq!(
            relative_path(
                Path::new("/real/root/a.txt"),
                Path::new("/real/root"),
                Path::new("/link/root")
            )
            .as_deref(),
            Some("a.txt")
        );
        assert_eq!(
            relative_path(
                Path::new("/elsewhere/a.txt"),
                Path::new("/real/root"),
                Path::new("/link/root")
            ),
            None
        );
        assert_eq!(
            relative_path(
                Path::new("/real/root"),
                Path::new("/real/root"),
                Path::new("/real/root")
            ),
            None,
            "the root itself is not a changed path"
        );
    }
}
