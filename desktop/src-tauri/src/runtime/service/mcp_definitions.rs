//! Keep discovered approval hints beside model definitions until Chat freeze.
//! Only the model definition is exposed to the provider; hints enter the frozen
//! tool configuration, whose hash also covers the user's approval choices.
use super::*;
use aworkit_capability_host::{McpToolAnnotationsV1, McpToolDescriptorV1};

#[derive(Clone)]
pub(super) struct DiscoveredMcpDefinition {
    pub definition: ModelToolDefinitionV1,
    pub annotations: Option<McpToolAnnotationsV1>,
}

impl DiscoveredMcpDefinition {
    /// `server_label` is the MCP server's configured display name; it leads the
    /// provider alias so the model can re-identify its tools across turns.
    pub fn from_descriptor(
        capability_id: &str,
        server: &str,
        server_label: &str,
        tool: &McpToolDescriptorV1,
    ) -> Self {
        Self {
            definition: ModelToolDefinitionV1 {
                capability_id: capability_id.to_owned(),
                name: mcp_provider_name(server, server_label, &tool.name),
                description: if tool.description.is_empty() {
                    format!("Call MCP tool '{}' on server '{server}'.", tool.name)
                } else {
                    tool.description.clone()
                },
                input_schema: tool.input_schema.clone(),
            },
            annotations: tool.annotations.clone(),
        }
    }

    pub fn configuration(
        &self,
        server: &str,
        tool: &str,
    ) -> Result<BTreeMap<String, Value>, String> {
        let mut configuration = BTreeMap::from([
            ("serverId".to_owned(), Value::String(server.to_owned())),
            ("tool".to_owned(), Value::String(tool.to_owned())),
        ]);
        if let Some(annotations) = &self.annotations {
            configuration.insert(
                "annotations".into(),
                serde_json::to_value(annotations).map_err(|e| e.to_string())?,
            );
        }
        Ok(configuration)
    }
}

/// Readiness is inert; live discovery replaces saved hints when a Chat starts.
pub(super) fn preview_mcp_definitions(
    workflow: &Value,
    settings: &SettingsConfigurationV2,
) -> Result<BTreeMap<String, DiscoveredMcpDefinition>, String> {
    Ok(graph_mcp_tool_ids(workflow)
        .into_iter()
        .filter_map(|id| {
            let (server_id, name) = split_mcp_capability(&id).ok()?;
            let server = settings
                .mcp_servers
                .iter()
                .find(|server| server.id == server_id && server.enabled)?;
            let tool = server
                .tools
                .iter()
                .find(|tool| tool.name == name && tool.enabled)?;
            Some((
                id.clone(),
                DiscoveredMcpDefinition {
                    definition: ModelToolDefinitionV1 {
                        capability_id: id.clone(),
                        name: mcp_provider_name(server_id, &server.name, name),
                        description: if tool.description.is_empty() {
                            format!("Call MCP tool '{name}'.")
                        } else {
                            tool.description.clone()
                        },
                        input_schema: tool.input_schema.clone(),
                    },
                    annotations: tool.annotations.clone(),
                },
            ))
        })
        .collect())
}
