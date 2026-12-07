//! The interval trigger source: a scheduled timer driven by the supervisor tick.
//!
//! There is no timer thread and no second scheduler. Every supervisor tick (at
//! most every 250 ms) asks this module which enabled interval sources of a
//! Resident that may still run (`idle` or `running`) have reached their
//! persisted `next_due_at_epoch_ms` cursor.
//!
//! The cursor is the whole schedule. It advances from its previous value, never
//! from "now" and never from the completion time of a pass, so a long absence, a
//! slow pass or a burst of ticks can never shift the phase.
//!
//! Two schedule kinds share that one rule (v2 §1):
//! - `every { value, unit }` is a fixed period from [`aworkit_local_store`];
//!   the cursor advances by whole periods, so a daily-ish period keeps its
//!   wall time and a 15-minute timer keeps its phase.
//! - `daily { at: "HH:MM" }` is a wall-clock anchor; the cursor advances one
//!   local calendar day at a time, so the occurrence keeps its time of day.
//! - the legacy `{"intervalSeconds": n}` still reads as `every n seconds`.
//!
//! Rules (specification §5):
//! - no cursor: arm the next boundary and admit nothing, so enabling a timer
//!   never runs a pass immediately;
//! - `now >= next_due`: advance the cursor until it is strictly in the future,
//!   count the boundaries passed, admit exactly one tick;
//! - a refused admission (a full queue) still leaves the cursor advanced: that
//!   tick is stale and is never retried in a loop;
//! - `paused` and `completed` Residents are never evaluated, and resuming
//!   re-arms every interval source, so a pause never produces a catch-up burst;
//! - the startup jitter delays only the first evaluation after the supervisor
//!   starts. It is derived from the Chat id, bounded by `jitterSeconds`, and
//!   never applied to the stored cursor.
//!
//! Prompt templates support `{source}` (the Resident title the operator sees)
//! and `{time}` (the scheduled boundary as RFC 3339 local time). A source
//! template wins over the Resident's standing prompt; without either, the
//! deterministic default below applies. Any other placeholder stays literal,
//! and the rendered prompt is bounded to 8 KiB.

use std::time::{Duration, Instant};

use aworkit_local_store::{
    AdmitError, IntervalSchedule, NewQueueItem, QueueOrigin, ResidentRecord, ResidentSource,
    ResidentSourceKind, ResidentState, ResidentStore, interval_schedule, jitter_seconds,
    normalize_interval_config,
};
use serde_json::{Value, json};
use time::{
    Date, OffsetDateTime, PrimitiveDateTime, Time, UtcOffset,
    format_description::well_known::Rfc3339,
};

use super::super::types::RESIDENT_BRANCH_ID;
use super::prompt::render_prompt;
use crate::runtime::digest::digest_bytes;
use crate::runtime::history::now_label;

/// Longest startup jitter, in milliseconds (specification §5: 0..5 s).
const MAX_STARTUP_JITTER_MILLIS: u64 = 5_000;
/// One local day in milliseconds, used only as a last-resort step.
const MILLIS_PER_DAY: i64 = 86_400_000;
/// A ceiling on how many local days one advance may step through.
///
/// A cursor this far behind is already meaningless, so the cap only keeps a
/// corrupt cursor from turning one supervisor tick into an unbounded loop.
const MAX_DAILY_STEPS: u64 = 366 * 200;

/// One tick this evaluation admitted.
///
/// The queue row is already durable when this value exists; the caller only
/// still records the audit fact. Keeping the two apart is what lets the
/// admission stay the operational truth even when the event append fails.
pub(crate) struct AdmittedTick {
    pub(crate) chat_id: String,
    item_id: String,
    source_id: String,
    group_key: String,
    due_at_epoch_ms: i64,
    fired_at_epoch_ms: i64,
    missed_intervals: u64,
    catch_up: bool,
    superseded_item_ids: Vec<String>,
}

impl AdmittedTick {
    /// The unique audit identity of this accepted trigger.
    pub(crate) fn command_id(&self) -> String {
        format!("resident.tick.{}", self.item_id)
    }

    /// The `chat.resident-trigger-accepted` fact (specification §4, step 3).
    pub(crate) fn fact(&self) -> (&'static str, Value) {
        (
            "chat.resident-trigger-accepted",
            json!({
                "residentId": self.chat_id,
                "itemId": self.item_id,
                "sourceId": self.source_id,
                "origin": "interval",
                "groupKey": self.group_key,
                "coalescedItemIds": self.superseded_item_ids,
                "dueAtEpochMs": self.due_at_epoch_ms,
                "firedAtEpochMs": self.fired_at_epoch_ms,
                "missedIntervals": self.missed_intervals,
                "catchUp": self.catch_up,
                "createdAt": now_label(),
            }),
        )
    }
}

/// Evaluates interval cursors for one supervisor lifetime.
pub(crate) struct IntervalEvaluator {
    /// Supervisor start. Used only to bound the startup jitter window.
    started: Instant,
}

impl IntervalEvaluator {
    pub(crate) fn new() -> Self {
        Self {
            started: Instant::now(),
        }
    }

    /// Evaluates every eligible source once and returns the admitted ticks.
    ///
    /// The caller supplies the store handle and the clock reading, so this
    /// needs no runtime lock and never blocks navigation or another Chat while
    /// it renders and admits.
    pub(crate) fn evaluate(
        &self,
        store: &ResidentStore,
        now_epoch_ms: i64,
    ) -> Result<Vec<AdmittedTick>, String> {
        let mut admitted = Vec::new();
        for record in store.list_residents().map_err(|error| error.to_string())? {
            if !accepts_triggers(record.state) {
                continue;
            }
            for source in store
                .list_sources(&record.chat_id, RESIDENT_BRANCH_ID)
                .map_err(|error| error.to_string())?
            {
                if source.kind != ResidentSourceKind::Interval || !source.enabled {
                    continue;
                }
                if self.started.elapsed() < startup_delay(&record.chat_id, &source.config) {
                    continue;
                }
                if let Some(tick) = self.evaluate_source(store, &record, &source, now_epoch_ms)? {
                    admitted.push(tick);
                }
            }
        }
        Ok(admitted)
    }

    /// Arms, ignores, or fires one source.
    fn evaluate_source(
        &self,
        store: &ResidentStore,
        record: &ResidentRecord,
        source: &ResidentSource,
        now_epoch_ms: i64,
    ) -> Result<Option<AdmittedTick>, String> {
        let Some(schedule) = schedule_of(&source.config) else {
            eprintln!(
                "aworkit: Resident source '{}' has no usable interval schedule",
                source.source_id
            );
            return Ok(None);
        };
        match source.next_due_at_epoch_ms {
            None => {
                // A source without a cursor is armed, never fired.
                arm(
                    store,
                    &source.source_id,
                    next_due_after(schedule, now_epoch_ms),
                )?;
                Ok(None)
            }
            Some(due) if now_epoch_ms < due => Ok(None),
            Some(_) => self.fire(store, record, source, now_epoch_ms, schedule),
        }
    }

    /// Admits one tick for a due source.
    fn fire(
        &self,
        store: &ResidentStore,
        record: &ResidentRecord,
        source: &ResidentSource,
        now_epoch_ms: i64,
        schedule: IntervalSchedule,
    ) -> Result<Option<AdmittedTick>, String> {
        // Re-read the operational rows immediately before writing, so a pause,
        // a disable or a re-arm that happened after the planning read wins.
        let Some(current) = store
            .load_resident(&record.chat_id, RESIDENT_BRANCH_ID)
            .map_err(|error| error.to_string())?
        else {
            return Ok(None);
        };
        if !accepts_triggers(current.state) {
            return Ok(None);
        }
        let Some(current_source) = store
            .list_sources(&current.chat_id, RESIDENT_BRANCH_ID)
            .map_err(|error| error.to_string())?
            .into_iter()
            .find(|candidate| candidate.source_id == source.source_id)
        else {
            return Ok(None);
        };
        if !current_source.enabled || current_source.kind != ResidentSourceKind::Interval {
            return Ok(None);
        }
        let Some(due) = current_source.next_due_at_epoch_ms else {
            arm(
                store,
                &current_source.source_id,
                next_due_after(schedule, now_epoch_ms),
            )?;
            return Ok(None);
        };
        if now_epoch_ms < due {
            return Ok(None);
        }

        let (next_due, missed_intervals) = advance(schedule, due, now_epoch_ms);
        let catch_up = missed_intervals > 1;
        let scheduled = local_rfc3339(due);
        let prompt = render_prompt(
            current_source.prompt.as_deref(),
            current.prompt.as_deref(),
            &current.title,
            Some(&scheduled),
            None,
            || {
                format!(
                    "Scheduled wake-up for Resident \"{}\" at {scheduled}.",
                    current.title
                )
            },
        );
        let item_id = tick_item_id(
            &current.chat_id,
            &current_source.source_id,
            due,
            now_epoch_ms,
        );
        let group_key = format!("tick:{}", current_source.source_id);
        let item = NewQueueItem {
            item_id: item_id.clone(),
            chat_id: current.chat_id.clone(),
            branch_id: RESIDENT_BRANCH_ID.into(),
            source_id: Some(current_source.source_id.clone()),
            origin: QueueOrigin::Interval,
            group_key: Some(group_key.clone()),
            prompt,
            payload: json!({
                "kind": "interval",
                "sourceId": current_source.source_id,
                "dueAtEpochMs": due,
                "firedAtEpochMs": now_epoch_ms,
                "catchUp": catch_up,
                "missedIntervals": missed_intervals,
            }),
            // A timer tick names no prompt; only the HTTP API route does.
            prompt_id: None,
            idempotency_key: None,
            callback_url: None,
            created_at_epoch_ms: now_epoch_ms,
        };

        // Advance before admitting: a crash between the two writes loses one
        // tick and can never admit the same boundary twice.
        store
            .arm_interval(&current_source.source_id, next_due)
            .map_err(|error| error.to_string())?;
        match store.admit(&item) {
            Ok(outcome) => {
                if let Err(error) = store.mark_source_fired(&current_source.source_id, now_epoch_ms)
                {
                    // Cursor and queue row are durable; the last-fired stamp is
                    // informational, so a failure here must not stop the pass.
                    eprintln!("aworkit: could not stamp Resident source fired time: {error}");
                }
                Ok(Some(AdmittedTick {
                    chat_id: current.chat_id,
                    item_id,
                    source_id: current_source.source_id,
                    group_key,
                    due_at_epoch_ms: due,
                    fired_at_epoch_ms: now_epoch_ms,
                    missed_intervals,
                    catch_up,
                    superseded_item_ids: outcome.superseded_item_ids,
                }))
            }
            Err(AdmitError::QueueFull { limit }) => {
                // The cursor already moved past this boundary, so the tick is
                // stale. Nothing retries it and the next boundary is admitted
                // on its own; a full queue therefore never spins.
                eprintln!(
                    "aworkit: Resident '{}' queue is full ({limit}); interval tick for source '{}' is stale",
                    current.title, current_source.source_id
                );
                Ok(None)
            }
            Err(error) => {
                eprintln!(
                    "aworkit: could not admit an interval tick for Resident '{}': {error}",
                    current.title
                );
                Ok(None)
            }
        }
    }
}

/// Re-arms every interval source of one Resident to its next boundary after
/// `now`.
///
/// Resuming after a pause uses this so the boundaries that passed while
/// dispatch was suspended never become a burst: an `every` source is one period
/// out, a `daily` source is its next local occurrence. Pausing itself does not
/// touch the cursor.
pub(crate) fn rearm_interval_sources(
    store: &ResidentStore,
    chat_id: &str,
    now_epoch_ms: i64,
) -> Result<(), String> {
    for source in store
        .list_sources(chat_id, RESIDENT_BRANCH_ID)
        .map_err(|error| error.to_string())?
    {
        if source.kind != ResidentSourceKind::Interval {
            continue;
        }
        let Some(schedule) = schedule_of(&source.config) else {
            continue;
        };
        arm(
            store,
            &source.source_id,
            next_due_after(schedule, now_epoch_ms),
        )?;
    }
    Ok(())
}

/// The cursor a newly created or edited interval source is armed with.
///
/// The command surface uses this so a new source never runs immediately: an
/// `every` source is one period out, a `daily` source is its next local
/// occurrence strictly after `now`.
pub(crate) fn next_due_at(
    kind: ResidentSourceKind,
    config: &Value,
    now_epoch_ms: i64,
) -> Option<i64> {
    if kind != ResidentSourceKind::Interval {
        return None;
    }
    Some(next_due_after(schedule_of(config)?, now_epoch_ms))
}

/// The canonical stored form of an interval config.
///
/// Every write goes through this, so a source created from a legacy
/// `intervalSeconds` payload is stored as the equivalent v2 `schedule` and one
/// shape is what the store and the UI read back (v2 §1). A config the parser
/// refuses is passed through untouched: validation belongs to the store, and
/// rewriting a refused config would hide the reason.
pub(crate) fn normalize_config(config: Value) -> Value {
    let Some(object) = config.as_object() else {
        return config;
    };
    let Ok(schedule) = interval_schedule(object) else {
        return config;
    };
    normalize_interval_config(schedule, jitter_seconds(object).unwrap_or(0))
}

/// Whether two interval configs describe the same schedule.
///
/// Editing a source's prompt keeps its cursor; changing its schedule is a new
/// phase, so the caller re-arms from `now` exactly like a new source.
pub(crate) fn same_schedule(left: &Value, right: &Value) -> bool {
    schedule_of(left) == schedule_of(right)
}

/// Whether a Resident in this state still accepts triggers.
fn accepts_triggers(state: ResidentState) -> bool {
    matches!(state, ResidentState::Idle | ResidentState::Running)
}

/// The schedule a stored config means, or `None` when it cannot be read.
fn schedule_of(config: &Value) -> Option<IntervalSchedule> {
    interval_schedule(config.as_object()?).ok()
}

/// The next boundary strictly after `now`.
///
/// This is where a fresh cursor comes from, for arming and for re-arming after
/// a pause.
fn next_due_after(schedule: IntervalSchedule, now_epoch_ms: i64) -> i64 {
    match schedule {
        IntervalSchedule::Every { period_millis } => now_epoch_ms.saturating_add(period_millis),
        IntervalSchedule::Daily { hour, minute } => {
            next_daily_occurrence(now_epoch_ms, hour, minute)
                .unwrap_or_else(|| now_epoch_ms.saturating_add(MILLIS_PER_DAY))
        }
    }
}

/// Advances one cursor past `now`, returning the new cursor and how many
/// boundaries were passed.
fn advance(schedule: IntervalSchedule, due: i64, now: i64) -> (i64, u64) {
    match schedule {
        IntervalSchedule::Every { period_millis } => advance_cursor(due, now, period_millis),
        IntervalSchedule::Daily { hour, minute } => advance_daily(due, now, hour, minute),
    }
}

/// Advances a fixed-rate cursor past `now`.
///
/// Returns the new cursor and how many interval boundaries were passed. The
/// new cursor is always strictly in the future of `now`, and the difference
/// from the old cursor is a whole number of intervals, so the phase survives
/// any gap.
fn advance_cursor(next_due: i64, now: i64, interval_ms: i64) -> (i64, u64) {
    if interval_ms <= 0 || now < next_due {
        return (next_due, 0);
    }
    let behind = i128::from(now) - i128::from(next_due);
    let intervals = behind / i128::from(interval_ms) + 1;
    let advanced = i128::from(next_due) + intervals * i128::from(interval_ms);
    (
        i64::try_from(advanced).unwrap_or(i64::MAX),
        u64::try_from(intervals).unwrap_or(u64::MAX),
    )
}

/// Advances a wall-clock cursor one local day at a time past `now`.
///
/// Stepping by local days (rather than by a fixed 24 hours) is what keeps the
/// occurrence at its time of day across a DST change. The count is the number of
/// boundaries that were due, starting with the one being fired, so a multi-day
/// absence is exactly one catch-up tick with an honest `missedIntervals`.
fn advance_daily(due: i64, now: i64, hour: u8, minute: u8) -> (i64, u64) {
    let Some(mut next) = next_daily_occurrence(due, hour, minute) else {
        return (due, 0);
    };
    let mut missed = 1u64;
    while next <= now && missed < MAX_DAILY_STEPS {
        match next_daily_occurrence(next, hour, minute) {
            Some(step) => {
                next = step;
                missed += 1;
            }
            None => break,
        }
    }
    if next <= now {
        // Unreachable for a sane cursor and clock; advancing past `now` keeps a
        // corrupt cursor from admitting a tick on every supervisor pass.
        next = next_daily_occurrence(now, hour, minute)
            .unwrap_or_else(|| now.saturating_add(MILLIS_PER_DAY));
    }
    (next, missed)
}

/// The local occurrence of `hour:minute` strictly after `after_epoch_ms`.
///
/// DST caveat (accepted in v1, v2 §1): the wall time is resolved against the
/// offset the host reports for that instant, refined once for the offset that
/// actually applies there. Around a transition the occurrence can therefore
/// move by the offset change - a skipped 02:30 happens at 03:30, and a repeated
/// 01:30 fires once. This is not a timezone system: v1 reads the host's local
/// offset only, exactly like the budget day key and the rendered prompt time.
fn next_daily_occurrence(after_epoch_ms: i64, hour: u8, minute: u8) -> Option<i64> {
    let mut date = local_datetime(after_epoch_ms).date();
    for _ in 0..MAX_DAILY_STEPS {
        let at = local_occurrence(date, hour, minute)?;
        if at > after_epoch_ms {
            return Some(at);
        }
        date = date.next_day()?;
    }
    None
}

/// The epoch millisecond of `hour:minute` on one local calendar date.
fn local_occurrence(date: Date, hour: u8, minute: u8) -> Option<i64> {
    let wall = PrimitiveDateTime::new(date, Time::from_hms(hour, minute, 0).ok()?);
    // Two-step offset lookup: ask which offset applies by reading the wall time
    // as UTC, then refine with the offset at the instant that produced.
    let guess = UtcOffset::local_offset_at(wall.assume_utc()).unwrap_or(UtcOffset::UTC);
    let refined = UtcOffset::local_offset_at(wall.assume_offset(guess)).unwrap_or(guess);
    Some(
        wall.assume_offset(refined)
            .unix_timestamp()
            .saturating_mul(1_000),
    )
}

/// Moves one cursor to `due_epoch_ms`.
fn arm(store: &ResidentStore, source_id: &str, due_epoch_ms: i64) -> Result<(), String> {
    store
        .arm_interval(source_id, due_epoch_ms)
        .map_err(|error| error.to_string())
}

/// The deterministic per-Resident startup jitter, in `0..=5000` ms.
fn chat_jitter_millis(chat_id: &str) -> u64 {
    let digest = digest_bytes(format!("aworkit-resident-startup-jitter-v1:{chat_id}").as_bytes());
    let prefix = u32::from_str_radix(digest.get(..8).unwrap_or_default(), 16).unwrap_or(0);
    u64::from(prefix) % (MAX_STARTUP_JITTER_MILLIS + 1)
}

/// This source's startup delay: the Chat's jitter, bounded by `jitterSeconds`.
fn startup_delay(chat_id: &str, config: &Value) -> Duration {
    let ceiling = config
        .get("jitterSeconds")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .saturating_mul(1_000);
    Duration::from_millis(chat_jitter_millis(chat_id).min(ceiling))
}

/// The durable queue identity of one tick.
///
/// Derived from the boundary and the firing time, so two different ticks can
/// never share an item identity even though the group key coalesces them.
fn tick_item_id(chat_id: &str, source_id: &str, due: i64, fired: i64) -> String {
    let digest = digest_bytes(
        format!("aworkit-resident-interval-v1:{chat_id}:{source_id}:{due}:{fired}").as_bytes(),
    );
    format!("queue.{}", &digest[..24])
}

/// The scheduled boundary as RFC 3339 in the host's local offset.
pub(crate) fn local_rfc3339(epoch_ms: i64) -> String {
    local_datetime(epoch_ms)
        .format(&Rfc3339)
        .unwrap_or_else(|_| "an unknown time".into())
}

/// One instant read on the host's local wall clock.
///
/// The local offset is asked for at that instant, so the rendered time and the
/// daily schedule agree about what "local" means even across a transition.
fn local_datetime(epoch_ms: i64) -> OffsetDateTime {
    let nanos = i128::from(epoch_ms).saturating_mul(1_000_000);
    let utc =
        OffsetDateTime::from_unix_timestamp_nanos(nanos).unwrap_or(OffsetDateTime::UNIX_EPOCH);
    UtcOffset::local_offset_at(utc).map_or(utc, |offset| utc.to_offset(offset))
}

#[cfg(test)]
mod tests {
    use aworkit_local_store::{CreateResidentRequest, QueueStatus};
    use tempfile::TempDir;

    use super::*;

    fn store() -> (TempDir, ResidentStore) {
        let root = TempDir::new().expect("temporary profile");
        let store = ResidentStore::open(root.path().join("history").join("aworkit.sqlite3"))
            .expect("resident store");
        (root, store)
    }

    fn resident(store: &ResidentStore, chat_id: &str) -> ResidentRecord {
        store
            .create_resident(&CreateResidentRequest {
                chat_id: chat_id.into(),
                branch_id: RESIDENT_BRANCH_ID.into(),
                title: "Nightly triage".into(),
                workflow_id: "workflow.simple-chat".into(),
                project_id: None,
                daily_budget_micros: None,
                provider_retry_limit: 10,
                prompt: None,
                created_at_epoch_ms: 1,
            })
            .expect("resident row")
    }

    fn source(
        store: &ResidentStore,
        chat_id: &str,
        source_id: &str,
        due: Option<i64>,
        jitter_seconds: u64,
        enabled: bool,
        prompt: Option<&str>,
    ) {
        store
            .upsert_source(&ResidentSource {
                source_id: source_id.into(),
                chat_id: chat_id.into(),
                branch_id: RESIDENT_BRANCH_ID.into(),
                kind: ResidentSourceKind::Interval,
                enabled,
                config: json!({"intervalSeconds": 60, "jitterSeconds": jitter_seconds}),
                prompt: prompt.map(str::to_owned),
                next_due_at_epoch_ms: due,
                last_fired_at_epoch_ms: None,
                created_at_epoch_ms: 1,
            })
            .expect("source row");
    }

    fn evaluator() -> IntervalEvaluator {
        IntervalEvaluator::new()
    }

    /// One interval source with an explicit stored config.
    fn scheduled_source(
        store: &ResidentStore,
        chat_id: &str,
        source_id: &str,
        config: Value,
        due: Option<i64>,
        prompt: Option<&str>,
    ) {
        store
            .upsert_source(&ResidentSource {
                source_id: source_id.into(),
                chat_id: chat_id.into(),
                branch_id: RESIDENT_BRANCH_ID.into(),
                kind: ResidentSourceKind::Interval,
                enabled: true,
                config,
                prompt: prompt.map(str::to_owned),
                next_due_at_epoch_ms: due,
                last_fired_at_epoch_ms: None,
                created_at_epoch_ms: 1,
            })
            .expect("source row");
    }

    /// Today's local wall time, as the host clock reads it.
    ///
    /// The daily tests build their fixtures from local dates and assert on local
    /// dates and times, so they hold in every host timezone instead of only in
    /// the one the suite happens to run in.
    fn today_at(hour: u8, minute: u8) -> i64 {
        local_occurrence(
            local_datetime(aworkit_local_store::now_epoch_ms()).date(),
            hour,
            minute,
        )
        .expect("a local wall time today")
    }

    /// The local wall time `days` local days before today.
    fn days_ago_at(days: i64, hour: u8, minute: u8) -> i64 {
        let mut date = local_datetime(aworkit_local_store::now_epoch_ms()).date();
        for _ in 0..days {
            date = date.previous_day().expect("the previous local day");
        }
        local_occurrence(date, hour, minute).expect("a local wall time")
    }

    /// The local hour and minute of an instant.
    fn local_clock(epoch_ms: i64) -> (u8, u8) {
        let at = local_datetime(epoch_ms);
        (at.hour(), at.minute())
    }

    /// How many local calendar days separate two instants.
    fn local_day_offset(epoch_ms: i64, base_epoch_ms: i64) -> i32 {
        local_datetime(epoch_ms).date().to_julian_day()
            - local_datetime(base_epoch_ms).date().to_julian_day()
    }

    fn resident_source(store: &ResidentStore, chat_id: &str, source_id: &str) -> ResidentSource {
        store
            .list_sources(chat_id, RESIDENT_BRANCH_ID)
            .expect("sources")
            .into_iter()
            .find(|source| source.source_id == source_id)
            .expect("source")
    }

    #[test]
    fn a_long_absence_yields_one_catch_up_tick_at_the_original_phase() {
        let (_root, store) = store();
        resident(&store, "chat.interval");
        let due = 1_000_000;
        source(
            &store,
            "chat.interval",
            "source.interval",
            Some(due),
            0,
            true,
            None,
        );
        let now = due + 3 * 24 * 60 * 60 * 1_000;

        let ticks = evaluator()
            .evaluate(&store, now)
            .expect("interval evaluation");
        assert_eq!(ticks.len(), 1, "one tick regardless of the gap");
        let tick = &ticks[0];
        assert_eq!(tick.due_at_epoch_ms, due);
        assert_eq!(tick.missed_intervals, 4_321);
        assert!(tick.catch_up, "a long absence is a catch-up");
        assert!(tick.superseded_item_ids.is_empty());

        let queue = store
            .queue_snapshot("chat.interval", RESIDENT_BRANCH_ID)
            .expect("queue");
        assert_eq!(queue.pending_count, 1);
        let pending = &queue.pending[0];
        assert_eq!(pending.origin, QueueOrigin::Interval);
        assert_eq!(pending.source_id.as_deref(), Some("source.interval"));
        assert_eq!(pending.group_key.as_deref(), Some("tick:source.interval"));
        assert_eq!(pending.prompt_id, None, "a timer names no prompt");
        assert_eq!(pending.payload["kind"], "interval");
        assert_eq!(pending.payload["sourceId"], "source.interval");
        assert_eq!(pending.payload["dueAtEpochMs"], due);
        assert_eq!(pending.payload["firedAtEpochMs"], now);
        assert_eq!(pending.payload["catchUp"], true);
        assert_eq!(pending.payload["missedIntervals"], 4_321);
        assert_eq!(pending.created_at_epoch_ms, now);

        let armed = resident_source(&store, "chat.interval", "source.interval");
        let cursor = armed.next_due_at_epoch_ms.expect("an advanced cursor");
        assert_eq!(cursor, due + 4_321 * 60_000);
        assert_eq!((cursor - due) % 60_000, 0, "the phase is preserved");
        assert!(cursor > now);
        assert_eq!(armed.last_fired_at_epoch_ms, Some(now));

        // The same clock reading never admits a second tick.
        assert!(
            evaluator()
                .evaluate(&store, now)
                .expect("second evaluation")
                .is_empty()
        );
    }

    #[test]
    fn an_on_time_tick_is_not_a_catch_up() {
        let (_root, store) = store();
        resident(&store, "chat.on-time");
        let due = 61_000;
        source(
            &store,
            "chat.on-time",
            "source.on-time",
            Some(due),
            0,
            true,
            None,
        );

        let ticks = evaluator()
            .evaluate(&store, due + 1)
            .expect("interval evaluation");
        assert_eq!(ticks.len(), 1);
        assert_eq!(ticks[0].missed_intervals, 1);
        assert!(!ticks[0].catch_up);
        assert_eq!(
            resident_source(&store, "chat.on-time", "source.on-time").next_due_at_epoch_ms,
            Some(due + 60_000)
        );
    }

    #[test]
    fn a_source_without_a_cursor_is_armed_and_never_fires() {
        let (_root, store) = store();
        resident(&store, "chat.arm");
        source(&store, "chat.arm", "source.arm", None, 0, true, None);

        assert!(
            evaluator()
                .evaluate(&store, 5_000)
                .expect("interval evaluation")
                .is_empty(),
            "arming is not a run"
        );
        assert_eq!(
            store
                .queue_snapshot("chat.arm", RESIDENT_BRANCH_ID)
                .expect("queue")
                .pending_count,
            0
        );
        assert_eq!(
            resident_source(&store, "chat.arm", "source.arm").next_due_at_epoch_ms,
            Some(65_000)
        );
    }

    #[test]
    fn a_disabled_source_is_ignored() {
        let (_root, store) = store();
        resident(&store, "chat.disabled");
        source(
            &store,
            "chat.disabled",
            "source.disabled",
            Some(1_000),
            0,
            false,
            None,
        );

        assert!(
            evaluator()
                .evaluate(&store, 120_000)
                .expect("interval evaluation")
                .is_empty()
        );
        assert_eq!(
            resident_source(&store, "chat.disabled", "source.disabled").next_due_at_epoch_ms,
            Some(1_000),
            "an ignored source keeps its cursor"
        );
    }

    #[test]
    fn paused_and_completed_residents_are_never_evaluated() {
        let (_root, store) = store();
        resident(&store, "chat.paused");
        source(
            &store,
            "chat.paused",
            "source.paused",
            Some(1_000),
            0,
            true,
            None,
        );
        store
            .set_resident_state(
                "chat.paused",
                RESIDENT_BRANCH_ID,
                ResidentState::Paused,
                Some(aworkit_local_store::PauseReason::User),
                None,
                2_000,
            )
            .expect("pause");
        assert!(
            evaluator()
                .evaluate(&store, 120_000)
                .expect("paused evaluation")
                .is_empty()
        );
        assert_eq!(
            resident_source(&store, "chat.paused", "source.paused").next_due_at_epoch_ms,
            Some(1_000)
        );

        store
            .set_resident_state(
                "chat.paused",
                RESIDENT_BRANCH_ID,
                ResidentState::Completed,
                None,
                None,
                3_000,
            )
            .expect("complete");
        assert!(
            evaluator()
                .evaluate(&store, 240_000)
                .expect("completed evaluation")
                .is_empty()
        );
    }

    #[test]
    fn a_tick_admitted_during_a_running_pass_coalesces_into_one_pending_tick() {
        let (_root, store) = store();
        resident(&store, "chat.running");
        let due = 1_000;
        source(
            &store,
            "chat.running",
            "source.running",
            Some(due),
            0,
            true,
            None,
        );
        store
            .set_resident_state(
                "chat.running",
                RESIDENT_BRANCH_ID,
                ResidentState::Running,
                None,
                None,
                1,
            )
            .expect("running");

        let first = evaluator().evaluate(&store, due).expect("first tick");
        assert_eq!(first.len(), 1);
        assert!(first[0].superseded_item_ids.is_empty());
        let second = evaluator()
            .evaluate(&store, due + 60_000)
            .expect("second tick");
        assert_eq!(second.len(), 1, "a running pass still accepts one tick");
        assert_eq!(
            second[0].superseded_item_ids,
            vec![first[0].item_id.clone()],
            "the earlier pending tick is superseded, not stacked"
        );

        let queue = store
            .queue_snapshot("chat.running", RESIDENT_BRANCH_ID)
            .expect("queue");
        assert_eq!(queue.pending_count, 1);
        assert_eq!(queue.pending[0].item_id, second[0].item_id);
        assert_eq!(
            store
                .get_item(&first[0].item_id)
                .expect("first row")
                .expect("first row")
                .status,
            QueueStatus::Superseded
        );
    }

    #[test]
    fn a_full_queue_leaves_the_cursor_advanced_and_admits_nothing() {
        let (_root, store) = store();
        resident(&store, "chat.full");
        let due = 1_000;
        source(&store, "chat.full", "source.full", Some(due), 0, true, None);
        for index in 0..100 {
            store
                .admit(&NewQueueItem {
                    item_id: format!("queue.filler.{index}"),
                    chat_id: "chat.full".into(),
                    branch_id: RESIDENT_BRANCH_ID.into(),
                    source_id: None,
                    origin: QueueOrigin::Manual,
                    group_key: None,
                    prompt: format!("filler {index}"),
                    payload: json!({}),
                    prompt_id: None,
                    idempotency_key: None,
                    callback_url: None,
                    created_at_epoch_ms: 1,
                })
                .expect("filler admission");
        }

        assert!(
            evaluator()
                .evaluate(&store, due + 1)
                .expect("interval evaluation")
                .is_empty(),
            "a full queue refuses the tick"
        );
        let armed = resident_source(&store, "chat.full", "source.full");
        assert_eq!(
            armed.next_due_at_epoch_ms,
            Some(due + 60_000),
            "a refused tick is stale, so its cursor stays advanced"
        );
        assert_eq!(armed.last_fired_at_epoch_ms, None);
        let queue = store
            .queue_snapshot("chat.full", RESIDENT_BRANCH_ID)
            .expect("queue");
        assert_eq!(queue.pending_count, 100);
        assert!(
            queue
                .pending
                .iter()
                .all(|item| item.origin != QueueOrigin::Interval)
        );
    }

    #[test]
    fn resuming_re_arms_interval_sources_from_now() {
        let (_root, store) = store();
        resident(&store, "chat.resume");
        source(
            &store,
            "chat.resume",
            "source.resume",
            Some(1_000),
            0,
            true,
            None,
        );
        source(&store, "chat.resume", "source.other", None, 0, true, None);
        store
            .upsert_source(&ResidentSource {
                source_id: "source.watch".into(),
                chat_id: "chat.resume".into(),
                branch_id: RESIDENT_BRANCH_ID.into(),
                kind: ResidentSourceKind::Watch,
                enabled: true,
                config: json!({"root": "/tmp"}),
                prompt: None,
                next_due_at_epoch_ms: None,
                last_fired_at_epoch_ms: None,
                created_at_epoch_ms: 2,
            })
            .expect("watch source");

        rearm_interval_sources(&store, "chat.resume", 500_000).expect("re-arm");
        assert_eq!(
            resident_source(&store, "chat.resume", "source.resume").next_due_at_epoch_ms,
            Some(560_000)
        );
        assert_eq!(
            resident_source(&store, "chat.resume", "source.other").next_due_at_epoch_ms,
            Some(560_000)
        );
        assert_eq!(
            resident_source(&store, "chat.resume", "source.watch").next_due_at_epoch_ms,
            None,
            "only interval sources carry a cursor"
        );
    }

    #[test]
    fn the_startup_jitter_delays_only_the_first_evaluation() {
        let (_root, store) = store();
        resident(&store, "chat.jitter");
        let due = 1_000;
        source(
            &store,
            "chat.jitter",
            "source.jitter",
            Some(due),
            5,
            true,
            None,
        );

        // The supervisor that has only just started is still inside its
        // jitter window, whatever the Chat's derived delay is.
        let just_started = IntervalEvaluator::new();
        assert!(
            just_started
                .evaluate(&store, due)
                .expect("jittered evaluation")
                .is_empty()
        );
        assert_eq!(
            resident_source(&store, "chat.jitter", "source.jitter").next_due_at_epoch_ms,
            Some(due),
            "jitter never moves the cursor"
        );

        let started = IntervalEvaluator {
            started: Instant::now() - Duration::from_secs(10),
        };
        let ticks = started.evaluate(&store, due).expect("evaluation");
        assert_eq!(ticks.len(), 1);
        assert_eq!(
            resident_source(&store, "chat.jitter", "source.jitter").next_due_at_epoch_ms,
            Some(due + 60_000),
            "the delay does not shift the stored phase"
        );
    }

    #[test]
    fn the_startup_jitter_is_deterministic_and_bounded_by_the_source() {
        assert_eq!(
            chat_jitter_millis("chat.deterministic"),
            chat_jitter_millis("chat.deterministic")
        );
        assert!(chat_jitter_millis("chat.a") <= 5_000);
        assert_eq!(
            startup_delay("chat.a", &json!({"jitterSeconds": 0})),
            Duration::ZERO
        );
        assert!(startup_delay("chat.a", &json!({"jitterSeconds": 1})) <= Duration::from_secs(1));
        assert!(startup_delay("chat.a", &json!({"jitterSeconds": 30})) <= Duration::from_secs(5));
    }

    #[test]
    fn a_cursor_advances_by_whole_intervals_past_now() {
        let interval = 60_000;
        assert_eq!(advance_cursor(1_000, 999, interval), (1_000, 0));
        assert_eq!(advance_cursor(1_000, 1_000, interval), (61_000, 1));
        assert_eq!(advance_cursor(1_000, 60_999, interval), (61_000, 1));
        assert_eq!(advance_cursor(1_000, 61_000, interval), (121_000, 2));
        let (cursor, missed) = advance_cursor(0, 259_200_000, interval);
        assert_eq!(missed, 4_321);
        assert_eq!(cursor, 259_260_000);
        assert!(cursor > 259_200_000);
    }

    #[test]
    fn a_template_renders_source_and_time_and_keeps_unknown_placeholders() {
        let rendered = render_prompt(
            Some("Check {source} at {time}; {unknown} stays."),
            None,
            "Nightly triage",
            Some("2026-12-06T09:00:00+01:00"),
            None,
            String::new,
        );
        assert_eq!(
            rendered,
            "Check Nightly triage at 2026-12-06T09:00:00+01:00; {unknown} stays."
        );

        // A title that itself contains a placeholder is never expanded twice.
        assert_eq!(
            render_prompt(
                Some("{source}"),
                None,
                "Team {time}",
                Some("09:00"),
                None,
                String::new
            ),
            "Team {time}"
        );
    }

    /// The standing prompt is used when the timer has no template of its own,
    /// and a source template still overrides it.
    #[test]
    fn the_resident_prompt_is_used_unless_the_source_overrides_it() {
        let (_root, store) = store();
        resident(&store, "chat.standing");
        store
            .update_resident_settings(
                "chat.standing",
                RESIDENT_BRANCH_ID,
                None,
                10,
                Some("Standing check of {source} at {time}."),
                2,
            )
            .expect("standing prompt");
        source(
            &store,
            "chat.standing",
            "source.standing",
            Some(1_000),
            0,
            true,
            None,
        );

        let ticks = evaluator().evaluate(&store, 1_000).expect("evaluation");
        assert_eq!(ticks.len(), 1);
        let prompt = store
            .queue_snapshot("chat.standing", RESIDENT_BRANCH_ID)
            .expect("queue")
            .pending[0]
            .prompt
            .clone();
        assert!(
            prompt.starts_with("Standing check of Nightly triage at "),
            "{prompt}"
        );
        assert!(!prompt.contains("{time}"), "{prompt}");

        // A source template still wins over the standing prompt.
        source(
            &store,
            "chat.standing",
            "source.standing",
            Some(61_000),
            0,
            true,
            Some("Source check of {source}."),
        );
        evaluator().evaluate(&store, 61_000).expect("evaluation");
        let prompt = store
            .queue_snapshot("chat.standing", RESIDENT_BRANCH_ID)
            .expect("queue")
            .pending[0]
            .prompt
            .clone();
        assert_eq!(prompt, "Source check of Nightly triage.");
    }

    #[test]
    fn a_rendered_prompt_is_bounded_to_eight_kibibytes() {
        let template = "€".repeat(4_000);
        let rendered = render_prompt(
            Some(&template),
            None,
            "Nightly triage",
            None,
            None,
            String::new,
        );
        assert!(rendered.len() <= 8 * 1024, "{}", rendered.len());
        assert_eq!(rendered.len(), 8_190, "truncated on a character boundary");
        assert!(rendered.is_char_boundary(rendered.len()));
    }

    #[test]
    fn an_admitted_tick_carries_the_accepted_trigger_fact() {
        let (_root, store) = store();
        resident(&store, "chat.fact");
        source(
            &store,
            "chat.fact",
            "source.fact",
            Some(1_000),
            0,
            true,
            None,
        );
        let ticks = evaluator().evaluate(&store, 1_000).expect("evaluation");

        let (kind, payload) = ticks[0].fact();
        assert_eq!(kind, "chat.resident-trigger-accepted");
        assert_eq!(payload["residentId"], "chat.fact");
        assert_eq!(payload["itemId"], ticks[0].item_id);
        assert_eq!(payload["origin"], "interval");
        assert_eq!(payload["groupKey"], "tick:source.fact");
        assert_eq!(payload["missedIntervals"], 1);
        assert_eq!(
            ticks[0].command_id(),
            format!("resident.tick.{}", ticks[0].item_id)
        );
    }

    #[test]
    fn every_schedule_units_keep_a_fixed_rate_phase() {
        for (unit, value, period_millis) in [
            ("seconds", 30_u64, 30_000_i64),
            ("minutes", 15, 900_000),
            ("hours", 6, 21_600_000),
            ("days", 1, 86_400_000),
        ] {
            let (_root, store) = store();
            let chat_id = format!("chat.every.{unit}");
            let source_id = format!("source.every.{unit}");
            resident(&store, &chat_id);
            scheduled_source(
                &store,
                &chat_id,
                &source_id,
                json!({
                    "schedule": { "kind": "every", "value": value, "unit": unit },
                    "jitterSeconds": 0
                }),
                Some(1_000),
                None,
            );

            let ticks = evaluator().evaluate(&store, 1_000).expect("evaluation");
            assert_eq!(ticks.len(), 1, "{unit}");
            assert_eq!(ticks[0].missed_intervals, 1, "{unit}");
            assert!(!ticks[0].catch_up, "{unit}");
            assert_eq!(
                resident_source(&store, &chat_id, &source_id).next_due_at_epoch_ms,
                Some(1_000 + period_millis),
                "{value} {unit} advances by one whole period"
            );
        }
    }

    #[test]
    fn a_legacy_interval_config_still_fires_and_normalizes_to_a_schedule() {
        let (_root, store) = store();
        resident(&store, "chat.legacy");
        // The stored row keeps the legacy shape: only new writes are rewritten.
        source(
            &store,
            "chat.legacy",
            "source.legacy",
            Some(1_000),
            0,
            true,
            None,
        );
        let ticks = evaluator().evaluate(&store, 61_000).expect("evaluation");
        assert_eq!(ticks.len(), 1);
        assert_eq!(ticks[0].missed_intervals, 2);
        assert!(ticks[0].catch_up);
        assert_eq!(
            resident_source(&store, "chat.legacy", "source.legacy").next_due_at_epoch_ms,
            Some(121_000)
        );

        // A new write states the schedule instead of the legacy seconds.
        assert_eq!(
            normalize_config(json!({"intervalSeconds": 900, "jitterSeconds": 5})),
            json!({
                "schedule": { "kind": "every", "value": 15, "unit": "minutes" },
                "jitterSeconds": 5
            })
        );
        // An unreadable config is passed through untouched, so the store's
        // refusal keeps naming the field the caller wrote.
        assert_eq!(
            normalize_config(json!({"intervalSeconds": 5})),
            json!({"intervalSeconds": 5})
        );
        assert!(schedule_of(&json!({"schedule": {"kind": "daily", "at": "5:30"}})).is_none());
    }

    #[test]
    fn a_daily_source_arms_at_its_next_local_occurrence() {
        let (_root, store) = store();
        resident(&store, "chat.daily.arm");
        scheduled_source(
            &store,
            "chat.daily.arm",
            "source.daily",
            json!({"schedule": {"kind": "daily", "at": "06:15"}}),
            None,
            None,
        );
        // Noon is after 06:15, so arming points at tomorrow's occurrence.
        let now = today_at(12, 0);
        assert!(
            evaluator()
                .evaluate(&store, now)
                .expect("evaluation")
                .is_empty(),
            "arming is never a run"
        );
        let cursor = resident_source(&store, "chat.daily.arm", "source.daily")
            .next_due_at_epoch_ms
            .expect("an armed cursor");
        assert!(cursor > now);
        assert_eq!(local_clock(cursor), (6, 15));
        assert_eq!(local_day_offset(cursor, now), 1);
    }

    #[test]
    fn a_daily_boundary_is_today_before_its_time_and_tomorrow_after_it() {
        let now = today_at(12, 0);
        let before = next_daily_occurrence(now, 18, 0).expect("today's boundary");
        assert_eq!(local_clock(before), (18, 0));
        assert_eq!(local_day_offset(before, now), 0, "still today");

        let after = next_daily_occurrence(now, 9, 0).expect("tomorrow's boundary");
        assert_eq!(local_clock(after), (9, 0));
        assert_eq!(local_day_offset(after, now), 1, "tomorrow");

        // "Strictly after" is literal: the boundary itself is not repeated.
        let exact = next_daily_occurrence(now, 12, 0).expect("the next noon");
        assert!(exact > now);
        assert_eq!(local_day_offset(exact, now), 1);
    }

    #[test]
    fn a_multi_day_daily_absence_is_one_catch_up_with_its_missed_count() {
        let (_root, store) = store();
        resident(&store, "chat.daily.gap");
        let due = days_ago_at(3, 9, 0);
        scheduled_source(
            &store,
            "chat.daily.gap",
            "source.daily",
            json!({"schedule": {"kind": "daily", "at": "09:00"}, "jitterSeconds": 0}),
            Some(due),
            None,
        );
        let now = today_at(12, 0);

        let ticks = evaluator().evaluate(&store, now).expect("evaluation");
        assert_eq!(ticks.len(), 1, "one catch-up pass regardless of the gap");
        assert_eq!(ticks[0].due_at_epoch_ms, due);
        assert_eq!(
            ticks[0].missed_intervals, 4,
            "three days ago, two days ago, yesterday and today"
        );
        assert!(ticks[0].catch_up);

        let active = resident_source(&store, "chat.daily.gap", "source.daily");
        let cursor = active.next_due_at_epoch_ms.expect("an advanced cursor");
        assert_eq!(local_clock(cursor), (9, 0), "the wall time is preserved");
        assert_eq!(local_day_offset(cursor, now), 1, "tomorrow at 09:00");
        assert_eq!(active.last_fired_at_epoch_ms, Some(now));
        assert_eq!(
            store
                .queue_snapshot("chat.daily.gap", RESIDENT_BRANCH_ID)
                .expect("queue")
                .pending_count,
            1
        );

        // The same clock reading never admits a second daily tick.
        assert!(
            evaluator()
                .evaluate(&store, now)
                .expect("second evaluation")
                .is_empty()
        );
    }

    #[test]
    fn a_daily_phase_survives_a_pass_that_ends_hours_after_its_boundary() {
        // The cursor moves from the boundary, never from the completion time.
        let due = today_at(9, 0);
        let later = due + 5 * 60 * 60 * 1_000;
        let (next, missed) = advance(IntervalSchedule::Daily { hour: 9, minute: 0 }, due, later);
        assert_eq!(missed, 1);
        assert_eq!(local_clock(next), (9, 0));
        assert_eq!(local_day_offset(next, due), 1);
        assert!(next > later, "the cursor is strictly in the future");

        // A pass that runs across a whole day admits one tick per boundary.
        let (next, missed) = advance(
            IntervalSchedule::Daily { hour: 9, minute: 0 },
            due,
            due + 2 * 86_400_000,
        );
        assert_eq!(missed, 3);
        assert_eq!(local_clock(next), (9, 0));
        assert_eq!(local_day_offset(next, due), 3);
    }

    #[test]
    fn resuming_re_arms_a_daily_source_to_its_next_occurrence() {
        let (_root, store) = store();
        resident(&store, "chat.daily.resume");
        scheduled_source(
            &store,
            "chat.daily.resume",
            "source.daily",
            json!({"schedule": {"kind": "daily", "at": "09:00"}}),
            Some(days_ago_at(5, 9, 0)),
            None,
        );
        let now = today_at(12, 0);
        rearm_interval_sources(&store, "chat.daily.resume", now).expect("re-arm");

        let cursor = resident_source(&store, "chat.daily.resume", "source.daily")
            .next_due_at_epoch_ms
            .expect("an armed cursor");
        assert!(cursor > now, "a resume never produces a catch-up burst");
        assert_eq!(local_clock(cursor), (9, 0));
        assert_eq!(local_day_offset(cursor, now), 1);
        assert!(
            evaluator()
                .evaluate(&store, now)
                .expect("evaluation")
                .is_empty(),
            "nothing is owed right after a re-arm"
        );
    }

    #[test]
    fn a_new_source_is_armed_with_its_next_boundary_and_not_fired() {
        let now = today_at(12, 0);
        let every = next_due_at(
            ResidentSourceKind::Interval,
            &json!({"schedule": {"kind": "every", "value": 2, "unit": "hours"}}),
            now,
        );
        assert_eq!(every, Some(now + 2 * 60 * 60 * 1_000));

        let daily = next_due_at(
            ResidentSourceKind::Interval,
            &json!({"schedule": {"kind": "daily", "at": "09:00"}}),
            now,
        )
        .expect("an armed cursor");
        assert_eq!(local_clock(daily), (9, 0));
        assert_eq!(local_day_offset(daily, now), 1);

        assert_eq!(
            next_due_at(ResidentSourceKind::Watch, &json!({"root": "/tmp"}), now),
            None,
            "only an interval source carries a cursor"
        );
    }
}
