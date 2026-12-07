//! Resident read models: the panel snapshot and the compact sidebar summary.
//!
//! These are projections of durable operational rows. Resident lifecycle is
//! never re-derived from the Chat stream, so a stale or compacted conversation
//! cannot change a Resident's state.

use std::collections::HashMap;

use aworkit_local_store::{QueueItem, ResidentRecord, ResidentSource, ResidentStore};

use super::super::service::DesktopRuntime;
use super::commands::local_day;
use super::types::{
    RESIDENT_BRANCH_ID, ResidentChatSummaryDto, ResidentQueueItemViewDto, ResidentQueueViewDto,
    ResidentSnapshotDto, ResidentSourceViewDto, ResidentUsageViewDto, ResidentViewDto,
};

/// Builds the full Resident read model for one Chat.
pub(crate) fn snapshot(
    runtime: &DesktopRuntime,
    chat_id: &str,
) -> Result<ResidentSnapshotDto, String> {
    let identity = runtime.history.identity(chat_id)?;
    let record = runtime
        .residents
        .load_resident(chat_id, RESIDENT_BRANCH_ID)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| not_a_resident(chat_id))?;
    let sources = runtime
        .residents
        .list_sources(chat_id, RESIDENT_BRANCH_ID)
        .map_err(|error| error.to_string())?;
    let queue = runtime
        .residents
        .queue_snapshot(chat_id, RESIDENT_BRANCH_ID)
        .map_err(|error| error.to_string())?;
    let day = local_day();
    let usage = runtime
        .residents
        .usage_for_day(chat_id, RESIDENT_BRANCH_ID, &day)
        .map_err(|error| error.to_string())?;
    // The stored flag, not a heuristic: a day whose usage named a model with no
    // complete price pair is honestly incomplete, and a day that spent nothing
    // is not.
    let unpriced = record.unpriced_usage;
    let usage_today = match usage {
        Some(usage) => ResidentUsageViewDto {
            local_day: usage.local_day,
            model_micros: usage.model_micros,
            tool_micros: usage.tool_micros,
            total_micros: usage.model_micros.saturating_add(usage.tool_micros),
            passes: usage.passes,
            budget_micros: record.daily_budget_micros,
            remaining_micros: record.daily_budget_micros.map(|budget| {
                budget.saturating_sub(usage.model_micros.saturating_add(usage.tool_micros))
            }),
        },
        None => ResidentUsageViewDto {
            local_day: day,
            model_micros: 0,
            tool_micros: 0,
            total_micros: 0,
            passes: 0,
            budget_micros: record.daily_budget_micros,
            remaining_micros: record.daily_budget_micros,
        },
    };
    Ok(ResidentSnapshotDto {
        resident: resident_view(&record, identity.run_id.to_string()),
        sources: sources
            .iter()
            .map(|source| source_view(runtime, source))
            .collect(),
        queue: ResidentQueueViewDto {
            pending_count: queue.pending_count,
            running: queue.running.as_ref().map(queue_item_view),
            pending: queue.pending.iter().map(queue_item_view).collect(),
        },
        usage_today,
        // The registry, not a stored row: the address exists exactly while the
        // local HTTP listener is bound, and a restart begins a new one.
        api_address: runtime.http.address(),
        unpriced,
    })
}

/// Compact summaries for the Chat list, keyed by Chat ID.
///
/// Only Residents have rows here, so an ordinary Chat is absent and its list
/// row keeps `mode = "chat"`.
pub(crate) fn chat_summaries(
    residents: &ResidentStore,
) -> Result<HashMap<String, ResidentChatSummaryDto>, String> {
    let records = residents
        .list_residents()
        .map_err(|error| error.to_string())?;
    let mut summaries = HashMap::with_capacity(records.len());
    for record in records {
        let queue = residents
            .queue_snapshot(&record.chat_id, RESIDENT_BRANCH_ID)
            .map_err(|error| error.to_string())?;
        let sources = residents
            .list_sources(&record.chat_id, RESIDENT_BRANCH_ID)
            .map_err(|error| error.to_string())?;
        summaries.insert(
            record.chat_id.clone(),
            ResidentChatSummaryDto {
                state: state_name(&record),
                pause_reason: record.pause_reason.map(|reason| enum_name(reason)),
                queue_depth: queue.pending_count,
                next_due_at_epoch_ms: next_due(&sources),
            },
        );
    }
    Ok(summaries)
}

fn resident_view(record: &ResidentRecord, run_id: String) -> ResidentViewDto {
    ResidentViewDto {
        chat_id: record.chat_id.clone(),
        run_id,
        title: record.title.clone(),
        workflow_id: record.workflow_id.clone(),
        project_id: record.project_id.clone(),
        state: state_name(record),
        pause_reason: record.pause_reason.map(enum_name),
        pause_detail: record.pause_detail.clone(),
        provider_failure_streak: record.provider_failure_streak,
        provider_retry_limit: record.provider_retry_limit,
        daily_budget_usd_per_day: record
            .daily_budget_micros
            .map(super::commands::micros_to_usd),
        created_at_epoch_ms: record.created_at_epoch_ms,
        updated_at_epoch_ms: record.updated_at_epoch_ms,
        last_pass_started_at_epoch_ms: record.last_pass_started_at_epoch_ms,
        last_pass_finished_at_epoch_ms: record.last_pass_finished_at_epoch_ms,
        last_pass_outcome: record.last_pass_outcome.clone(),
        prompt: record.prompt.clone(),
    }
}

fn source_view(runtime: &DesktopRuntime, source: &ResidentSource) -> ResidentSourceViewDto {
    ResidentSourceViewDto {
        source_id: source.source_id.clone(),
        kind: enum_name(source.kind),
        enabled: source.enabled,
        config: source.config.clone(),
        prompt: source.prompt.clone(),
        next_due_at_epoch_ms: source.next_due_at_epoch_ms,
        last_fired_at_epoch_ms: source.last_fired_at_epoch_ms,
        // The registry, not a stored row: a watcher that was never started — or
        // one stopped by a pause — reports no watching window.
        watching_since_epoch_ms: runtime.watchers.watching_since(&source.source_id),
    }
}

fn queue_item_view(item: &QueueItem) -> ResidentQueueItemViewDto {
    ResidentQueueItemViewDto {
        item_id: item.item_id.clone(),
        source_id: item.source_id.clone(),
        origin: enum_name(item.origin),
        group_key: item.group_key.clone(),
        prompt: item.prompt.clone(),
        prompt_preview: compact_preview(&item.prompt),
        payload: item.payload.clone(),
        status: enum_name(item.status),
        prompt_id: item.prompt_id.clone(),
        created_at_epoch_ms: item.created_at_epoch_ms,
        started_at_epoch_ms: item.started_at_epoch_ms,
    }
}

fn next_due(sources: &[ResidentSource]) -> Option<i64> {
    sources
        .iter()
        .filter(|source| source.enabled)
        .filter_map(|source| source.next_due_at_epoch_ms)
        .min()
}

fn compact_preview(prompt: &str) -> String {
    const PREVIEW_CHARS: usize = 160;
    let normalized = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.chars().count() <= PREVIEW_CHARS {
        return normalized;
    }
    let mut preview = normalized.chars().take(PREVIEW_CHARS).collect::<String>();
    preview.push('…');
    preview
}

fn not_a_resident(chat_id: &str) -> String {
    format!("Chat '{chat_id}' is not a Resident; resident commands never affect an ordinary Chat")
}

fn state_name(record: &ResidentRecord) -> String {
    enum_name(record.state)
}

fn enum_name<T: serde::Serialize>(value: T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}
