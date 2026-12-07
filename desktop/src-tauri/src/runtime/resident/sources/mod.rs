//! Trigger sources evaluated by the Resident supervisor tick.
//!
//! The interval source owns no thread: the supervisor tick is its clock, and it
//! answers what that clock owes each Resident. The watch source owns exactly one
//! OS watcher per enabled source, but admits nothing itself: the same tick drains
//! its aggregation channel and decides when a burst has settled. The API source
//! owns one listener for all Residents, reconciled by the same tick, and never
//! dispatches anything either.

mod http;
mod interval;
mod prompt;
pub(super) mod watch;

pub(crate) use http::HttpRegistry;
pub(super) use http::prune_results;
pub(super) use http::reconcile as reconcile_http;
pub(super) use interval::{
    AdmittedTick, IntervalEvaluator, local_rfc3339, next_due_at, rearm_interval_sources,
    same_schedule,
};
pub(super) use prompt::render_prompt;
pub(crate) use watch::WatchRegistry;
pub(super) use watch::reconcile as reconcile_watches;

use aworkit_local_store::ResidentSourceKind;
use serde_json::Value;

/// Fills the documented defaults into a source configuration for storage.
///
/// An interval config is rewritten into the v2 `schedule` shape, and a watch
/// config states its own settle window and ignore list. The two kinds are
/// decided here so the command surface never has to know which normalizer a
/// kind uses.
pub(crate) fn normalize_config(kind: ResidentSourceKind, config: Value) -> Value {
    match kind {
        ResidentSourceKind::Interval => interval::normalize_config(config),
        _ => watch::normalize_config(kind, config),
    }
}
