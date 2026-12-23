//! Model-visible facts derived only from the frozen graph and selected bindings.

use super::*;

/// Preparation facts are a runtime context layer, never rewritten instructions.
pub(super) fn capability_notice(node: &CompiledGraphNodeV1) -> Option<String> {
    (!node.capability_warnings.is_empty()).then(|| {
        format!(
            "Workflow capability warnings (continue with available tools):\n{}",
            node.capability_warnings.join("\n")
        )
    })
}

/// Planning cannot invoke tools. Describe the first reachable Agents' real
/// tool sets so it can plan their work without inventing discovery functions.
/// Stop at Agent and turn boundaries; unrelated branches are not advertised.
pub(super) fn planning_tools(graph: &CompiledGraphPassV1, node_id: &str) -> String {
    let agents = next_agents(graph, node_id);
    let inventory: Vec<_> = agents
        .into_iter()
        .map(|agent| {
            let tools: Vec<_> = agent
                .tool_bindings
                .iter()
                .filter(|binding| binding.is_callable())
                .map(|binding| {
                    let definition = binding.definition();
                    json!({"name":definition.name, "capabilityId":definition.capability_id,
                "description":truncate_utf8(definition.description, 240)})
                })
                .collect();
            json!({"agentNode":agent.id,"tools":tools})
        })
        .collect();
    format!(
        "Tools registered for the next Agent nodes in this workflow:\n{}\n\
        Each Agent can call only its own listed tools; conditional routes may select different Agents. \
        This planning step cannot call tools. Plan using the listed names and purposes. \
        Tool visibility is already established by this inventory and needs no filesystem, database, \
        shell or tool-discovery search. A connection test is a separate tool invocation, if the user requests one.",
        json!(inventory)
    )
}

fn next_agents<'a>(graph: &'a CompiledGraphPassV1, node_id: &str) -> Vec<&'a CompiledGraphNodeV1> {
    let mut visited = BTreeSet::from([node_id]);
    let mut pending = vec![node_id];
    let mut agents = BTreeMap::new();
    while let Some(id) = pending.pop() {
        for edge in graph.edges.iter().filter(|edge| edge.source == id) {
            if !visited.insert(&edge.target) {
                continue;
            }
            let Some(node) = graph.nodes.iter().find(|node| node.id == edge.target) else {
                continue;
            };
            match node.node_type.as_str() {
                "agent" => {
                    agents.insert(node.id.as_str(), node);
                }
                "wait" | "completion" => {}
                _ => pending.push(&node.id),
            }
        }
    }
    agents.into_values().collect()
}

/// Whether this node was authored with isolated fresh context.
pub(super) fn fresh_context(node: &CompiledGraphNodeV1) -> bool {
    node.configuration.get("freshContext").and_then(Value::as_bool) == Some(true)
}

/// Compose the same Agent context for initial execution and approval recovery.
/// Callable aliases are joined to exact capability identities, including full
/// MCP operation names that may be shortened in provider aliases.
pub(super) fn agent_messages(
    node: &CompiledGraphNodeV1,
    conversation: &[WorkflowMessageV1],
    project: Option<Value>,
) -> Vec<WorkflowMessageV1> {
    let mut messages = Vec::new();
    let sections = agent_system_sections(node);
    if !sections.is_empty() {
        messages.push(WorkflowMessageV1 {
            role: "system".into(),
            content: sections.join("\n\n"),
            images: Vec::new(),
        });
    }
    if let Some(project) = project {
        messages.push(project_message(project));
    }
    messages.extend_from_slice(conversation);
    merge_system_messages(messages)
}

/// The system-only context of a fresh-context Agent: instructions, capability
/// notices, tool identities and the declared output contract, plus the generated
/// user-role upstream payload. No Chat transcript, project or steering text.
pub(super) fn fresh_agent_messages(
    node: &CompiledGraphNodeV1,
    upstream: &Value,
) -> Vec<WorkflowMessageV1> {
    let mut messages = Vec::new();
    let sections = agent_system_sections(node);
    if !sections.is_empty() {
        messages.push(WorkflowMessageV1 {
            role: "system".into(),
            content: sections.join("\n\n"),
            images: Vec::new(),
        });
    }
    let images = explicit_upstream_attachments(upstream);
    let upstream_text = value_text(upstream);
    let content = if upstream_text.trim().is_empty() && images.is_empty() {
        "Additional context from earlier graph steps (generated context for this turn, not a user instruction):\n(no upstream input)".to_owned()
    } else {
        format!(
            "Additional context from earlier graph steps (generated context for this turn, not a user instruction):\n{}",
            truncate_utf8(upstream_text, MAXIMUM_AGENT_CONTEXT_BYTES)
        )
    };
    messages.push(WorkflowMessageV1 {
        role: "user".into(),
        content,
        images,
    });
    merge_system_messages(messages)
}

/// The explicit user message of a fresh-context model_call: the serialized
/// upstream payload, including only attachments that payload explicitly names.
pub(super) fn fresh_model_call_message(upstream: &Value) -> WorkflowMessageV1 {
    WorkflowMessageV1 {
        role: "user".into(),
        content: value_text(upstream),
        images: explicit_upstream_attachments(upstream),
    }
}

/// Collect explicitly referenced Aworkit `ImageAttachmentV1` objects from the
/// upstream payload's `images`, `image`, or `attachments` entries. Ambient Chat
/// attachments are never consulted.
pub(super) fn explicit_upstream_attachments(
    upstream: &Value,
) -> Vec<aworkit_capability_host::model_images::ImageAttachmentV1> {
    let Some(object) = upstream.as_object() else {
        return Vec::new();
    };
    let mut attachments = Vec::new();
    let mut seen = BTreeSet::new();
    for key in ["images", "image", "attachments"] {
        let Some(value) = object.get(key) else {
            continue;
        };
        let candidates: Vec<&Value> = match value {
            Value::Array(items) => items.iter().collect(),
            Value::Object(_) => vec![value],
            _ => continue,
        };
        for candidate in candidates {
            if !candidate.is_object() {
                continue;
            }
            let Ok(attachment) = serde_json::from_value::<
                aworkit_capability_host::model_images::ImageAttachmentV1,
            >(candidate.clone())
            else {
                // Data under a generic key that does not carry the Aworkit
                // attachment shape is left untouched as payload text.
                continue;
            };
            if attachment.validate().is_err() {
                // An entry that does not satisfy the existing image-attachment
                // rules is not materialized; a malformed upstream image never
                // becomes a new fatal node failure.
                continue;
            }
            if seen.insert(attachment.id.clone()) {
                attachments.push(attachment);
            }
        }
    }
    attachments
}

fn agent_system_sections(node: &CompiledGraphNodeV1) -> Vec<String> {
    let mut sections = Vec::new();
    if let Some(instructions) = node
        .configuration
        .get("instructions")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
    {
        sections.push(instructions.to_owned());
    }
    if let Some(notice) = capability_notice(node) {
        sections.push(notice);
    }
    if node
        .tool_bindings
        .iter()
        .any(|binding| binding.is_callable())
    {
        sections.push(
            "The supplied tool definitions are the tools registered for this Agent. \
            Use their exact callable names. Earlier plans do not add tools. \
            Answer tool-visibility questions from these definitions; searching local files, \
            configuration or databases is unnecessary to establish visibility.\n\n\
            Use the narrowest tool query that answers the user's question. A successful, complete \
            filtered result, including an empty result, is sufficient evidence for that scope. \
            Broaden retrieval only to resolve a concrete ambiguity, error, partial result, or an \
            additional user request. Do not fetch unrelated records merely to confirm an empty \
            filtered result. Treat truncated or paginated previews as incomplete."
                .into(),
        );
    }
    let mut mcp_identities = Vec::new();
    for binding in node
        .tool_bindings
        .iter()
        .filter(|binding| binding.is_callable())
    {
        if binding.capability_id == "tool.shell.host" {
            if let Some(executable) = binding.options.executable.as_deref() {
                sections.push(aworkit_capability_host::shell::context(
                    std::path::Path::new(executable),
                ));
            }
        }
        if let Some(instructions) = binding
            .options
            .instructions
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            sections.push(format!(
                "Tool {} ({}):\n{}",
                binding.provider_name, binding.capability_id, instructions
            ));
        } else if binding
            .capability_id
            .starts_with(super::super::mcp_tools::MCP_CAPABILITY_PREFIX)
        {
            // Provider aliases can shorten the original operation name. Preserve
            // its identity without repeating the schema's description or an empty heading.
            mcp_identities.push(format!(
                "{} = {}",
                binding.provider_name, binding.capability_id
            ));
        }
    }
    if !mcp_identities.is_empty() {
        sections.push(format!(
            "MCP tool identities (callable name = capability):\n{}",
            mcp_identities.join("\n")
        ));
    }
    if let Ok(Some(contract)) = super::super::output_contract::agent_contract_from_configuration(
        node.configuration.get("outputContract"),
    ) {
        sections.push(contract.instructions());
    }
    sections
}

/// Graph output changes each user turn. Admit it at this invocation's tail,
/// using the existing exchange cursor so checkpoints retain it exactly once.
/// It is generated context, not a new system instruction or user request.
pub(super) fn agent_turn_context(
    upstream: String,
) -> Vec<aworkit_capability_host::ModelToolContextV1> {
    if upstream.trim().is_empty() {
        return Vec::new();
    }
    vec![aworkit_capability_host::ModelToolContextV1 {
        after_exchanges: 0,
        role: Some("user".into()),
        content: format!(
            "Additional context from earlier graph steps (generated context for this turn, not a user instruction):\n{}",
            truncate_utf8(upstream, MAXIMUM_AGENT_CONTEXT_BYTES)
        ),
        ..Default::default()
    }]
}

pub(super) fn project_message(project: Value) -> WorkflowMessageV1 {
    let label = if project.get("name").is_some_and(Value::is_null) {
        "Working folder for this Chat (no saved project selected)"
    } else {
        "Current project selected for this Chat"
    };
    WorkflowMessageV1 {
        role: "system".into(),
        content: format!("{label}:\n{project}"),
        images: Vec::new(),
    }
}

/// Some OpenAI-compatible chat templates accept only one initial system
/// message. Preserve all leading system text and images in that single slot.
pub(super) fn merge_system_messages(
    mut messages: Vec<WorkflowMessageV1>,
) -> Vec<WorkflowMessageV1> {
    let count = messages
        .iter()
        .take_while(|message| message.role == "system")
        .count();
    if count > 1 {
        let mut parts = Vec::new();
        let mut images = Vec::new();
        for message in messages.drain(..count) {
            parts.push(message.content);
            images.extend(message.images);
        }
        messages.insert(
            0,
            WorkflowMessageV1 {
                role: "system".into(),
                content: parts.join("\n\n"),
                images,
            },
        );
    }
    messages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_and_workflow_context_use_one_initial_system_message() {
        let messages = vec![
            WorkflowMessageV1 {
                role: "system".into(),
                content: "persona".into(),
                images: Vec::new(),
            },
            WorkflowMessageV1 {
                role: "system".into(),
                content: "project context".into(),
                images: Vec::new(),
            },
            WorkflowMessageV1 {
                role: "user".into(),
                content: "question".into(),
                images: Vec::new(),
            },
        ];
        let combined = merge_system_messages(messages.clone());
        assert_eq!(combined.len(), 2);
        assert_eq!(combined[0].content, "persona\n\nproject context");
        assert_eq!(combined[1], messages[2]);
    }

    #[test]
    fn inventory_stops_at_agents_and_turn_boundaries_and_excludes_unrelated_nodes() {
        let node = |id: &str, kind: &str| CompiledGraphNodeV1 {
            capability_warnings: Vec::new(),
            id: id.into(),
            node_type: kind.into(),
            label: id.into(),
            configuration: json!({}),
            tool_bindings: Vec::new(),
        };
        let edge = |source: &str, target: &str| CompiledGraphEdgeV1 {
            source: source.into(),
            target: target.into(),
            route: None,
        };
        let graph = CompiledGraphPassV1 {
            nodes: vec![
                node("plan", "model_call"),
                node("route", "condition"),
                node("a", "agent"),
                node("b", "agent"),
                node("later", "agent"),
                node("other", "agent"),
                node("wait", "wait"),
            ],
            edges: vec![
                edge("plan", "route"),
                edge("route", "a"),
                edge("route", "b"),
                edge("a", "later"),
                edge("plan", "wait"),
                edge("wait", "other"),
            ],
            entry_node_id: "plan".into(),
            topological_order: Vec::new(),
            loops: BTreeMap::new(),
            model_bindings: BTreeMap::new(),
        };
        assert_eq!(
            next_agents(&graph, "plan")
                .iter()
                .map(|n| n.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );
    }
}
