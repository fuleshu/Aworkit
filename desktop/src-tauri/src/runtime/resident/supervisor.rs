//! The Resident supervisor: startup recovery and the dispatch pump.
//!
//! This is the only place a Resident pass is dispatched. One background thread
//! ticks at most every 250 ms; each tick claims the oldest pending prompt of an
//! idle Resident and spawns exactly one pass thread for it. Different Residents
//! may run concurrently, one pass per Resident.
//!
//! The pump never holds the runtime lock across a pass: the pass thread takes it
//! only to read the head/conversation before dispatch and to settle afterwards,
//! while [`super::super::concurrency::dispatch_chat_command`] owns execution.

use std::{
    collections::BTreeSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
    thread,
    time::Duration,
};

use aworkit_local_store::{PauseReason, ResidentState, now_epoch_ms};
use serde_json::json;

use super::super::digest::digest_bytes;
use super::super::history::now_label;
use super::super::service::DesktopRuntime;
use super::sources::{AdmittedTick, IntervalEvaluator};
use super::types::RESIDENT_BRANCH_ID;
use super::{budget, pass};

/// The shortest interval between two dispatch ticks.
const TICK_INTERVAL: Duration = Duration::from_millis(250);

/// Owns the dispatch thread and the set of Residents with a pass in flight.
pub struct ResidentSupervisor {
    runtime: Arc<Mutex<DesktopRuntime>>,
    in_flight: Arc<Mutex<BTreeSet<String>>>,
    interval: IntervalEvaluator,
    /// Telegram pollers follow settings on a slower cadence than the pass pump:
    /// starting or stopping one within two seconds is fast enough, and the tick
    /// then stays cheap when Telegram is not used at all.
    telegram_tick: AtomicU8,
}

impl ResidentSupervisor {
    pub(crate) fn new(runtime: Arc<Mutex<DesktopRuntime>>) -> Self {
        Self {
            runtime,
            in_flight: Arc::new(Mutex::new(BTreeSet::new())),
            interval: IntervalEvaluator::new(),
            telegram_tick: AtomicU8::new(0),
        }
    }

    /// Starts the single supervisor thread.
    ///
    /// Startup recovery runs before the first tick, so crash residue is turned
    /// into a pause before any queued prompt could be dispatched.
    pub fn start(runtime: Arc<Mutex<DesktopRuntime>>) -> Arc<Self> {
        let supervisor = Arc::new(Self::new(runtime));
        let pump = Arc::clone(&supervisor);
        thread::Builder::new()
            .name("aworkit-resident-supervisor".into())
            .spawn(move || {
                if let Err(error) = pump.startup_recovery() {
                    eprintln!("aworkit: Resident startup recovery failed: {error}");
                }
                loop {
                    if let Err(error) = pump.tick() {
                        eprintln!("aworkit: Resident dispatch tick failed: {error}");
                    }
                    thread::sleep(TICK_INTERVAL);
                }
            })
            .expect("the Resident supervisor thread must start");
        supervisor
    }

    /// Pauses every Resident whose row or queue item was left `running`.
    ///
    /// The store resolves the residue; this appends the audit fact for each
    /// Resident it paused. Nothing is replayed: the interrupted item stays
    /// `failed`, and only a later trigger can start a new pass.
    pub(crate) fn startup_recovery(&self) -> Result<(), String> {
        let reloaded = {
            let core = self
                .runtime
                .lock()
                .map_err(|_| "desktop runtime lock unavailable".to_owned())?;
            let mut paused = Vec::new();
            for record in core
                .residents
                .list_residents()
                .map_err(|error| error.to_string())?
            {
                let recovery = core
                    .residents
                    .recover_interrupted(&record.chat_id, RESIDENT_BRANCH_ID, now_epoch_ms())
                    .map_err(|error| error.to_string())?;
                if !recovery.resident_paused {
                    continue;
                }
                let record = core
                    .residents
                    .load_resident(&record.chat_id, RESIDENT_BRANCH_ID)
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| format!("Resident '{}' disappeared", record.chat_id))?;
                paused.push((record, recovery.failed_item_ids));
            }
            paused
        };
        for (record, failed_items) in reloaded {
            let at = now_epoch_ms();
            let command_id = recovery_command_id(&record.chat_id, &failed_items, at);
            let detail = record
                .pause_detail
                .clone()
                .unwrap_or_else(|| "the application stopped in the middle of a pass".into());
            pass::append_facts(
                &self.runtime,
                &record.chat_id,
                &command_id,
                vec![(
                    "chat.resident-state-changed",
                    json!({
                        "residentId": record.chat_id,
                        "state": "paused",
                        "reason": "interrupted",
                        "detail": detail,
                        "cause": "startup_recovery",
                        "failedItemIds": failed_items,
                        "passCancelled": false,
                        "createdAt": now_label(),
                    }),
                )],
            )?;
        }
        Ok(())
    }

    /// One dispatch tick: reconcile watchers, timers and the API listener, claim
    /// for every idle Resident, then spawn its pass.
    ///
    /// Watch sources are reconciled first: starting or stopping a watcher and
    /// admitting a settled burst happen on this thread, so a burst that settles
    /// while the Resident is idle is claimed in the same tick. Interval sources
    /// follow, so a due tick becomes a pending item in this same tick and is
    /// claimed below: that is why neither trigger kind needs a thread of its
    /// own. The API listener is reconciled last before the claim: its accept
    /// thread admits prompts on its own, and the callback scan of settled rows
    /// belongs to the same tick. Claiming commutes the queue row and the
    /// Resident row in one transaction, so a claimed prompt is already durable
    /// before its thread exists.
    pub(crate) fn tick(&self) -> Result<(), String> {
        // A failed evaluation must never stop the dispatch of work that is
        // already queued, so it is reported and the tick continues.
        if let Err(error) = self.reconcile_watches() {
            eprintln!("aworkit: Resident watch reconciliation failed: {error}");
        }
        if let Err(error) = self.evaluate_intervals() {
            eprintln!("aworkit: Resident interval evaluation failed: {error}");
        }
        self.reconcile_api();
        // Telegram pollers follow the same rule as the watchers and the HTTP
        // listener: settings decide the set, and this tick is the only place
        // that starts or stops one. Reconciling every eighth tick keeps a bot
        // change responsive without locking the runtime four times a second.
        if self.telegram_tick.fetch_add(1, Ordering::Relaxed) % 8 == 0 {
            super::super::telegram::reconcile(&self.runtime);
        }
        // Accounting and the ceiling run before any claim: a pass that would
        // cross the daily budget is never dispatched, and a pass that finished
        // since the last tick is priced first.
        if let Err(error) = self.settle_budgets() {
            eprintln!("aworkit: Resident budget settlement failed: {error}");
        }
        let claims = {
            let core = self
                .runtime
                .lock()
                .map_err(|_| "desktop runtime lock unavailable".to_owned())?;
            let mut claims = Vec::new();
            for record in core
                .residents
                .list_residents()
                .map_err(|error| error.to_string())?
            {
                if record.state != ResidentState::Idle {
                    continue;
                }
                if self
                    .in_flight
                    .lock()
                    .map_err(|_| "Resident in-flight set unavailable".to_owned())?
                    .contains(&record.chat_id)
                {
                    continue;
                }
                let Some(item) = core
                    .residents
                    .claim_next(&record.chat_id, RESIDENT_BRANCH_ID, now_epoch_ms())
                    .map_err(|error| error.to_string())?
                else {
                    continue;
                };
                claims.push((record, item));
            }
            claims
        };
        for (record, item) in claims {
            self.spawn_pass(record, item);
        }
        Ok(())
    }

    /// Accrues each Resident's committed usage and applies the daily ceiling.
    ///
    /// Every Resident is settled — not only an idle one — because a pass that is
    /// in flight has already spent money and the warning belongs to the day, not
    /// to the queue. A ceiling pause is durable before this returns, so the claim
    /// below cannot dispatch against it; the audit facts are appended after the
    /// runtime lock is released.
    fn settle_budgets(&self) -> Result<(), String> {
        let at = now_epoch_ms();
        // One host-local day per tick: every Resident is priced into the same
        // day the ceiling applies to.
        let day = super::commands::local_day();
        let mut appends = Vec::new();
        {
            let mut core = self
                .runtime
                .lock()
                .map_err(|_| "desktop runtime lock unavailable".to_owned())?;
            let prices = budget::PriceTable::from_settings(core.documents.settings());
            for record in core
                .residents
                .list_residents()
                .map_err(|error| error.to_string())?
            {
                if record.state == ResidentState::Completed
                    || record.state == ResidentState::Superseded
                {
                    continue;
                }
                let facts =
                    match budget::settle_and_enforce(&core.residents, &record, &prices, &day, at) {
                        Ok(facts) => facts,
                        Err(error) => {
                            // One Resident's accounting failure must not block
                            // the dispatch of another, and it must not be silent.
                            eprintln!(
                                "aworkit: Resident '{}' budget settlement failed: {error}",
                                record.chat_id
                            );
                            continue;
                        }
                    };
                if !facts.is_empty() {
                    // A ceiling that stops the Resident is exactly the kind of
                    // unattended stop the user must hear about.
                    if let Ok(Some(after)) = core
                        .residents
                        .load_resident(&record.chat_id, RESIDENT_BRANCH_ID)
                        && after.state == ResidentState::Paused
                        && record.state != ResidentState::Paused
                        && after.pause_reason == Some(PauseReason::Budget)
                    {
                        let detail = after.pause_detail.clone().unwrap_or_default();
                        if let Err(error) = super::super::telegram::deliver_pause_alert(
                            &mut core,
                            &after,
                            "daily budget reached",
                            &detail,
                        ) {
                            eprintln!(
                                "aworkit: could not queue the Telegram budget notice: {error}"
                            );
                        }
                    }
                    appends.push((record.chat_id.clone(), facts));
                }
            }
        }
        for (chat_id, facts) in appends {
            budget::append(&self.runtime, &chat_id, facts, at);
        }
        Ok(())
    }

    /// Reconciles the filesystem watchers for one tick and admits their
    /// settled bursts.
    ///
    /// The rules own no thread of their own: a watcher only copies events into
    /// its aggregation channel, and this call decides when a burst is quiet,
    /// which watchers should still exist, and what a failure means.
    fn reconcile_watches(&self) -> Result<(), String> {
        super::sources::reconcile_watches(&self.runtime, now_epoch_ms())
    }

    /// Reconciles the local HTTP listener and delivers settled-prompt callbacks.
    ///
    /// The same tick that decides whether the socket should exist also scans the
    /// settled queue rows, so a prompt admitted a moment ago is picked up by the
    /// claim below and its callback is posted within one tick. The call reports
    /// its own failures: a broken listener never stops dispatch.
    fn reconcile_api(&self) {
        super::sources::reconcile_http(&self.runtime);
    }

    /// Evaluates every interval cursor once and records the accepted ticks.
    ///
    /// The store handle is cloned under a short lock and then used without it,
    /// so rendering a prompt or waiting on the store never blocks navigation or
    /// another Chat's command. The audit append takes the lock again on its own.
    fn evaluate_intervals(&self) -> Result<(), String> {
        let store = {
            let core = self
                .runtime
                .lock()
                .map_err(|_| "desktop runtime lock unavailable".to_owned())?;
            core.residents.clone()
        };
        for tick in self.interval.evaluate(&store, now_epoch_ms())? {
            self.record_accepted_tick(&tick);
        }
        Ok(())
    }

    /// Appends the audit fact of one accepted tick.
    ///
    /// The queue row is already durable, so a lost append is reported and never
    /// stops the pass the tick announced.
    fn record_accepted_tick(&self, tick: &AdmittedTick) {
        if let Err(error) = pass::append_facts(
            &self.runtime,
            &tick.chat_id,
            &tick.command_id(),
            vec![tick.fact()],
        ) {
            eprintln!("aworkit: could not record an accepted interval trigger: {error}");
        }
    }

    /// Records the pass boundary, then runs it on its own thread.
    fn spawn_pass(
        &self,
        record: aworkit_local_store::ResidentRecord,
        item: aworkit_local_store::QueueItem,
    ) {
        self.in_flight
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(record.chat_id.clone());
        let command_id = format!("resident.start.{}", item.item_id);
        if let Err(error) = pass::append_facts(
            &self.runtime,
            &record.chat_id,
            &command_id,
            vec![(
                "chat.resident-pass-started",
                json!({
                    "residentId": record.chat_id,
                    "itemId": item.item_id,
                    "origin": origin_name(&item),
                    "sourceId": item.source_id,
                    "promptPreview": preview(&item.prompt),
                    "startedAt": now_label(),
                }),
            )],
        ) {
            // The queue row is the operational truth; a lost audit append must
            // not stop the pass the user is waiting for.
            eprintln!("aworkit: could not record Resident pass start: {error}");
        }
        let runtime = Arc::clone(&self.runtime);
        let in_flight = Arc::clone(&self.in_flight);
        let pass_chat_id = record.chat_id.clone();
        let tracked_chat_id = record.chat_id.clone();
        let pass_record = record.clone();
        let pass_item = item.clone();
        let spawned = thread::Builder::new()
            .name(format!("aworkit-resident-pass-{}", item.item_id))
            .spawn(move || {
                pass::run(runtime, record, item);
                in_flight
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .remove(&pass_chat_id);
            });
        if let Err(error) = spawned {
            // The item is already claimed. Without a settlement it would stay
            // `running` and strand the Resident until the next application
            // start, so fail it now and pause on the OS refusal.
            eprintln!("aworkit: could not start Resident pass thread: {error}");
            pass::settle_spawn_failure(&self.runtime, &pass_record, &pass_item, &error.to_string());
            self.in_flight
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .remove(&tracked_chat_id);
        }
    }
}

/// A unique command identity for one recovery fact of one Resident.
///
/// The deduplication ledger is global, so a constant per Chat would silently
/// drop the audit fact of a later interruption. The failed items and the
/// recovery time make each recovery its own fact; a retry of the same recovery
/// inside the same millisecond keeps the same identity, which is harmless
/// because it also carries the same content.
fn recovery_command_id(chat_id: &str, failed_item_ids: &[String], at_epoch_ms: i64) -> String {
    let digest = digest_bytes(
        format!(
            "aworkit-resident-recovery-v2:{chat_id}:{at_epoch_ms}:{}",
            failed_item_ids.join(",")
        )
        .as_bytes(),
    );
    format!("resident.recovery.{}", &digest[..40])
}

fn origin_name(item: &aworkit_local_store::QueueItem) -> &'static str {
    match item.origin {
        aworkit_local_store::QueueOrigin::Interval => "interval",
        aworkit_local_store::QueueOrigin::Watch => "watch",
        aworkit_local_store::QueueOrigin::Api => "api",
        aworkit_local_store::QueueOrigin::Manual => "manual",
        aworkit_local_store::QueueOrigin::Telegram => "telegram",
    }
}

fn preview(prompt: &str) -> String {
    let normalized = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.chars().count() <= 160 {
        return normalized;
    }
    let mut preview = normalized.chars().take(160).collect::<String>();
    preview.push('…');
    preview
}
