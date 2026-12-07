//! What one Resident pass settled as, read from committed evidence.
//!
//! The supervisor only sees a receipt or an error string from
//! [`super::super::concurrency::dispatch_chat_command`], so every terminal
//! judgement here comes from the canonical Chat stream inside the pass's
//! sequence range. Nothing is inferred from assistant prose: completion is the
//! committed terminal evidence of a `completion` graph node, cancellation is
//! the committed `chat.turn_stopped` fact, and failures come from the
//! `execution.failed` fact the pass wrote.

use aworkit_local_store::Event;

/// The stored bound for a pass result, matching the queue column.
pub(super) const MAX_RESULT_BYTES: usize = 64 * 1024;

/// The assistant output of one pass, with the sequence it is stored at.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PassResult {
    pub text: String,
    pub sequence: u64,
    pub truncated: bool,
}

/// What a settled pass means for its queue item and its Resident.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum PassOutcome {
    /// The pass produced its answer and did not reach a completion node.
    Completed { result: Option<PassResult> },
    /// The pass reached a terminal `completion` node.
    CompletedAndResidentDone { result: Option<PassResult> },
    /// The pass was stopped through the cancellation controller.
    Cancelled { result: Option<PassResult> },
    /// The pass committed a failure the model observed, or ended without an
    /// answer and without an interactive gate.
    Failed { error: String, kind: FailureKind },
}

/// Why dispatch failed, for the Supervisor boundary only.
///
/// The classification never retries a pass and never bounds the model or tool
/// loop; it decides whether the Resident pauses its dispatch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum FailureKind {
    /// The provider or its transport did not answer.
    Provider,
    /// The stored workflow, model tier, tool or command contract refuses the
    /// pass, so no model could act on it.
    Configuration,
    /// Anything the Supervisor cannot attribute more precisely.
    Other,
}

/// Reads one pass's outcome from the committed events in `[start, end]`.
///
/// Sequences are 1-based positions in the committed stream, so the range a
/// pass owns is `(head_before, head_after]`.
pub(super) fn settle_pass(events: &[Event], start: u64, end: u64) -> PassOutcome {
    let range = PassRange::new(events, start, end);
    let result = range.last_assistant_output();
    if range.has_kind("chat.turn_stopped") {
        return PassOutcome::Cancelled { result };
    }
    if range.has_kind("execution.failed") {
        // The service records the authoritative class of a failed pass in the
        // fact's status. Reading it keeps the decision out of prose: a provider
        // failure whose message happens to contain a word like "invalid" stays
        // a provider failure.
        return PassOutcome::Failed {
            error: range
                .first_body("execution.failed")
                .unwrap_or_else(|| "the pass failed without a recorded reason".into()),
            kind: failure_kind_from_execution_status(
                range.first_status("execution.failed").as_deref(),
            ),
        };
    }
    if range.has_kind("approval.requested") || range.has_kind("question.asked") {
        return PassOutcome::Failed {
            error:
                "the pass suspended for a user decision a Resident cannot provide; no answer was produced"
                    .into(),
            kind: FailureKind::Configuration,
        };
    }
    if range.reached_completion() {
        return PassOutcome::CompletedAndResidentDone { result };
    }
    if result.is_none() {
        return PassOutcome::Failed {
            error: "the pass ended without committed assistant output".into(),
            kind: FailureKind::Other,
        };
    }
    PassOutcome::Completed { result }
}

/// Classifies a committed `execution.failed` fact by the status the service
/// wrote with it.
///
/// `outcome_uncertain` is the pipeline's class for a provider or ambiguous
/// failure, `failed_definitely_not_started` for a pass no model could act on,
/// and anything else is included in neither group.
pub(super) fn failure_kind_from_execution_status(status: Option<&str>) -> FailureKind {
    match status {
        Some("outcome_uncertain") => FailureKind::Provider,
        Some("failed_definitely_not_started") => FailureKind::Configuration,
        _ => FailureKind::Other,
    }
}

/// Classifies an error returned by `dispatch_chat_command` when the pass
/// committed no failure fact.
///
/// The boundary only carries a human-readable message, so this matches the
/// refusal vocabulary the command path itself produces before any execution.
/// It is deliberately narrow: a provider message is never re-read as a
/// configuration refusal, and an unrecognised message stays `Other`, which
/// fails the item and keeps the reason visible instead of pausing the loop.
pub(super) fn classify_dispatch_error(message: &str) -> FailureKind {
    let message = message.to_ascii_lowercase();
    const CONFIGURATION: [&str; 10] = [
        "does not exist",
        "not executable",
        "cannot enqueue",
        "already started",
        "is not configured",
        "select a saved workflow",
        "no model-consuming",
        "read-only schema",
        "approval node",
        "is not a resident",
    ];
    if CONFIGURATION.iter().any(|marker| message.contains(marker)) {
        return FailureKind::Configuration;
    }
    const PROVIDER: [&str; 10] = [
        "provider",
        "timed out",
        "timeout",
        "connection",
        "connect",
        "transport",
        "network",
        "upstream",
        "rate limit",
        "429",
    ];
    if PROVIDER.iter().any(|marker| message.contains(marker)) {
        return FailureKind::Provider;
    }
    FailureKind::Other
}

/// Bounds a result to the stored column, cutting on a character boundary.
pub(super) fn bound_result(text: &str) -> (String, bool) {
    if text.len() <= MAX_RESULT_BYTES {
        return (text.to_owned(), false);
    }
    let mut end = MAX_RESULT_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_owned(), true)
}

/// The committed events one pass owns.
struct PassRange<'a> {
    events: &'a [Event],
    start: u64,
    end: u64,
}

impl<'a> PassRange<'a> {
    fn new(events: &'a [Event], start: u64, end: u64) -> Self {
        Self { events, start, end }
    }

    /// Committed events in the pass range with their 1-based sequence.
    fn numbered(&self) -> impl DoubleEndedIterator<Item = (u64, &'a Event)> {
        self.events
            .iter()
            .enumerate()
            .map(|(index, event)| (index as u64 + 1, event))
            .filter(|(sequence, _)| *sequence >= self.start && *sequence <= self.end)
    }

    fn has_kind(&self, kind: &str) -> bool {
        self.numbered().any(|(_, event)| event.kind == kind)
    }

    fn first_body(&self, kind: &str) -> Option<String> {
        self.numbered()
            .find(|(_, event)| event.kind == kind)
            .and_then(|(_, event)| event.payload.get("body"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    }

    /// The `status` field of the first fact of one kind.
    fn first_status(&self, kind: &str) -> Option<String> {
        self.numbered()
            .find(|(_, event)| event.kind == kind)
            .and_then(|(_, event)| event.payload.get("status"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    }

    /// The last assistant message the pass committed, bounded for storage.
    fn last_assistant_output(&self) -> Option<PassResult> {
        let (sequence, body) = self
            .numbered()
            .filter(|(_, event)| event.kind == "message.assistant")
            .filter_map(|(sequence, event)| {
                event
                    .payload
                    .get("body")
                    .and_then(serde_json::Value::as_str)
                    .map(|body| (sequence, body))
            })
            .last()?;
        let (text, truncated) = bound_result(body);
        Some(PassResult {
            text,
            sequence,
            truncated,
        })
    }

    /// Whether the pass committed the terminal evidence of a `completion` node.
    ///
    /// Graph nodes commit `span.completed` with the node's identity in the
    /// payload; `wait` and `output` nodes carry a different `nodeType`, so only
    /// the node the graph actually ends at counts.
    fn reached_completion(&self) -> bool {
        self.numbered().any(|(_, event)| {
            event.kind == "span.completed"
                && event
                    .payload
                    .get("status")
                    .and_then(serde_json::Value::as_str)
                    == Some("completed")
                && event
                    .payload
                    .get("nodeType")
                    .and_then(serde_json::Value::as_str)
                    == Some("completion")
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn event(kind: &str, payload: serde_json::Value) -> Event {
        Event {
            event_id: format!("event.{kind}"),
            kind: kind.into(),
            payload,
        }
    }

    fn assistant(body: &str) -> Event {
        event("message.assistant", json!({"body": body}))
    }

    #[test]
    fn the_last_assistant_message_in_the_pass_range_is_the_result() {
        let events = vec![
            assistant("before the pass"),
            assistant("first answer"),
            event("span.completed", json!({"spanId": "x"})),
            assistant("final answer"),
            assistant("after the pass"),
        ];
        let outcome = settle_pass(&events, 2, 4);
        assert_eq!(
            outcome,
            PassOutcome::Completed {
                result: Some(PassResult {
                    text: "final answer".into(),
                    sequence: 4,
                    truncated: false,
                })
            }
        );
    }

    #[test]
    fn a_pass_without_assistant_output_is_not_reported_as_a_result() {
        let events = vec![
            event("span.started", json!({"spanId": "run"})),
            event("span.completed", json!({"spanId": "run"})),
        ];
        assert_eq!(
            settle_pass(&events, 1, 2),
            PassOutcome::Failed {
                error: "the pass ended without committed assistant output".into(),
                kind: FailureKind::Other,
            }
        );
    }

    #[test]
    fn a_completion_node_is_read_from_committed_terminal_evidence() {
        let events = vec![
            assistant("done"),
            event(
                "span.completed",
                json!({"spanId": "node.completion", "status": "completed",
                       "nodeId": "completion.1", "nodeType": "completion"}),
            ),
        ];
        assert_eq!(
            settle_pass(&events, 1, 2),
            PassOutcome::CompletedAndResidentDone {
                result: Some(PassResult {
                    text: "done".into(),
                    sequence: 1,
                    truncated: false,
                })
            }
        );
        // A wait node is the ordinary pass end, not completion.
        let waited = vec![
            assistant("parked"),
            event(
                "span.completed",
                json!({"spanId": "node.wait", "status": "completed",
                       "nodeId": "wait.1", "nodeType": "wait"}),
            ),
        ];
        assert!(matches!(
            settle_pass(&waited, 1, 2),
            PassOutcome::Completed { .. }
        ));
    }

    #[test]
    fn a_stop_makes_the_pass_cancelled() {
        let events = vec![
            assistant("partial"),
            event("chat.turn_stopped", json!({"stopCommandId": "stop.1"})),
        ];
        assert!(matches!(
            settle_pass(&events, 1, 2),
            PassOutcome::Cancelled { .. }
        ));
    }

    #[test]
    fn a_committed_failure_carries_its_reason() {
        let events = vec![event("execution.failed", json!({"body": "no answer"}))];
        assert_eq!(
            settle_pass(&events, 1, 1),
            PassOutcome::Failed {
                error: "no answer".into(),
                kind: FailureKind::Other,
            }
        );
    }

    /// The committed status decides the class, never the wording of the body.
    #[test]
    fn a_committed_provider_failure_stays_a_provider_failure_despite_its_wording() {
        let events = vec![event(
            "execution.failed",
            json!({
                "status": "outcome_uncertain",
                "body": "the provider returned an invalid response",
            }),
        )];
        assert_eq!(
            settle_pass(&events, 1, 1),
            PassOutcome::Failed {
                error: "the provider returned an invalid response".into(),
                kind: FailureKind::Provider,
            }
        );
    }

    #[test]
    fn a_committed_configuration_failure_is_read_from_the_status() {
        let events = vec![event(
            "execution.failed",
            json!({
                "status": "failed_definitely_not_started",
                "body": "the workflow node could not be prepared",
            }),
        )];
        assert_eq!(
            settle_pass(&events, 1, 1),
            PassOutcome::Failed {
                error: "the workflow node could not be prepared".into(),
                kind: FailureKind::Configuration,
            }
        );
        // A pass that failed after starting is neither class.
        let started = vec![event(
            "execution.failed",
            json!({"status": "failed_known_started", "body": "a tool failed"}),
        )];
        assert!(matches!(
            settle_pass(&started, 1, 1),
            PassOutcome::Failed {
                kind: FailureKind::Other,
                ..
            }
        ));
    }

    #[test]
    fn a_result_is_bounded_to_the_stored_column_on_a_character_boundary() {
        let long = "é".repeat(MAX_RESULT_BYTES);
        let (bounded, truncated) = bound_result(&long);
        assert!(truncated);
        assert!(bounded.len() <= MAX_RESULT_BYTES);
        assert!(bounded.is_char_boundary(bounded.len()));
        let (short, truncated) = bound_result("answer");
        assert_eq!((short.as_str(), truncated), ("answer", false));
    }

    #[test]
    fn dispatch_errors_are_classified_by_the_refusal_they_name() {
        assert_eq!(
            classify_dispatch_error("workflow 'workflow.x' does not exist in the workflow library"),
            FailureKind::Configuration
        );
        assert_eq!(
            classify_dispatch_error("cannot enqueue before the first Chat message"),
            FailureKind::Configuration
        );
        assert_eq!(
            classify_dispatch_error("the provider connection timed out"),
            FailureKind::Provider
        );
        assert_eq!(
            classify_dispatch_error("desktop version conflict: expected 3, actual 4"),
            FailureKind::Other
        );
    }

    /// A provider message that happens to contain a general word never turns
    /// into a configuration pause.
    #[test]
    fn a_provider_message_with_general_wording_is_not_a_configuration_refusal() {
        assert_eq!(
            classify_dispatch_error("the provider returned an invalid response"),
            FailureKind::Provider
        );
        assert_eq!(
            classify_dispatch_error("the provider required an unknown response shape"),
            FailureKind::Provider
        );
        assert_eq!(
            classify_dispatch_error("the authority broker must be restarted"),
            FailureKind::Other
        );
    }
}
