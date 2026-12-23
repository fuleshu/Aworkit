//! Document-derived configuration for a later pass of an existing Chat.
//!
//! The unit of configuration stability is one pass, never the Chat: the node and
//! edge definitions and the bound tool set come from the workflow document and
//! Settings as they are now, so a capability the user enabled in response to what
//! the model reported missing reaches the next pass of the same Chat. Only Chat
//! identity, the Run's authority ceiling, the workspace binding and committed
//! evidence carry over — see `DesktopRuntime::complete_workflow_input`.
use super::*;

use crate::runtime::documents::validate_executable_snapshot;

/// The workflow document and tool bindings one later pass runs with.
pub(super) struct CurrentPassConfigurationV1 {
    pub document: Value,
    pub tools: Vec<FrozenToolBindingV1>,
}

impl DesktopRuntime {
    /// Resolves the current documents for a later pass of the identified Chat.
    ///
    /// A saved workflow that still exists **and is still executable** is the
    /// current revision and feeds the pass, so a mid-Chat edit reaches the same
    /// Chat. A saved entry this build can no longer run — renamed, deleted,
    /// edited into a non-executable state, or saved from a read-only schema —
    /// does not end the Chat: the pass keeps the graph the Chat froze and
    /// reports a notice, so editing a saved workflow mid-Chat can never block
    /// every later message.
    ///
    /// Built-in capabilities resolve through the same path as a first-input
    /// freeze, so a tool the user enabled is bound and offered immediately. An
    /// MCP capability must already belong to the Run's frozen connections: a
    /// server the Chat never attested needs a New Chat, never a silent grant.
    pub(super) fn resolve_current_pass(
        &self,
        context: &FrozenChatExecutionContextV1,
    ) -> Result<CurrentPassConfigurationV1, String> {
        // The stream's own mode decides, so a Chat and a Resident using the same
        // document are resolved differently: only the Resident refuses a
        // human-in-the-loop node or tool.
        let resident = self.is_resident_chat(context.identity.chat_id.as_str())?;
        let stored = self.documents.workflow_snapshot_for(&context.workflow_id);
        let live_entry_usable = !stored.document.is_null()
            && stored.editable
            && self
                .documents
                .require_executable_workflow(&context.workflow_id)
                .is_ok();
        let mut workflow = if live_entry_usable {
            stored
        } else {
            // The frozen snapshot was validated when the Chat froze it, and it
            // is the Chat's own committed evidence, so a later pass runs it.
            // The pre-expansion selection source keeps `mcp:<server>` selectors
            // so enabling a server later can resolve it in this same Chat.
            let frozen_document = context
                .workflow_source_snapshot
                .clone()
                .unwrap_or_else(|| context.workflow_snapshot.clone());
            let mut fallback = WorkflowSnapshot {
                version: context.workflow_version,
                document: frozen_document,
                editable: true,
                execution_verdict: None,
            };
            if let Err(error) = validate_executable_snapshot(&fallback.document) {
                return Err(format!(
                    "frozen workflow '{}' is no longer executable: {error}",
                    context.workflow_id
                ));
            }
            let reason = if stored.document.is_null() {
                format!(
                    "saved workflow '{}' no longer exists; this pass runs the graph the Chat froze",
                    context.workflow_id
                )
            } else if !stored.editable {
                format!(
                    "saved workflow '{}' uses a read-only schema and cannot run; this pass runs the graph the Chat froze",
                    context.workflow_id
                )
            } else {
                format!(
                    "saved workflow '{}' is not executable in this build; this pass runs the graph the Chat froze",
                    context.workflow_id
                )
            };
            super::super::workflow_capabilities::warn(&mut fallback.document, reason);
            fallback
        };
        workflow.document =
            mcp_selection::expand_server_selections(&workflow.document, self.documents.settings())
                .map_err(|error| {
                    format!(
                        "workflow '{}' MCP selections could not be expanded: {error}",
                        context.workflow_id
                    )
                })?;
        super::super::workflow_capabilities::include_enabled_mcp_tools(
            &mut workflow.document,
            self.documents.settings(),
        )?;
        // A saved workflow edited after the Resident existed can acquire an
        // approval node. Refuse the pass before it runs: no model can act on a
        // document the Resident may never execute, so this is a configuration
        // refusal, never a pass that parks waiting for a person.
        if resident {
            super::super::resident::reject_approval_nodes(
                &context.workflow_id,
                &workflow.document,
            )?;
        }
        let mcp_definitions =
            super::preview_mcp_definitions(&workflow.document, self.documents.settings())
                .unwrap_or_default();
        let (tools, warnings) = freeze_current_tools(
            &workflow.document,
            self.documents.settings(),
            &mcp_definitions,
            &context.tools,
            resident,
        );
        for warning in warnings {
            super::super::workflow_capabilities::warn(&mut workflow.document, warning);
        }
        super::super::workflow_capabilities::retain_available(
            &mut workflow.document,
            &tools.iter().map(|t| t.tool_id.clone()).collect::<Vec<_>>(),
        );
        Ok(CurrentPassConfigurationV1 {
            document: workflow.document,
            tools,
        })
    }

    /// Resolves the provider/model binding a later pass runs with.
    ///
    /// The same rule the first-input freeze applies is reused, so a later pass
    /// adopts a remapped tier instead of re-deriving it differently. Nothing
    /// here ends the pass: a tier this build can no longer resolve is the
    /// caller's cue to keep the frozen binding and report a notice.
    pub(super) fn resolve_pass_models(
        &mut self,
        context: &FrozenChatExecutionContextV1,
        workflow: &Value,
        tools: &[FrozenToolBindingV1],
    ) -> Result<super::ResolvedWorkflowModels, String> {
        let requires_tools = tools
            .iter()
            .any(|tool| super::super::tool_registry::is_callable(&tool.tool_snapshot.id));
        let Some(mut resolved) =
            super::resolve_workflow_models(self.documents.settings(), workflow)
                .map_err(|reason| reason.to_string())?
        else {
            return Err("the workflow has no model-consuming node".to_owned());
        };
        for (tier_id, route) in &mut resolved.by_tier {
            super::validate_model_capabilities(
                &route.provider,
                &route.model,
                super::tier_requires_tools(workflow, tier_id, requires_tools),
            )?;
            if route.model.context_window.is_none() {
                // The frozen record already learned this exact binding's capacity, so
                // an unchanged binding reuses it instead of paying for discovery again
                // on the command path. A genuinely different model is discovered, the
                // same way a first input learns it.
                if route.provider.id == context.provider_id
                    && route.provider.base_url == context.provider_base_url
                    && route.provider.kind == context.provider_kind
                    && route.model.remote_id == context.remote_model_id
                {
                    route.model.context_window = context.model_snapshot.context_window;
                }
                if route.model.context_window.is_none() {
                    route.model.context_window =
                        self.discover_context_window(&route.provider, &route.model.remote_id);
                }
            }
        }
        let primary_tier_id = resolved.primary.tier.id.clone();
        resolved.primary = resolved
            .by_tier
            .get(&primary_tier_id)
            .cloned()
            .expect("primary tier is in the resolved route map");
        Ok(resolved)
    }
}

/// Freezes the graph's bound tool set for a later pass of an existing Chat.
///
/// A capability the Chat already holds keeps the binding it was frozen with: its
/// configuration is that capability's authority contract, and disabling or
/// reconfiguring it in Settings feeds a New Chat rather than revoking the
/// authority a running Chat already holds. A capability the Chat never held
/// resolves through the same path as a first-input freeze, so it must be
/// installed and enabled in saved Settings to reach this pass.
///
/// Nothing here ends the pass. A binding shape this build no longer executes and
/// a capability that is unavailable, disabled or unknown all drop the binding
/// and report a bounded notice, exactly as the first-input freeze does.
pub(super) fn freeze_current_tools(
    workflow: &Value,
    settings: &SettingsConfigurationV2,
    mcp_definitions: &BTreeMap<String, DiscoveredMcpDefinition>,
    frozen: &[FrozenToolBindingV1],
    resident: bool,
) -> (Vec<FrozenToolBindingV1>, Vec<String>) {
    let mut seen = BTreeSet::new();
    let mut tools = Vec::new();
    let mut warnings = Vec::new();
    let tool_ids = match document_tool_ids(workflow) {
        Ok(tool_ids) => tool_ids,
        Err(shape) => {
            warnings.push(format!(
                "workflow tool bindings could not be read this pass ({shape}); it runs without them"
            ));
            return (tools, warnings);
        }
    };
    for tool_id in tool_ids {
        if !seen.insert(tool_id.clone()) {
            continue;
        }
        // MCP connections and their interfaces are current Settings state, not
        // frozen per-Chat authority: a server, function, schema, instruction or
        // approval change reaches this same Chat on its next pass. A tool that
        // was never part of the Chat at start therefore becomes usable here
        // immediately after it is enabled in Settings.
        if tool_id.starts_with(MCP_CAPABILITY_PREFIX) {
            match freeze_mcp_tool_binding(&tool_id, settings, mcp_definitions) {
                Ok(tool) => tools.push(tool),
                Err(error) => warnings.push(error),
            }
            continue;
        }
        if let Some(binding) = frozen.iter().find(|tool| tool.tool_id == tool_id) {
            if crate::runtime::history::frozen_tool_binding_is_executable(binding) {
                tools.push(binding.clone());
            } else {
                // The Chat froze this capability in a shape this build can no
                // longer dispatch. Dropping it and saying so keeps the message
                // alive; the binding stays in the record as evidence.
                warnings.push(format!(
                    "tool '{tool_id}' was frozen by this Chat in a shape this build cannot execute; the pass continues without it"
                ));
            }
            continue;
        }
        match super::freeze_builtin_tool(&tool_id, settings) {
            Ok(tool) => tools.push(tool),
            Err(error) => warnings.push(format!("Tool '{tool_id}' is unavailable: {error}")),
        }
    }
    super::super::resident::retain_allowed(&mut tools, resident, &mut warnings);
    (tools, warnings)
}

/// The distinct capability ids an agent or tool node binds, in document order.
fn document_tool_ids(workflow: &Value) -> Result<Vec<String>, String> {
    let nodes = workflow
        .get("nodes")
        .and_then(Value::as_array)
        .ok_or_else(|| "workflow nodes are missing".to_owned())?;
    let mut ids = Vec::new();
    for node in nodes {
        let node_id = node
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "workflow node id is missing".to_owned())?;
        let node_type = node.get("type").and_then(Value::as_str).unwrap_or_default();
        let configuration = node.get("configuration").and_then(Value::as_object);
        match node_type {
            "agent" => {
                let bound = configuration
                    .and_then(|config| config.get("toolIds"))
                    .and_then(Value::as_array)
                    .map(|bound| {
                        bound
                            .iter()
                            .map(|id| id.as_str().map(str::to_owned))
                            .collect::<Option<Vec<_>>>()
                    })
                    .ok_or_else(|| format!("workflow node '{node_id}' toolIds must be an array"))?
                    .unwrap_or_default();
                ids.extend(bound);
            }
            "tool" | "external_agent" => {
                if let Some(tool_id) = configuration
                    .and_then(|config| config.get("toolId"))
                    .and_then(Value::as_str)
                {
                    ids.push(tool_id.to_owned());
                }
            }
            _ => {}
        }
    }
    Ok(ids)
}
