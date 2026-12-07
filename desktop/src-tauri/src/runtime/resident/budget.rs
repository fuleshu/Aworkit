//! Resident daily budget: pricing, accrual from committed evidence, and the
//! dispatch gate.
//!
//! The accounting is a cursor over the canonical stream, not a counter in
//! memory. Every supervisor tick, before it dispatches anything, each Resident
//! prices the model calls committed since its `usage_cursor_sequence`, adds the
//! money to today's `resident_usage` row, and advances the cursor in the same
//! transaction. A restart, a crash, or two callers racing therefore can never
//! price one model call twice, and a manual composer pass is counted exactly
//! like a queued pass because both are ordinary evidence in the same stream.
//!
//! Pricing never guesses:
//! - A model prices only when Settings carries both `inputUsdPerMillion` and
//!   `outputUsdPerMillion` for it. A model with only one of the pair, an unknown
//!   id, or no id at all contributes nothing and marks the day `unpriced`.
//! - Cache tokens count at the input rate. Providers report `inputTokens` as the
//!   whole prompt, cached and uncached together, and v1 Settings has no separate
//!   cached-token price; inventing a discount would understate the ceiling.
//!
//! A ceiling pauses dispatch. It never cancels or rewrites a pass: an in-flight
//! pass always finishes and is accounted on a later tick.

use aworkit_local_store::{
    PauseReason, ResidentRecord, ResidentState, ResidentStore, UsageAccrualRequest,
};
use serde_json::{Value, json};

use super::super::history::now_label;
use super::super::settings_v2::SettingsConfigurationV2;
use super::commands::{format_usd, local_day};
use super::pass;
use super::types::RESIDENT_BRANCH_ID;

/// How many bounded scans one tick performs before it prices what it read.
///
/// A tick normally reads zero or a handful of events. The bound only matters for
/// a backlog left by a long absence or a schema upgrade, which then drains over
/// consecutive ticks instead of reading unbounded history at once.
const MAX_SCANS_PER_TICK: usize = 8;

/// One bounded scan of usage evidence.
const SCAN_LIMIT: u32 = 500;

/// Threshold of the ceiling at which the one-per-day warning is appended.
const WARNING_PERCENT: i64 = 80;

/// One model's complete price pair, in US dollars per million tokens.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ModelPrice {
    pub(super) input_usd_per_million: f64,
    pub(super) output_usd_per_million: f64,
}

/// The prices Settings declares, resolved per model id.
pub(super) struct PriceTable {
    prices: Vec<(String, ModelPrice)>,
}

impl PriceTable {
    /// Reads every complete price pair from Settings.
    pub(super) fn from_settings(settings: &SettingsConfigurationV2) -> Self {
        let mut prices = Vec::new();
        for provider in &settings.providers {
            for model in &provider.models {
                let (Some(input), Some(output)) =
                    (model.input_usd_per_million, model.output_usd_per_million)
                else {
                    continue;
                };
                if !input.is_finite() || !output.is_finite() || input < 0.0 || output < 0.0 {
                    continue;
                }
                prices.push((
                    model.id.clone(),
                    ModelPrice {
                        input_usd_per_million: input,
                        output_usd_per_million: output,
                    },
                ));
            }
        }
        Self { prices }
    }

    /// The complete price pair for one model id, or `None` when Settings has no
    /// price or only half of one.
    pub(super) fn price(&self, model_id: Option<&str>) -> Option<ModelPrice> {
        let model_id = model_id?;
        self.prices
            .iter()
            .find(|(id, _)| id == model_id)
            .map(|(_, price)| *price)
    }
}

/// Micro-dollars for one model call.
///
/// A price is dollars per million tokens and a micro-dollar is a millionth of a
/// dollar, so tokens × price-per-million is already micro-dollars.
pub(super) fn model_micros(price: ModelPrice, input_tokens: u64, output_tokens: u64) -> i64 {
    let micros = input_tokens as f64 * price.input_usd_per_million
        + output_tokens as f64 * price.output_usd_per_million;
    if !micros.is_finite() || micros <= 0.0 {
        return 0;
    }
    micros.round().min(i64::MAX as f64) as i64
}

/// What one accrual pass read and added.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Accrued {
    /// Money added to today's row by this call.
    pub(super) model_micros: i64,
    /// Passes counted in the same window.
    pub(super) passes: u32,
    /// True when the scanned window named a model Settings cannot price.
    pub(super) unpriced: bool,
}

/// Prices and accrues every committed model call after the Resident's cursor.
///
/// Reads the canonical stream (never an in-memory counter) and writes the day's
/// money plus the new cursor in one transaction. A concurrent caller that
/// already advanced the cursor makes the write a no-op, so nothing is counted
/// twice.
pub(super) fn accrue(
    store: &ResidentStore,
    record: &ResidentRecord,
    prices: &PriceTable,
    day: &str,
    at_epoch_ms: i64,
) -> Result<Accrued, String> {
    let mut cursor = record.usage_cursor_sequence;
    let mut day_micros = 0i64;
    let mut passes = 0u32;
    let mut unpriced = false;
    for _ in 0..MAX_SCANS_PER_TICK {
        let scan = store
            .scan_usage_events(&record.chat_id, RESIDENT_BRANCH_ID, cursor, SCAN_LIMIT)
            .map_err(|error| error.to_string())?;
        if scan.usage.is_empty() && scan.pass_starts == 0 {
            break;
        }
        for usage in &scan.usage {
            match prices.price(usage.model_id.as_deref()) {
                Some(price) => {
                    day_micros = day_micros.saturating_add(model_micros(
                        price,
                        usage.input_tokens,
                        usage.output_tokens,
                    ));
                }
                // A model without a complete price pair still counts as a pass
                // and an unpriced call; it simply contributes no money.
                None => unpriced = true,
            }
        }
        passes = passes.saturating_add(scan.pass_starts);
        cursor = scan.scanned_through;
    }
    if cursor == record.usage_cursor_sequence && day_micros == 0 && passes == 0 && !unpriced {
        return Ok(Accrued::default());
    }
    let request = UsageAccrualRequest {
        chat_id: record.chat_id.clone(),
        branch_id: RESIDENT_BRANCH_ID.into(),
        local_day: day.into(),
        expected_cursor_sequence: record.usage_cursor_sequence,
        scanned_through: cursor,
        model_micros: day_micros,
        tool_micros: 0,
        passes,
        unpriced,
        at_epoch_ms,
    };
    if store
        .accrue_scanned_usage(&request)
        .map_err(|error| error.to_string())?
        .is_none()
    {
        // Another caller accounted this window first; its totals are the truth.
        return Ok(Accrued::default());
    }
    Ok(Accrued {
        model_micros: day_micros,
        passes,
        unpriced,
    })
}

/// Accrues one Resident with the current Settings prices.
///
/// Used by the supervisor tick and by a Resume that arrives before the first
/// tick, so both read the same real total.
pub(super) fn accrue_with_settings(
    core: &super::super::service::DesktopRuntime,
    record: &ResidentRecord,
) -> Result<Accrued, String> {
    let prices = PriceTable::from_settings(core.documents.settings());
    accrue(
        &core.residents,
        record,
        &prices,
        &local_day(),
        aworkit_local_store::now_epoch_ms(),
    )
}

/// Today's spent total for one Resident, including tool cost.
pub(super) fn spent_micros(store: &ResidentStore, chat_id: &str, day: &str) -> Result<i64, String> {
    Ok(store
        .usage_for_day(chat_id, RESIDENT_BRANCH_ID, day)
        .map_err(|error| error.to_string())?
        .map(|usage| usage.model_micros.saturating_add(usage.tool_micros))
        .unwrap_or(0))
}

/// The budget decision for one Resident in one tick.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum BudgetVerdict {
    /// Nothing to say: no budget, or spending is below the warning threshold.
    Clear,
    /// At or above 80% and below the ceiling: warn once for this local day.
    Warn {
        spent_micros: i64,
        budget_micros: i64,
    },
    /// At or above the ceiling: pause dispatch and leave the queue intact.
    Exceeded {
        spent_micros: i64,
        budget_micros: i64,
    },
}

/// Decides the budget outcome for one Resident.
///
/// A completed Resident is terminal and never re-decided; a paused one keeps the
/// reason it already has, so a user pause is never rewritten into a budget pause.
pub(super) fn verdict(record: &ResidentRecord, spent_micros: i64, day: &str) -> BudgetVerdict {
    let Some(budget) = record.daily_budget_micros else {
        return BudgetVerdict::Clear;
    };
    if !matches!(record.state, ResidentState::Idle | ResidentState::Running) {
        return BudgetVerdict::Clear;
    }
    if spent_micros >= budget {
        return BudgetVerdict::Exceeded {
            spent_micros,
            budget_micros: budget,
        };
    }
    // Integer arithmetic keeps the threshold exact: 80% of the ceiling is
    // reached without a floating-point comparison at the boundary.
    let warning_threshold = budget.saturating_mul(WARNING_PERCENT) / 100;
    if spent_micros >= warning_threshold && record.budget_warning_day.as_deref() != Some(day) {
        return BudgetVerdict::Warn {
            spent_micros,
            budget_micros: budget,
        };
    }
    BudgetVerdict::Clear
}

/// The human-readable pause detail recorded with a budget pause.
pub(super) fn exceeded_detail(spent_micros: i64, budget_micros: i64) -> String {
    format!(
        "today's cost {} reached the daily ceiling {}; dispatch is paused until the local day rolls over or the budget is raised",
        format_usd(spent_micros),
        format_usd(budget_micros)
    )
}

/// The audit fact of one budget pause.
fn state_changed_fact(
    record: &ResidentRecord,
    spent_micros: i64,
    budget_micros: i64,
    queue_depth: u32,
) -> (&'static str, Value) {
    (
        "chat.resident-state-changed",
        json!({
            "residentId": record.chat_id,
            "state": "paused",
            "reason": "budget",
            "detail": exceeded_detail(spent_micros, budget_micros),
            "cause": "budget",
            "spentMicros": spent_micros,
            "budgetMicros": budget_micros,
            "queueDepth": queue_depth,
            "passCancelled": false,
            "createdAt": now_label(),
        }),
    )
}

/// The audit fact of the one-per-day 80% warning.
fn warning_fact(
    record: &ResidentRecord,
    spent_micros: i64,
    budget_micros: i64,
    day: &str,
) -> (&'static str, Value) {
    let percent = if budget_micros > 0 {
        (spent_micros.saturating_mul(100) / budget_micros).clamp(0, 100)
    } else {
        100
    };
    (
        "chat.resident-budget-warning",
        json!({
            "residentId": record.chat_id,
            "localDay": day,
            "spentMicros": spent_micros,
            "budgetMicros": budget_micros,
            "percent": percent,
            "unpriced": record.unpriced_usage,
            "createdAt": now_label(),
        }),
    )
}

/// Accrues and enforces one Resident before the tick dispatches anything.
///
/// Returns the facts the caller must append outside the runtime lock. The pause
/// is already durable when this returns, so a lost audit append can never leave
/// the Resident dispatching against its ceiling, and the queue is untouched.
pub(super) fn settle_and_enforce(
    store: &ResidentStore,
    record: &ResidentRecord,
    prices: &PriceTable,
    day: &str,
    at_epoch_ms: i64,
) -> Result<Vec<(&'static str, Value)>, String> {
    accrue(store, record, prices, day, at_epoch_ms)?;
    // Re-read: the accrual moved the cursor and the per-day flags.
    let Some(record) = store
        .load_resident(&record.chat_id, RESIDENT_BRANCH_ID)
        .map_err(|error| error.to_string())?
    else {
        return Ok(Vec::new());
    };
    let spent = spent_micros(store, &record.chat_id, day)?;
    let mut facts = Vec::new();
    match verdict(&record, spent, day) {
        BudgetVerdict::Exceeded {
            spent_micros,
            budget_micros,
        } => {
            let detail = exceeded_detail(spent_micros, budget_micros);
            let paused = store
                .set_resident_state(
                    &record.chat_id,
                    RESIDENT_BRANCH_ID,
                    ResidentState::Paused,
                    Some(PauseReason::Budget),
                    Some(&detail),
                    at_epoch_ms,
                )
                .map_err(|error| error.to_string())?;
            let depth = store
                .queue_snapshot(&paused.chat_id, RESIDENT_BRANCH_ID)
                .map_err(|error| error.to_string())?
                .pending_count;
            facts.push(state_changed_fact(
                &paused,
                spent_micros,
                budget_micros,
                depth,
            ));
        }
        BudgetVerdict::Warn {
            spent_micros,
            budget_micros,
        } => {
            if store
                .claim_budget_warning(&record.chat_id, RESIDENT_BRANCH_ID, day, at_epoch_ms)
                .map_err(|error| error.to_string())?
            {
                facts.push(warning_fact(&record, spent_micros, budget_micros, day));
            }
        }
        BudgetVerdict::Clear => {}
    }
    Ok(facts)
}

/// The command identity of one budget fact.
///
/// The deduplication ledger is global, so the Resident, the fact and the tick
/// make each append its own command. A retried append within the same
/// millisecond keeps the same identity, which is harmless because it carries the
/// same body.
pub(super) fn command_id(kind: &str, chat_id: &str, at_epoch_ms: i64) -> String {
    format!("resident.budget.{kind}.{chat_id}.{at_epoch_ms}")
}

/// Appends the budget facts of one tick.
pub(super) fn append(
    runtime: &std::sync::Arc<std::sync::Mutex<super::super::service::DesktopRuntime>>,
    chat_id: &str,
    facts: Vec<(&'static str, Value)>,
    at_epoch_ms: i64,
) {
    for (kind, fact) in facts {
        let command_id = command_id(kind, chat_id, at_epoch_ms);
        if let Err(error) = pass::append_facts(runtime, chat_id, &command_id, vec![(kind, fact)]) {
            // The pause and the warning marker are already durable; a lost audit
            // append is reported and never re-pauses or re-warns.
            eprintln!("aworkit: could not record a Resident budget fact: {error}");
        }
    }
}

/// Whether a budget pause still forbids a Resume.
///
/// It compares the real accrued total for the local day, so raising the budget
/// or the day rolling over lifts the block and nothing else does.
pub(super) fn resume_blocked(
    store: &ResidentStore,
    record: &ResidentRecord,
) -> Result<bool, String> {
    let Some(budget) = record.daily_budget_micros else {
        return Ok(false);
    };
    let spent = spent_micros(store, &record.chat_id, &local_day())?;
    Ok(spent >= budget)
}
