//! Resolve MCP interfaces for a new Chat from current Settings and live sessions.
//!
//! A server that is not running right now is never treated as an absent
//! capability, and assembling a pass never waits for one. Its connection is
//! resolved from saved Settings and every tool interface it offers comes from a
//! live session when one is open, otherwise from the catalog saved with that
//! connection. Servers enabled later reach the same Chat on a later pass.
use super::*;
use super::tool_plugins::SyncedMcpV1;
use crate::runtime::workflow_capabilities::warn;

impl DesktopRuntime {
    pub(super) fn discover_workflow_mcp(
        &mut self,
        workflow: &mut Value,
        run_id: &StableId,
    ) -> (
        BTreeMap<String, DiscoveredMcpDefinition>,
        BTreeMap<String, aworkit_capability_host::McpServerManifestV1>,
    ) {
        let mut definitions = BTreeMap::new();
        let settings = self.documents.settings().clone();
        let ids = graph_mcp_tool_ids(workflow);
        let synced = match self.sync_mcp_servers(run_id) {
            Ok(synced) => synced,
            Err(error) => {
                warn(workflow, format!("MCP connections unavailable: {error}"));
                SyncedMcpV1 {
                    manifests: BTreeMap::new(),
                    snapshots: Vec::new(),
                    warnings: Vec::new(),
                }
            }
        };
        for warning in synced.warnings {
            warn(workflow, warning);
        }
        let preview = preview_mcp_definitions(workflow, &settings).unwrap_or_default();
        for id in ids {
            let Ok((server_id, tool)) = split_mcp_capability(&id) else {
                continue;
            };
            let Some(configured) = settings
                .mcp_servers
                .iter()
                .find(|server| server.id == server_id && server.enabled)
            else {
                continue;
            };
            let snapshot = synced
                .snapshots
                .iter()
                .find(|snapshot| snapshot.server_id.as_str() == server_id);
            let descriptor = snapshot
                .and_then(|snapshot| snapshot.catalog.tools.iter().find(|entry| entry.name == tool));
            let definition = if let Some(descriptor) = descriptor {
                DiscoveredMcpDefinition::from_descriptor(&id, server_id, &configured.name, descriptor)
            } else if let Some(preview) = preview.get(&id) {
                preview.clone()
            } else {
                if !configured
                    .tools
                    .iter()
                    .any(|entry| entry.name == tool && entry.enabled)
                {
                    warn(
                        workflow,
                        format!("MCP tool '{id}' is missing or disabled in Settings → MCP"),
                    );
                } else if snapshot.is_some() {
                    warn(
                        workflow,
                        format!(
                            "MCP server '{server_id}' no longer provides '{tool}'; the tool stays offered and a call reports the error"
                        ),
                    );
                }
                continue;
            };
            definitions.insert(id, definition);
        }
        (definitions, synced.manifests)
    }
}
