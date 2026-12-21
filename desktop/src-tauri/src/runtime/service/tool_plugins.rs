//! Current-Settings MCP sync and per-pass interface resolution.
//!
//! MCP connections are never frozen into a Chat: every pass and every Settings
//! change resolves the current Settings document, so a changed command,
//! endpoint, credential or tool catalog reaches every Chat immediately and a
//! server added after the Chat started becomes usable in the same Chat.
use super::*;

/// Current Settings MCP servers after synchronizing the shared runtime.
pub(super) struct SyncedMcpV1 {
    pub manifests: BTreeMap<String, McpManifestKeyV1>,
    pub snapshots: Vec<McpCapabilitySnapshotV1>,
    pub warnings: Vec<String>,
}

pub(super) type McpManifestKeyV1 = aworkit_capability_host::McpServerManifestV1;

/// One Chat's current MCP interfaces for the requested tools.
#[derive(Debug)]
pub(super) struct RestoredFrozenMcpV1 {
    /// The core-attested manifests resolved for this pass.
    pub manifests: Vec<aworkit_capability_host::McpServerManifestV1>,
    /// The interface each requested MCP tool advertises now, keyed by
    /// `mcp://<server>/<tool>` id.
    pub definitions: BTreeMap<String, ModelToolDefinitionV1>,
    pub warnings: Vec<String>,
}

impl DesktopRuntime {
    /// Builds preparations from the current Settings and synchronizes the
    /// shared runtime. Unchanged running servers keep their live session;
    /// changed or newly enabled servers are (re)started, and removed or
    /// disabled servers are stopped.
    pub(super) fn sync_mcp_servers(&mut self, run_id: &StableId) -> Result<SyncedMcpV1, String> {
        let settings = self.documents.settings().clone();
        let current_keys = self.pipeline.mcp_server_sync_keys();
        let mut preparations = Vec::new();
        let mut manifests = BTreeMap::new();
        let mut warnings = Vec::new();
        for server in settings.mcp_servers.iter().filter(|server| server.enabled) {
            let result = (|| {
                let prepared = prepare_mcp_server(server, &settings.credentials)?;
                let binding_hash = prepared.manifest.binding_hash.clone();
                let sync_key = format!("{binding_hash}:{}", canonical_hash(server)?);
                let materialization = if current_keys.get(&server.id) == Some(&sync_key) {
                    None
                } else {
                    materialize_bindings(&mut self.credentials, &prepared.secret_bindings)?
                };
                Ok::<_, String>((prepared, materialization, sync_key))
            })();
            match result {
                Ok((prepared, materialization, sync_key)) => {
                    manifests.insert(
                        prepared.manifest.server_id.as_str().to_owned(),
                        prepared.manifest.clone(),
                    );
                    preparations.push(McpRunServerPreparationV1 {
                        manifest: prepared.manifest,
                        endpoint: prepared.endpoint,
                        materialization,
                        sync_key,
                    });
                }
                Err(error) => warnings.push(format!(
                    "MCP server '{}' is unavailable: {error}",
                    server.name
                )),
            }
        }
        let (snapshots, notices) = self
            .pipeline
            .prepare_mcp_sessions(run_id, &mut preparations)?;
        warnings.extend(notices);
        Ok(SyncedMcpV1 {
            manifests,
            snapshots,
            warnings,
        })
    }

    /// Resolves the current Settings servers and the interfaces of the MCP
    /// tools this pass requested.
    ///
    /// **This never waits for a server to wake up.** Servers start in the
    /// background when they are enabled or changed, and the call that actually
    /// needs one waits for or opens it. Definitions come from a live session
    /// when one is open, otherwise from the catalog saved with the current
    /// Settings server.
    #[cfg(test)]
    pub(super) fn restore_frozen_mcp(
        &mut self,
        context: &FrozenChatExecutionContextV1,
    ) -> Result<RestoredFrozenMcpV1, String> {
        let requested = context
            .tools
            .iter()
            .filter(|tool| tool.tool_id.starts_with(MCP_CAPABILITY_PREFIX))
            .map(|tool| tool.tool_id.clone())
            .collect::<Vec<_>>();
        self.resolve_pass_mcp(context, &requested)
    }

    pub(super) fn resolve_pass_mcp(
        &mut self,
        context: &FrozenChatExecutionContextV1,
        requested_tool_ids: &[String],
    ) -> Result<RestoredFrozenMcpV1, String> {
        let synced = self.sync_mcp_servers(&context.identity.run_id)?;
        let settings = self.documents.settings().clone();
        let mut definitions = BTreeMap::new();
        let mut warnings = synced.warnings;
        for capability_id in requested_tool_ids
            .iter()
            .filter(|id| id.starts_with(MCP_CAPABILITY_PREFIX))
        {
            let Ok((server_id, name)) = split_mcp_capability(capability_id) else {
                continue;
            };
            let configured = settings
                .mcp_servers
                .iter()
                .find(|server| server.id == server_id && server.enabled);
            let label = configured
                .map(|server| server.name.clone())
                .unwrap_or_else(|| mcp_fallback_label(server_id));
            let live_snapshot = synced
                .snapshots
                .iter()
                .find(|snapshot| snapshot.server_id.as_str() == server_id);
            let descriptor = live_snapshot
                .and_then(|snapshot| snapshot.catalog.tools.iter().find(|tool| tool.name == name));
            let saved_tool = configured.and_then(|server| {
                server
                    .tools
                    .iter()
                    .find(|entry| entry.name == name && entry.enabled)
            });
            let (description, input_schema) = if let Some(descriptor) = descriptor {
                (
                    if descriptor.description.is_empty() {
                        format!("Call MCP tool '{name}' on server '{server_id}'.")
                    } else {
                        descriptor.description.clone()
                    },
                    descriptor.input_schema.clone(),
                )
            } else if let Some(saved) = saved_tool {
                if live_snapshot.is_some() {
                    let warning = format!(
                        "MCP server '{server_id}' no longer provides tool '{name}'; the tool stays offered and a call reports the error"
                    );
                    if !warnings.contains(&warning) {
                        warnings.push(warning);
                    }
                }
                (
                    if saved.description.is_empty() {
                        format!("Call MCP tool '{name}' on server '{server_id}'.")
                    } else {
                        saved.description.clone()
                    },
                    saved.input_schema.clone(),
                )
            } else {
                continue;
            };
            definitions.insert(
                capability_id.clone(),
                ModelToolDefinitionV1 {
                    capability_id: capability_id.clone(),
                    name: mcp_provider_name(server_id, &label, name),
                    description,
                    input_schema,
                },
            );
        }
        Ok(RestoredFrozenMcpV1 {
            manifests: synced.manifests.into_values().collect(),
            definitions,
            warnings,
        })
    }

    /// Synchronizes the shared MCP runtime with current Settings without
    /// building a pass. Used before resuming a suspended approval/question and
    /// after Settings, credential or plugin changes.
    pub(super) fn reconcile_mcp_runtime(&mut self, run_id: &StableId) -> Result<Vec<String>, String> {
        Ok(self.sync_mcp_servers(run_id)?.warnings)
    }

    /// Synchronizes the shared MCP runtime after any Settings, credential or
    /// plugin write that can change MCP servers. Returns one bounded warning
    /// string when a server could not be prepared; the Settings save itself
    /// never fails because an MCP server is unavailable.
    pub(super) fn sync_mcp_after_settings_change(&mut self) -> Option<String> {
        let Ok(run_id) = StableId::parse("run.mcp-settings-sync".to_owned()) else {
            return None;
        };
        match self.reconcile_mcp_runtime(&run_id) {
            Ok(warnings) if warnings.is_empty() => None,
            Ok(warnings) => Some(warnings.join(" ")),
            Err(error) => Some(format!("MCP runtime could not be synchronized: {error}")),
        }
    }
}

pub(super) fn freeze_mcp_configurations(
    settings: &SettingsConfigurationV2,
    manifests: &BTreeMap<String, aworkit_capability_host::McpServerManifestV1>,
) -> Vec<super::super::history::FrozenMcpConfigurationV1> {
    settings
        .mcp_servers
        .iter()
        .filter(|server| manifests.contains_key(&server.id))
        .map(|server| {
            let bindings = match &server.transport {
                IntegrationTransportV2::Stdio { env, .. } => env,
                IntegrationTransportV2::Http { headers, .. } => headers,
            };
            let mut snapshot = server.clone();
            // Tool choices/definitions have their own frozen bindings; the transport
            // snapshot retains no unrelated catalog or credential metadata.
            snapshot.tools.clear();
            super::super::history::FrozenMcpConfigurationV1 {
                server: snapshot,
                credentials: settings
                    .credentials
                    .iter()
                    .filter(|credential| {
                        bindings
                            .iter()
                            .any(|binding| binding.credential_ref == credential.credential_ref)
                    })
                    .cloned()
                    .collect(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::super::settings_v2::McpServerConfigurationV2;
    use super::*;

    #[test]
    fn frozen_mcp_transport_keeps_only_referenced_metadata_and_passes_history_guard() {
        let mut settings = SettingsConfigurationV2::default();
        settings.credentials = ["credential.selected", "credential.unrelated"]
            .into_iter()
            .map(|reference| CredentialMetadataConfigurationV2 {
                credential_ref: reference.into(),
                label: "MCP access".into(),
                kind: "token".into(),
                field_names: vec!["token".into()],
                revision: 1,
                bound_provider_id: None,
                bound_endpoint: None,
            })
            .collect();
        let server = McpServerConfigurationV2 {
            id: "mcp.frozen".into(),
            name: "Frozen transport".into(),
            enabled: true,
            auto_connect: false,
            plugin: None,
            tools: vec![],
            transport: IntegrationTransportV2::Http {
                url: "https://example.com/mcp".into(),
                headers: vec![super::super::super::settings_v2::NamedCredentialBindingV2 {
                    name: "Authorization".into(),
                    credential_ref: "credential.selected".into(),
                    field: "token".into(),
                }],
            },
        };
        let prepared = prepare_mcp_server(&server, &settings.credentials).unwrap();
        settings.mcp_servers.push(server);
        let frozen = freeze_mcp_configurations(
            &settings,
            &BTreeMap::from([("mcp.frozen".into(), prepared.manifest)]),
        );
        assert_eq!(frozen.len(), 1);
        assert_eq!(frozen[0].credentials.len(), 1);
        assert_eq!(
            frozen[0].credentials[0].credential_ref,
            "credential.selected"
        );
        let value = serde_json::to_value(&frozen[0]).unwrap();
        assert!(value.get("opaqueBindings").is_some());
        assert!(value.get("credentials").is_none());
        let root = tempfile::tempdir().unwrap();
        let store =
            aworkit_local_store::LocalHistoryStore::open(root.path().join("history.sqlite3"))
                .unwrap();
        let batch = |head, payload| aworkit_local_store::CommitBatch {
            chat_id: "chat.mcp-frozen".into(),
            branch_id: "main".into(),
            expected_head: head,
            events: vec![aworkit_local_store::Event {
                event_id: format!("event.mcp.{head}"),
                kind: "chat.execution-context-frozen".into(),
                payload,
            }],
            attempt: None,
            checkpoint: None,
            deduplication: None,
            outbox: vec![],
        };
        store
            .commit(&batch(0, value.clone()))
            .expect("opaque MCP references must remain valid durable history");
        let mut bad = value;
        bad["credentials"] = json!({"token":"must-not-be-persisted"});
        assert!(store.commit(&batch(1, bad)).is_err());
    }
}
