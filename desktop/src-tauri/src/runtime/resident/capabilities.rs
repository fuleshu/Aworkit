//! The human-in-the-loop capabilities an unattended Resident never holds.
//!
//! A Resident pass has no user in front of it: nobody answers a question,
//! nobody approves a step and nobody picks a file in a dialog. Two rules keep a
//! pass from blocking on a person, and both live here so the freeze path, the
//! per-pass resolution and the tool loop share one decision:
//!
//! 1. **By node.** A workflow containing an `approval` node is refused for a
//!    Resident when the Resident is created and again when a pass prepares its
//!    document, because a saved workflow can be edited after creation. The same
//!    document stays valid for a Chat, so this is a pass rule, never a document
//!    rule.
//! 2. **By tool.** Every capability whose implementation suspends the Run for a
//!    user decision is removed from a Resident's offered tool set, and a call
//!    that still arrives (a stale frozen list, a restored continuation, a
//!    delegation) is answered with a model-visible error instead of suspending.
//!
//! The failure policy applies to both: a refusal is a reported condition the
//! model can act on. Only the node rule pauses dispatch, with reason
//! `configuration`, because no model can act on a document the Resident may
//! never run.

use serde_json::Value;

use crate::runtime::history::FrozenToolBindingV1;

/// Whether this capability suspends the Run waiting for a human decision.
///
/// The question capabilities are the whole set: `tool.ask_user` asks for an
/// answer and `tool.browse` asks a person to choose a path in an operating
/// system dialog. Both settle through the suspension contract, so neither can
/// ever complete in an unattended pass.
pub(crate) fn is_forbidden(capability_id: &str) -> bool {
    crate::runtime::tool_loop::is_question_tool(capability_id)
}

/// The model-visible refusal for a forbidden call that still reached the loop.
///
/// This is a tool result, not an authority decision: the model reads it as the
/// outcome of its own call and continues the pass.
pub(crate) fn refusal(capability_id: &str) -> String {
    format!(
        "Tool '{capability_id}' is not available in a Resident pass: it waits for a user answer, \
         and a Resident runs unattended with no user present to answer. Do not ask the user. \
         Continue with what this pass already knows, or finish the pass and state what a person \
         would have to decide."
    )
}

/// Drops every forbidden capability from a pass's frozen tool set.
///
/// A Chat keeps exactly the set it froze; a Resident loses the interactive ones
/// before the document's tool bindings are trimmed, so the frozen evidence, the
/// offered definitions and the reported warnings all agree. Each drop names the
/// capability and the Resident restriction once.
pub(crate) fn retain_allowed(
    tools: &mut Vec<FrozenToolBindingV1>,
    resident: bool,
    warnings: &mut Vec<String>,
) {
    if !resident {
        return;
    }
    let mut dropped = Vec::new();
    tools.retain(|tool| {
        if is_forbidden(&tool.tool_id) {
            dropped.push(tool.tool_id.clone());
            return false;
        }
        true
    });
    for tool_id in dropped {
        warnings.push(format!(
            "Tool '{tool_id}' was not offered to this Resident pass: it waits for a user answer, \
             and a Resident runs unattended. The workflow stays valid for a Chat."
        ));
    }
}

/// Refuses a workflow that would park a Resident on an approval node.
///
/// `new_resident` calls this before the Resident exists and the first-pass
/// preparation calls it again, so a workflow edited into a forbidden shape is
/// reported before anything freezes. The message names the node: a user has to
/// be able to find what to remove.
pub(crate) fn reject_approval_nodes(workflow_id: &str, document: &Value) -> Result<(), String> {
    let nodes = document
        .get("nodes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for node in nodes {
        if node.get("type").and_then(Value::as_str) != Some("approval") {
            continue;
        }
        let id = node
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("unknown approval node");
        let label = node
            .get("label")
            .and_then(Value::as_str)
            .filter(|label| !label.trim().is_empty())
            .unwrap_or(id);
        return Err(format!(
            "workflow '{workflow_id}' contains approval node '{label}' ({id}); a Resident cannot run a workflow that waits for approval"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_suspending_capability_is_forbidden_and_nothing_else_is() {
        assert!(is_forbidden(
            crate::runtime::tool_loop::ASK_USER_CAPABILITY_ID
        ));
        assert!(is_forbidden(
            crate::runtime::tool_loop::BROWSE_CAPABILITY_ID
        ));
        for allowed in [
            "tool.files.read",
            "tool.files.edit",
            "tool.shell.host",
            "tool.todo",
            "tool.goal",
            "tool.web_search",
        ] {
            assert!(!is_forbidden(allowed), "{allowed}");
        }
    }

    #[test]
    fn the_refusal_names_the_capability_and_the_resident_restriction() {
        let refusal = refusal("tool.ask_user");
        assert!(refusal.contains("tool.ask_user"), "{refusal}");
        assert!(refusal.contains("Resident"), "{refusal}");
        assert!(refusal.contains("unattended"), "{refusal}");
    }

    #[test]
    fn a_chat_keeps_the_question_capability_and_a_resident_drops_it() {
        let mut tools = vec![binding("tool.ask_user"), binding("tool.files.read")];
        let mut warnings = Vec::new();
        retain_allowed(&mut tools, false, &mut warnings);
        assert_eq!(tools.len(), 2, "a Chat keeps exactly the set it froze");
        assert!(warnings.is_empty());

        retain_allowed(&mut tools, true, &mut warnings);
        assert_eq!(
            tools
                .iter()
                .map(|tool| tool.tool_id.as_str())
                .collect::<Vec<_>>(),
            ["tool.files.read"]
        );
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].contains("waits for a user answer"),
            "{}",
            warnings[0]
        );
        assert!(
            warnings[0].contains("tool.ask_user"),
            "the drop names the capability: {}",
            warnings[0]
        );
    }

    fn binding(id: &str) -> FrozenToolBindingV1 {
        FrozenToolBindingV1 {
            tool_id: id.into(),
            tool_hash: "hash".into(),
            tool_snapshot: crate::runtime::settings_v2::BuiltInToolConfigurationV2 {
                options: Default::default(),
                id: id.into(),
                name: id.into(),
                enabled: true,
                requires_project: false,
                credential_bindings: Vec::new(),
                configuration: Default::default(),
            },
            credentials: Vec::new(),
            definition: None,
        }
    }
}
