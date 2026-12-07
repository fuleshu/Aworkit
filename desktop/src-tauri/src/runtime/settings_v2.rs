//! Canonical, secret-free desktop settings schema and validation.
//!
//! This module deliberately models references to credential-store records, not
//! credential values. The same strict shape is used for the canonical JSON
//! document and the full-document desktop boundary.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path},
};

use aworkit_protocol::StableId;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use super::{
    PROJECT_FILE_GREP_MAXIMUM_MATCHES_V1, PROJECT_FILE_LIST_MAXIMUM_ENTRIES_V1,
    PROJECT_FILE_READ_MAXIMUM_BYTES_V1, PROJECT_FILE_SEARCH_MAXIMUM_RESULTS_V1,
    PROJECT_FILE_WRITE_MAXIMUM_BYTES_V1, WEB_FETCH_MAXIMUM_DOWNLOAD_BYTES_V1,
    WEB_FETCH_MAXIMUM_EXTRACT_BYTES_V1, WEB_SEARCH_MAXIMUM_RESULTS_V1,
};

/// Current canonical desktop-settings schema.
pub const SETTINGS_SCHEMA_VERSION_V2: u16 = 2;

const MAX_COLLECTION_ITEMS: usize = 1_024;
const MAX_MODELS_PER_PROVIDER: usize = 1_024;
const MAX_BINDINGS: usize = 256;
const MAX_ARGUMENTS: usize = 512;
const MAX_STRING_BYTES: usize = 16 * 1024;
const MAX_FREEFORM_BYTES: usize = 256 * 1024;
const MAX_FREEFORM_DEPTH: usize = 16;
/// Largest persisted window dimension, in physical device pixels.
const MAXIMUM_WINDOW_DIMENSION_V2: u32 = 65_535;
/// Largest persisted window coordinate magnitude, in physical device pixels.
/// The bound is generous for multi-monitor desktops with negative coordinates.
const MAXIMUM_WINDOW_COORDINATE_V2: i32 = 32_767;
/// Largest persisted pane-separator position, in logical device-independent pixels.
const MAXIMUM_PANE_WIDTH_V2: u32 = 4_096;
const MINIMUM_SCALE_FACTOR_V2: f64 = 0.5;
const MAXIMUM_SCALE_FACTOR_V2: f64 = 8.0;
pub(crate) const DEFAULT_PROVIDER_REQUEST_TIMEOUT_SECONDS_V1: u64 = 300;
pub(crate) const MAXIMUM_PROVIDER_REQUEST_TIMEOUT_SECONDS_V1: u64 = 3_600;
pub(crate) const DEFAULT_MAXIMUM_TOOL_OUTPUT_BYTES_V1: usize = 64 * 1024;
pub(crate) const MINIMUM_MAXIMUM_TOOL_OUTPUT_BYTES_V1: u64 = 1024;
pub(crate) const MAXIMUM_MAXIMUM_TOOL_OUTPUT_BYTES_V1: u64 = 512 * 1024;
const STANDARD_TIERS: [(&str, &str); 4] = [
    ("tier:fast", "Fast"),
    ("tier:simple", "Simple"),
    ("tier:balanced", "Balanced"),
    ("tier:quality", "Quality"),
];
fn builtin_tool_ids() -> Vec<&'static str> {
    super::tool_registry::native_plugin()
        .tools
        .iter()
        .map(|tool| tool.id.as_str())
        .collect()
}

/// Rejects an unknown field inside a stored Settings tool configuration.
///
/// `BuiltInToolConfigurationV2` is shared with frozen Chat snapshots, where an
/// unknown key is dropped instead of failing the record, so serde no longer
/// rejects one. Settings is human-edited, so typo detection stays here, on the
/// raw stored JSON where the unknown key is still visible.
pub(crate) fn reject_unknown_tool_fields(document: &Value) -> Result<(), String> {
    const TOOL_FIELDS: [&str; 7] = [
        "id",
        "name",
        "enabled",
        "requiresProject",
        "credentialBindings",
        "configuration",
        "options",
    ];
    const OPTION_FIELDS: [&str; 4] = ["instructions", "executable", "approvalMode", "autoApprove"];
    const BINDING_FIELDS: [&str; 3] = ["name", "credentialRef", "field"];
    let Some(tools) = document.get("tools").and_then(Value::as_array) else {
        return Ok(());
    };
    for tool in tools {
        let Some(tool) = tool.as_object() else {
            continue;
        };
        if let Some(field) = tool
            .keys()
            .find(|field| !TOOL_FIELDS.contains(&field.as_str()))
        {
            return Err(format!(
                "unknown field `{field}` in a built-in tool configuration"
            ));
        }
        if let Some(field) = tool
            .get("options")
            .and_then(Value::as_object)
            .and_then(|options| {
                options
                    .keys()
                    .find(|field| !OPTION_FIELDS.contains(&field.as_str()))
            })
        {
            return Err(format!("unknown field `{field}` in tool options"));
        }
        let Some(bindings) = tool.get("credentialBindings").and_then(Value::as_array) else {
            continue;
        };
        for binding in bindings {
            let Some(field) = binding.as_object().and_then(|binding| {
                binding
                    .keys()
                    .find(|field| !BINDING_FIELDS.contains(&field.as_str()))
            }) else {
                continue;
            };
            return Err(format!(
                "unknown field `{field}` in a tool credential binding"
            ));
        }
    }
    Ok(())
}

/// Complete canonical configuration persisted as one versioned JSON document.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SettingsConfigurationV2 {
    #[serde(default)]
    pub approvals: super::approvals::ApprovalSettings,
    pub schema_version: u16,
    pub providers: Vec<ProviderConfigurationV2>,
    pub model_tiers: Vec<ModelTierConfigurationV2>,
    pub credentials: Vec<CredentialMetadataConfigurationV2>,
    pub tools: Vec<BuiltInToolConfigurationV2>,
    pub extensions: Vec<ExtensionConfigurationV2>,
    pub mcp_servers: Vec<McpServerConfigurationV2>,
    pub external_agents: Vec<ExternalAgentConfigurationV2>,
    pub data: DataConfigurationV2,
    pub projects: Vec<ProjectConfigurationV2>,
    pub appearance: AppearanceConfigurationV2,
    /// Last Chat selections reused when a new Chat is created. Documents
    /// written before this section existed load with nothing remembered, which
    /// falls back to the configured approval default and the library default
    /// workflow.
    #[serde(default)]
    pub chat_defaults: ChatDefaultsConfigurationV2,
    /// Persisted desktop window placement and panel separator layout. Written
    /// by the desktop host when the window closes, never by the Settings
    /// editor.
    #[serde(default)]
    pub layout: LayoutConfigurationV2,
    /// Delegated-subagent tab presentation preference, edited in Settings.
    #[serde(default)]
    pub subagents: SubagentViewPreferenceV1,
    /// Desktop integration preferences such as the editor used to open a file
    /// from the conversation. Documents written before this section existed
    /// load with no editor configured, which means the operating system's
    /// default application.
    #[serde(default)]
    pub desktop: DesktopConfigurationV2,
    /// ComfyUI server, workflow tools and connection preferences. Documents
    /// written before this section existed load with the conventional local
    /// endpoint and no workflow tools.
    #[serde(default)]
    pub comfyui: super::comfyui::ComfyUiConfigurationV2,
    /// Telegram notification bot. Documents written before this section
    /// existed load with Telegram disabled and no bot token, which is exactly
    /// "not configured"; a per-Resident bot lives on the Resident row.
    #[serde(default)]
    pub telegram: TelegramConfigurationV2,
    /// Whether this document has already had the bundled tools enabled by
    /// default. Documents written while bundled tools started disabled are
    /// missing this marker (serde defaults it to `false`), so the first load
    /// after this build enables them once and remembers the decision; a tool
    /// the user disables afterwards stays disabled.
    #[serde(default)]
    pub tools_defaulted_enabled: bool,
}

impl Default for SettingsConfigurationV2 {
    fn default() -> Self {
        Self {
            schema_version: SETTINGS_SCHEMA_VERSION_V2,
            approvals: super::approvals::ApprovalSettings::default(),
            providers: Vec::new(),
            model_tiers: standard_model_tiers(),
            credentials: Vec::new(),
            tools: default_builtin_tools(),
            extensions: Vec::new(),
            mcp_servers: Vec::new(),
            external_agents: Vec::new(),
            data: DataConfigurationV2::default(),
            projects: Vec::new(),
            appearance: AppearanceConfigurationV2::default(),
            chat_defaults: ChatDefaultsConfigurationV2::default(),
            layout: LayoutConfigurationV2::default(),
            subagents: SubagentViewPreferenceV1::default(),
            desktop: DesktopConfigurationV2::default(),
            comfyui: super::comfyui::ComfyUiConfigurationV2::default(),
            telegram: TelegramConfigurationV2::default(),
            // A document this build creates already made the choice.
            tools_defaulted_enabled: true,
        }
    }
}

/// The system Telegram bot: one notification channel for all of Aworkit.
///
/// It is deliberately one-way. A Resident that should be able to answer has its
/// own bot recorded on the Resident row, so this section never grows a poller
/// and never carries a conversation.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TelegramConfigurationV2 {
    #[serde(default)]
    pub enabled: bool,
    /// Opaque reference to a credential with one `token` field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_ref: Option<String>,
    /// The `@name` `getMe` answered with, kept so Settings can state which bot
    /// is configured without reading the credential again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_username: Option<String>,
    /// The private chat notifications are posted to, learned by pairing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notification_chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notification_chat_label: Option<String>,
    /// The one Telegram account allowed to pair and to command a Resident bot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paired_user_id: Option<String>,
}

impl TelegramConfigurationV2 {
    fn validate(&self, credentials: &BTreeMap<String, BTreeSet<String>>) -> Result<(), String> {
        if let Some(reference) = self.credential_ref.as_deref() {
            let fields = credentials.get(reference).ok_or_else(|| {
                format!("Telegram bot references unknown credential '{reference}'")
            })?;
            if !fields.contains("token") {
                return Err(format!(
                    "Telegram bot credential '{reference}' has no token field"
                ));
            }
        }
        if self.enabled && self.credential_ref.is_none() {
            return Err("Telegram is enabled but no bot token is stored".into());
        }
        if self.notification_chat_id.is_some() && self.paired_user_id.is_none() {
            return Err("a Telegram notification chat is set without a paired user".into());
        }
        for (label, value) in [
            ("bot username", self.bot_username.as_deref()),
            ("notification chat id", self.notification_chat_id.as_deref()),
            (
                "notification chat label",
                self.notification_chat_label.as_deref(),
            ),
            ("paired user id", self.paired_user_id.as_deref()),
        ] {
            if let Some(value) = value {
                if value.trim().is_empty() || value.len() > 256 || value.contains('\0') {
                    return Err(format!("the Telegram {label} is invalid"));
                }
            }
        }
        Ok(())
    }
}

impl SettingsConfigurationV2 {
    /// Validates the full document, including all cross-section references.
    pub fn validate(&mut self) -> Result<(), String> {
        if let Some(editor) = self.desktop.editor.as_deref() {
            let trimmed = editor.trim();
            if trimmed.is_empty()
                || trimmed.len() > 4_096
                || trimmed.contains('\0')
                || trimmed.chars().any(char::is_control)
            {
                return Err(
                    "the desktop editor command must be a non-empty command of at most 4096 characters"
                        .into(),
                );
            }
            let path = std::path::Path::new(trimmed);
            let bare_command = path.components().count() == 1;
            if !path.is_absolute() && !bare_command {
                return Err(
                    "the desktop editor command must be an absolute path or one bare command name from PATH"
                        .into(),
                );
            }
        }
        if self.schema_version != SETTINGS_SCHEMA_VERSION_V2 {
            return Err(format!(
                "settings schemaVersion must be {SETTINGS_SCHEMA_VERSION_V2}, got {}",
                self.schema_version
            ));
        }
        validate_collection_size("providers", self.providers.len())?;
        validate_collection_size("model tiers", self.model_tiers.len())?;
        validate_collection_size("credentials", self.credentials.len())?;
        validate_collection_size("tools", self.tools.len())?;
        validate_collection_size("extensions", self.extensions.len())?;
        validate_collection_size("MCP servers", self.mcp_servers.len())?;
        validate_collection_size("external agents", self.external_agents.len())?;
        validate_collection_size("projects", self.projects.len())?;

        let provider_ids = unique_ids(
            "provider",
            self.providers.iter().map(|provider| provider.id.as_str()),
        )?;
        let credential_refs = unique_ids(
            "credential reference",
            self.credentials
                .iter()
                .map(|credential| credential.credential_ref.as_str()),
        )?;
        let tool_ids = unique_ids("tool", self.tools.iter().map(|tool| tool.id.as_str()))?;
        let extension_ids = unique_ids(
            "extension",
            self.extensions
                .iter()
                .map(|extension| extension.id.as_str()),
        )?;
        let mcp_ids = unique_ids(
            "MCP server",
            self.mcp_servers.iter().map(|server| server.id.as_str()),
        )?;
        let external_agent_ids = unique_ids(
            "external agent",
            self.external_agents.iter().map(|agent| agent.id.as_str()),
        )?;
        let project_ids = unique_ids(
            "project",
            self.projects.iter().map(|project| project.id.as_str()),
        )?;
        let expected_tool_ids = builtin_tool_ids()
            .iter()
            .map(|id| (*id).to_owned())
            .collect::<BTreeSet<_>>();
        if tool_ids != expected_tool_ids {
            return Err(format!(
                "built-in tools must contain exactly the implemented IDs: {}",
                builtin_tool_ids().join(", ")
            ));
        }
        debug_assert_eq!(extension_ids.len(), self.extensions.len());
        debug_assert_eq!(external_agent_ids.len(), self.external_agents.len());
        debug_assert_eq!(project_ids.len(), self.projects.len());

        let mut model_refs = BTreeSet::new();
        for provider in &self.providers {
            provider.validate(&credential_refs)?;
            for model in &provider.models {
                if !model_refs.insert((provider.id.clone(), model.id.clone())) {
                    return Err(format!(
                        "provider '{}' contains duplicate model id '{}'",
                        provider.id, model.id
                    ));
                }
            }
        }
        for credential in &self.credentials {
            credential.validate(&provider_ids)?;
        }
        let credential_fields = self
            .credentials
            .iter()
            .map(|credential| {
                (
                    credential.credential_ref.clone(),
                    credential.field_names.iter().cloned().collect(),
                )
            })
            .collect::<BTreeMap<String, BTreeSet<String>>>();
        for provider in &self.providers {
            if let Some(reference) = provider.credential_ref.as_deref() {
                let credential = self
                    .credential(reference)
                    .expect("provider credential reference was validated");
                if let Some(bound_provider_id) = credential.bound_provider_id.as_deref()
                    && (bound_provider_id != provider.id
                        || credential.bound_endpoint.as_deref() != Some(provider.base_url.as_str()))
                {
                    return Err(format!(
                        "provider '{}' cannot use credential '{}' because it is bound to another provider or endpoint",
                        provider.id, reference
                    ));
                }
            }
        }
        validate_tiers(&self.model_tiers, &model_refs)?;
        for model in self.providers.iter().flat_map(|p| &p.models) {
            let policy: super::compaction::Policy = serde_json::from_value(
                model
                    .compaction
                    .clone()
                    .unwrap_or_else(|| serde_json::json!({})),
            )
            .map_err(|e| e.to_string())?;
            if let (Some(provider), Some(target)) =
                (policy.summarization_provider, policy.summarization_model)
            {
                if !provider.is_empty() && !model_refs.contains(&(provider, target)) {
                    return Err(format!(
                        "Model '{}' references an unavailable summary provider/model",
                        model.name
                    ));
                }
            }
        }
        for tool in &self.tools {
            tool.validate(&credential_fields)?;
        }
        for extension in &self.extensions {
            extension.validate()?;
        }
        for server in &self.mcp_servers {
            server.validate(&credential_fields)?;
        }
        for agent in &self.external_agents {
            agent.validate(&credential_fields, &mcp_ids)?;
        }
        self.data.validate()?;
        for project in &self.projects {
            project.validate()?;
        }
        self.appearance.validate()?;
        self.chat_defaults.validate()?;
        self.comfyui.validate()?;
        self.telegram.validate(&credential_fields)?;
        if let Some(reference) = self.telegram.credential_ref.as_deref()
            && let Some(credential) = self.credential(reference)
            && credential.bound_provider_id.is_some()
        {
            return Err(format!(
                "Telegram bot credential '{reference}' must be an unbound integration credential"
            ));
        }
        // Layout is written by the desktop host, not the Settings editor. An
        // out-of-range placement must never be able to fail a load: it is
        // discarded, and the window opens at its platform default instead.
        if self.layout.validate().is_err() {
            self.layout = LayoutConfigurationV2::default();
        }
        Ok(())
    }

    /// Rejects values exposed by earlier Settings builds when the installed
    /// production adapters have no consumer for them. Loading remains
    /// lossless so an incompatible record can be repaired explicitly; a new
    /// generic Settings commit may not reaffirm ignored secret or lifecycle
    /// semantics.
    pub(crate) fn validate_installed_runtime_consumers(&self) -> Result<(), String> {
        for provider in &self.providers {
            provider.runtime_limits()?;
            let Some(reference) = provider.credential_ref.as_deref() else {
                continue;
            };
            let credential = self.credential(reference).ok_or_else(|| {
                format!("provider '{}' references unknown credential", provider.id)
            })?;
            if !credential
                .field_names
                .iter()
                .any(|field| field == "api_key")
            {
                return Err(format!(
                    "provider '{}' credential '{}' has no api_key field required by the installed adapters",
                    provider.id, reference
                ));
            }
        }
        for tool in &self.tools {
            if tool.id != "tool.web_search"
                && tool.id != "tool.telegram.notify"
                && !tool.credential_bindings.is_empty()
            {
                return Err(format!(
                    "built-in tool '{}' has credential bindings, but the installed adapter cannot consume them",
                    tool.id
                ));
            }
            if tool.id == "tool.web_search" {
                for binding in &tool.credential_bindings {
                    let credential = self.credential(&binding.credential_ref).ok_or_else(|| {
                        format!(
                            "web-search tool references unknown credential '{}'",
                            binding.credential_ref
                        )
                    })?;
                    if credential.bound_provider_id.is_some() {
                        return Err(format!(
                            "web-search tool credential '{}' must be an unbound integration credential",
                            binding.credential_ref
                        ));
                    }
                }
            }
            if tool.id == "tool.telegram.notify" {
                // The system bot owns exactly one token. The freeze replaces any
                // stored reference with Settings → Telegram's own credential, so
                // the only shape the installed adapter can consume is one named
                // `token` on that same unbound vault entry.
                let telegram_ref = self.telegram.credential_ref.as_deref();
                if tool.credential_bindings.len() > 1
                    || tool.credential_bindings.iter().any(|binding| {
                        binding.name != "token"
                            || binding.field != "token"
                            || Some(binding.credential_ref.as_str()) != telegram_ref
                    })
                {
                    return Err(
                        "built-in tool 'tool.telegram.notify' accepts at most one token binding to Settings → Telegram's bot credential"
                            .into(),
                    );
                }
                if let Some(binding) = tool.credential_bindings.first() {
                    let credential = self.credential(&binding.credential_ref).ok_or_else(|| {
                        format!(
                            "Telegram notification tool references unknown credential '{}'",
                            binding.credential_ref
                        )
                    })?;
                    if credential.bound_provider_id.is_some() {
                        return Err(format!(
                            "Telegram notification tool credential '{}' must be an unbound integration credential",
                            binding.credential_ref
                        ));
                    }
                    if !credential.field_names.iter().any(|field| field == "token") {
                        return Err(format!(
                            "Telegram notification tool credential '{}' has no token field",
                            binding.credential_ref
                        ));
                    }
                }
            }
        }
        let provider_scoped = self
            .credentials
            .iter()
            .filter(|credential| credential.bound_provider_id.is_some())
            .map(|credential| credential.credential_ref.as_str())
            .collect::<BTreeSet<_>>();
        for server in &self.mcp_servers {
            validate_mcp_transport_targets(&server.id, &server.transport)?;
            if let Some(binding) = transport_bindings(&server.transport)
                .iter()
                .find(|binding| provider_scoped.contains(binding.credential_ref.as_str()))
            {
                return Err(format!(
                    "MCP server '{}' cannot inject provider-scoped credential '{}'",
                    server.id, binding.credential_ref
                ));
            }
        }
        for agent in &self.external_agents {
            validate_external_agent_transport_targets(agent)?;
            if let Some(binding) = transport_bindings(&agent.connection)
                .iter()
                .chain(agent.credential_bindings.iter())
                .find(|binding| provider_scoped.contains(binding.credential_ref.as_str()))
            {
                return Err(format!(
                    "external agent '{}' cannot inject provider-scoped credential '{}'",
                    agent.id, binding.credential_ref
                ));
            }
            if agent.capabilities != ExternalAgentCapabilitiesV2::default() {
                return Err(format!(
                    "external agent '{}' has persisted capabilities, but negotiated capabilities are ephemeral probe output and cannot be persisted by generic or dedicated Settings commands",
                    agent.id
                ));
            }
            if agent.adapter == "codex_app_server" {
                if !matches!(agent.connection, IntegrationTransportV2::Stdio { .. }) {
                    return Err(
                        "Codex App Server requires the installed local STDIO transport".into(),
                    );
                }
                if !agent.mcp_server_ids.is_empty() {
                    return Err(format!(
                        "external agent '{}' has MCP forwarding metadata, but the installed adapter cannot consume it",
                        agent.id
                    ));
                }
                if !agent.configuration.is_empty() {
                    return Err(format!(
                        "external agent '{}' has adapter configuration, but the installed adapter cannot consume it",
                        agent.id
                    ));
                }
            }
        }
        Ok(())
    }

    /// Enables every bundled tool once, for a document written while bundled
    /// tools started disabled. The marker makes this a one-time migration: a
    /// tool the user turns off afterwards is never silently turned back on.
    pub(crate) fn enable_bundled_tools_once(&mut self) -> bool {
        if self.tools_defaulted_enabled {
            return false;
        }
        let bundled = builtin_tool_ids();
        for tool in &mut self.tools {
            if bundled.iter().any(|id| *id == tool.id) {
                tool.enabled = true;
            }
        }
        self.tools_defaulted_enabled = true;
        true
    }

    /// Appends built-in tool entries that newer builds introduced after the
    /// stored document was written, preserving every existing entry exactly
    /// (including its enabled state). New entries start disabled with the
    /// current default contract and the list is reordered to the canonical
    /// implemented-id order. `web_extract` inherits the legacy `web_fetch`
    /// enabled state so existing users receive the replacement verification
    /// stage without silently losing a capability. Returns whether the
    /// document changed.
    pub(crate) fn reconcile_builtin_tools(&mut self) -> bool {
        let existing = self
            .tools
            .iter()
            .map(|tool| tool.id.clone())
            .collect::<BTreeSet<String>>();
        let mut changed = false;
        let legacy_web_fetch_enabled = self
            .tools
            .iter()
            .find(|tool| tool.id == "tool.web_fetch")
            .is_some_and(|tool| tool.enabled);
        for id in builtin_tool_ids() {
            if !existing.contains(id) {
                let mut default = default_builtin_tools()
                    .into_iter()
                    .find(|tool| tool.id == id)
                    .expect("built-in tool default exists");
                if id == "tool.web_extract" {
                    default.enabled = legacy_web_fetch_enabled;
                }
                self.tools.push(default);
                changed = true;
            }
        }
        if changed {
            let order = builtin_tool_ids()
                .iter()
                .enumerate()
                .map(|(index, id)| (*id, index))
                .collect::<BTreeMap<_, _>>();
            self.tools
                .sort_by_key(|tool| order.get(tool.id.as_str()).copied().unwrap_or(usize::MAX));
        }
        changed
    }

    /// Clears controls that older rescue builds persisted without composing
    /// the corresponding runtime behavior. The caller persists this one-way
    /// compatibility repair before exposing the canonical Settings snapshot.
    pub(crate) fn disable_inactive_runtime_controls(&mut self) -> bool {
        let mut changed = false;
        for server in &mut self.mcp_servers {
            if server.auto_connect {
                server.auto_connect = false;
                changed = true;
            }
        }
        if self.data.portable_history_enabled
            || self.data.detailed_capture_enabled
            || self.data.detailed_capture_retention_days.is_some()
            || self.data.local_history_retention_days.is_some()
        {
            self.data.portable_history_enabled = false;
            self.data.detailed_capture_enabled = false;
            self.data.detailed_capture_retention_days = None;
            self.data.local_history_retention_days = None;
            changed = true;
        }
        for project in &mut self.projects {
            if project.portable_history_enabled {
                project.portable_history_enabled = false;
                changed = true;
            }
        }
        changed
    }

    /// Upgrade saved catalog defaults only. Existing Chats retain their frozen
    /// project-only ImageRead binding; new Chats receive LocalImageRead.
    pub(crate) fn normalize_legacy_image_tool(&mut self) -> bool {
        let Some(tool) = self
            .tools
            .iter_mut()
            .find(|tool| tool.id == "tool.image.read")
        else {
            return false;
        };
        if tool.configuration
            == BTreeMap::from([("authorityMode".into(), serde_json::json!("project_files"))])
            && tool.requires_project
        {
            tool.configuration
                .insert("authorityMode".into(), serde_json::json!("local_images"));
            tool.requires_project = false;
            true
        } else {
            false
        }
    }

    /// Upgrade saved catalog metadata without changing frozen Chat contracts.
    pub(crate) fn normalize_legacy_file_tools(&mut self) -> bool {
        let mut changed = false;
        for tool in &mut self.tools {
            if tool.id.starts_with("tool.files.") {
                if let Some(native) = super::tool_registry::native_tool(&tool.id) {
                    if tool.requires_project != native.requires_project || tool.name != native.name
                    {
                        tool.requires_project = native.requires_project;
                        tool.name.clone_from(&native.name);
                        changed = true;
                    }
                }
            }
        }
        changed
    }

    /// Narrows project-tool limits written by earlier desktop builds to the
    /// first persistence-safe native contract. This is used only while opening
    /// an already-versioned document; new save requests are rejected instead
    /// of silently rewritten.
    pub(crate) fn normalize_legacy_project_tool_limits(&mut self) -> bool {
        let mut changed = false;
        for tool in &mut self.tools {
            match tool.id.as_str() {
                "tool.files.read" => {
                    if tool
                        .configuration
                        .get("maximumBytes")
                        .and_then(Value::as_u64)
                        .is_some_and(|value| value > PROJECT_FILE_READ_MAXIMUM_BYTES_V1)
                    {
                        tool.configuration.insert(
                            "maximumBytes".to_owned(),
                            Value::from(PROJECT_FILE_READ_MAXIMUM_BYTES_V1),
                        );
                        changed = true;
                    }
                }
                "tool.files.search" => {
                    if tool
                        .configuration
                        .get("maximumResults")
                        .and_then(Value::as_u64)
                        .is_some_and(|value| value > PROJECT_FILE_SEARCH_MAXIMUM_RESULTS_V1)
                    {
                        tool.configuration.insert(
                            "maximumResults".to_owned(),
                            Value::from(PROJECT_FILE_SEARCH_MAXIMUM_RESULTS_V1),
                        );
                        changed = true;
                    }
                }
                _ => {}
            }
        }
        changed
    }

    /// Removes the obsolete subagent turn limit from stored Settings. Child
    /// loops now use the same natural-completion and repeat-reminder strategy
    /// as their parent Agent loop.
    pub(crate) fn normalize_legacy_agent_turn_limits(&mut self) -> bool {
        self.tools
            .iter_mut()
            .filter(|tool| tool.id == "tool.subagent")
            .any(|tool| tool.configuration.remove("maximumTurns").is_some())
    }

    /// Expands the one-field web-search record written by earlier builds into
    /// the complete provider-neutral configuration without changing its
    /// enabled state or credential bindings.
    pub(crate) fn normalize_legacy_web_search_configuration(&mut self) -> bool {
        let Some(tool) = self
            .tools
            .iter_mut()
            .find(|tool| tool.id == "tool.web_search")
        else {
            return false;
        };
        let defaults = web_search_default_configuration();
        let mut changed = false;
        for (key, value) in defaults {
            if !tool.configuration.contains_key(&key) {
                tool.configuration.insert(key, value);
                changed = true;
            }
        }
        changed
    }

    pub(crate) fn credential(&self, reference: &str) -> Option<&CredentialMetadataConfigurationV2> {
        self.credentials
            .iter()
            .find(|credential| credential.credential_ref == reference)
    }
}

/// One configured model provider.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderConfigurationV2 {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub base_url: String,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_ref: Option<String>,
    pub models: Vec<ModelConfigurationV2>,
    pub configuration: BTreeMap<String, Value>,
}

impl ProviderConfigurationV2 {
    fn validate(&self, credential_refs: &BTreeSet<String>) -> Result<(), String> {
        validate_stable_id("provider id", &self.id)?;
        validate_label("provider name", &self.name)?;
        validate_symbol("provider kind", &self.kind)?;
        validate_http_url("provider base URL", &self.base_url)?;
        if self.models.len() > MAX_MODELS_PER_PROVIDER {
            return Err(format!(
                "provider '{}' exceeds the {MAX_MODELS_PER_PROVIDER} model limit",
                self.id
            ));
        }
        let mut model_ids = BTreeSet::new();
        for model in &self.models {
            model.validate()?;
            if !model_ids.insert(model.id.clone()) {
                return Err(format!(
                    "provider '{}' contains duplicate model id '{}'",
                    self.id, model.id
                ));
            }
        }
        if self.enabled && !self.models.iter().any(|model| model.enabled) {
            return Err(format!(
                "enabled provider '{}' must have at least one enabled model",
                self.id
            ));
        }
        if let Some(reference) = self.credential_ref.as_deref()
            && !credential_refs.contains(reference)
        {
            return Err(format!(
                "provider '{}' references unknown credential '{}'",
                self.id, reference
            ));
        }
        validate_freeform(
            "provider configuration",
            &Value::Object(to_json_map(&self.configuration)),
        )
    }

    /// Resolves the closed provider/runtime controls while keeping older
    /// records with an empty configuration on the current safe defaults.
    pub(crate) fn runtime_limits(&self) -> Result<ProviderRuntimeLimitsV1, String> {
        let supported = BTreeSet::from(["requestTimeoutSeconds", "maximumToolOutputBytes"]);
        if let Some(unknown) = self
            .configuration
            .keys()
            .find(|key| !supported.contains(key.as_str()))
        {
            return Err(format!(
                "provider '{}' configuration field '{}' is unsupported by the installed native runtime",
                self.id, unknown
            ));
        }
        let request_timeout_seconds = optional_provider_u64(
            self,
            "requestTimeoutSeconds",
            1,
            MAXIMUM_PROVIDER_REQUEST_TIMEOUT_SECONDS_V1,
        )?
        .unwrap_or(DEFAULT_PROVIDER_REQUEST_TIMEOUT_SECONDS_V1);
        let maximum_tool_output_bytes = optional_provider_u64(
            self,
            "maximumToolOutputBytes",
            MINIMUM_MAXIMUM_TOOL_OUTPUT_BYTES_V1,
            MAXIMUM_MAXIMUM_TOOL_OUTPUT_BYTES_V1,
        )?
        .map_or(DEFAULT_MAXIMUM_TOOL_OUTPUT_BYTES_V1, |value| {
            usize::try_from(value).unwrap_or(usize::MAX)
        });
        Ok(ProviderRuntimeLimitsV1 {
            request_timeout_seconds,
            maximum_tool_output_bytes,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ProviderRuntimeLimitsV1 {
    pub request_timeout_seconds: u64,
    pub maximum_tool_output_bytes: usize,
}

fn optional_provider_u64(
    provider: &ProviderConfigurationV2,
    field: &str,
    minimum: u64,
    maximum: u64,
) -> Result<Option<u64>, String> {
    let Some(value) = provider.configuration.get(field) else {
        return Ok(None);
    };
    value
        .as_u64()
        .filter(|value| (minimum..=maximum).contains(value))
        .map(Some)
        .ok_or_else(|| {
            format!(
                "provider '{}' configuration.{field} must be an integer from {minimum} through {maximum}",
                provider.id
            )
        })
}

/// One concrete provider model selectable by a model tier.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelConfigurationV2 {
    pub id: String,
    pub name: String,
    pub remote_id: String,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<Value>,
    /// Optional price in US dollars per one million input tokens.
    ///
    /// Only a complete pair prices a model: a model with one price and no other
    /// is unpriced rather than half-priced. Pricing is never invented.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_usd_per_million: Option<f64>,
    /// Optional price in US dollars per one million output tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_usd_per_million: Option<f64>,
    pub capabilities: Vec<String>,
    pub parameters: BTreeMap<String, Value>,
}

impl ModelConfigurationV2 {
    fn validate(&self) -> Result<(), String> {
        let policy: super::compaction::Policy = serde_json::from_value(
            self.compaction
                .clone()
                .unwrap_or_else(|| serde_json::json!({})),
        )
        .map_err(|e| format!("Invalid compaction configuration: {e}"))?;
        policy.validate(self.context_window)?;
        validate_stable_id("model id", &self.id)?;
        validate_label("model name", &self.name)?;
        validate_nonempty("remote model id", &self.remote_id)?;
        if self.context_window == Some(0) || self.max_output_tokens == Some(0) {
            return Err(format!(
                "model '{}' token limits must be positive when present",
                self.id
            ));
        }
        unique_symbols("model capability", &self.capabilities)?;
        validate_price("inputUsdPerMillion", self.input_usd_per_million)?;
        validate_price("outputUsdPerMillion", self.output_usd_per_million)?;
        validate_freeform(
            "model parameters",
            &Value::Object(to_json_map(&self.parameters)),
        )
    }
}

/// Distinguishes reserved portable tiers from user-defined tiers.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelTierKindV2 {
    Standard,
    Custom,
}

/// One portable model tier and its resolution strategy.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelTierConfigurationV2 {
    pub id: String,
    pub name: String,
    pub kind: ModelTierKindV2,
    pub resolution: ModelTierResolutionV2,
}

/// Concrete model identity used in tier resolution.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelTargetV2 {
    pub provider_id: String,
    pub model_id: String,
}

/// Supported subordinate tier-selection preferences.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelPolicyPreferenceV2 {
    Quality,
    Latency,
    Cost,
}

/// How a portable tier maps to configured concrete models.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "strategy", rename_all = "snake_case", deny_unknown_fields)]
pub enum ModelTierResolutionV2 {
    Unconfigured,
    Exact {
        target: ModelTargetV2,
    },
    Fallback {
        targets: Vec<ModelTargetV2>,
    },
    Policy {
        candidates: Vec<ModelTargetV2>,
        preference: ModelPolicyPreferenceV2,
    },
}

/// Metadata for one opaque operating-system credential-store record.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CredentialMetadataConfigurationV2 {
    pub credential_ref: String,
    pub label: String,
    pub kind: String,
    pub field_names: Vec<String>,
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_endpoint: Option<String>,
}

impl CredentialMetadataConfigurationV2 {
    fn validate(&self, provider_ids: &BTreeSet<String>) -> Result<(), String> {
        validate_credential_ref(&self.credential_ref)?;
        validate_label("credential label", &self.label)?;
        validate_symbol("credential kind", &self.kind)?;
        if self.revision == 0 {
            return Err(format!(
                "credential '{}' revision must be positive",
                self.credential_ref
            ));
        }
        if self.field_names.is_empty() {
            return Err(format!(
                "credential '{}' must expose at least one field name",
                self.credential_ref
            ));
        }
        unique_symbols("credential field name", &self.field_names)?;
        match (
            self.bound_provider_id.as_deref(),
            self.bound_endpoint.as_deref(),
        ) {
            (Some(provider_id), Some(endpoint)) => {
                if !provider_ids.contains(provider_id) {
                    return Err(format!(
                        "credential '{}' is bound to unknown provider '{}'",
                        self.credential_ref, provider_id
                    ));
                }
                validate_http_url("credential-bound endpoint", endpoint)?;
            }
            (None, None) => {}
            _ => {
                return Err(format!(
                    "credential '{}' provider and endpoint bindings must either both be present or both be absent",
                    self.credential_ref
                ));
            }
        }
        Ok(())
    }
}

/// Maps a named integration field to one field in an opaque credential record.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NamedCredentialBindingV2 {
    pub name: String,
    pub credential_ref: String,
    pub field: String,
}

impl NamedCredentialBindingV2 {
    fn validate(
        &self,
        owner: &str,
        credentials: &BTreeMap<String, BTreeSet<String>>,
    ) -> Result<(), String> {
        validate_symbol("credential binding name", &self.name)?;
        validate_symbol("credential binding field", &self.field)?;
        let Some(fields) = credentials.get(&self.credential_ref) else {
            return Err(format!(
                "{owner} references unknown credential '{}'",
                self.credential_ref
            ));
        };
        if !fields.contains(&self.field) {
            return Err(format!(
                "{owner} references unknown field '{}' on credential '{}'",
                self.field, self.credential_ref
            ));
        }
        Ok(())
    }
}

/// Configuration for one Aworkit-owned built-in tool.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BuiltInToolConfigurationV2 {
    #[serde(
        default,
        skip_serializing_if = "super::tool_registry::ToolOptions::is_default"
    )]
    pub options: super::tool_registry::ToolOptions,
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub requires_project: bool,
    pub credential_bindings: Vec<NamedCredentialBindingV2>,
    pub configuration: BTreeMap<String, Value>,
}

impl BuiltInToolConfigurationV2 {
    fn validate(&self, credentials: &BTreeMap<String, BTreeSet<String>>) -> Result<(), String> {
        validate_stable_id("tool id", &self.id)?;
        validate_label("tool name", &self.name)?;
        let plugin = super::tool_registry::native_tool(&self.id)
            .ok_or_else(|| format!("Tool {} is not registered", self.id))?;
        self.options.validate(&plugin.execution)?;
        validate_bindings(
            &format!("tool '{}'", self.id),
            &self.credential_bindings,
            credentials,
        )?;
        validate_freeform(
            "tool configuration",
            &Value::Object(to_json_map(&self.configuration)),
        )?;
        self.validate_implemented_contract()
    }

    pub(super) fn validate_implemented_contract(&self) -> Result<(), String> {
        match self.id.as_str() {
            "tool.context" => {
                require_exact_config_keys(self, &["authorityMode", "maximumBytes"])?;
                require_tool_project_scope(self, false)?;
                require_config_string(self, "authorityMode", "context_read")?;
                if !self.credential_bindings.is_empty() {
                    return Err("Context retrieval does not accept credentials".into());
                }
                require_config_u64(self, "maximumBytes", 256, 65536)
            }
            "tool.workspace_instructions" => {
                require_tool_project_scope(self, false)?;
                super::tool_loop::workspace_instructions::configuration(
                    &serde_json::to_value(&self.configuration).map_err(|e| e.to_string())?,
                )
                .map(|_| ())
            }
            "tool.skill" => {
                require_tool_project_scope(self, false)?;
                super::tool_loop::skills::configuration(
                    &serde_json::to_value(&self.configuration).map_err(|e| e.to_string())?,
                )
                .map(|_| ())
            }
            "tool.files.read" => {
                require_exact_config_keys(self, &["authorityMode", "effect", "maximumBytes"])?;
                require_tool_project_scope(self, false)?;
                require_config_string(self, "authorityMode", "project_files")?;
                require_config_string(self, "effect", "read")?;
                require_config_u64(self, "maximumBytes", 1, PROJECT_FILE_READ_MAXIMUM_BYTES_V1)
            }
            "tool.files.search" => {
                require_exact_config_keys(self, &["authorityMode", "effect", "maximumResults"])?;
                require_tool_project_scope(self, false)?;
                require_config_string(self, "authorityMode", "project_files")?;
                require_config_string(self, "effect", "search")?;
                require_config_u64(
                    self,
                    "maximumResults",
                    1,
                    PROJECT_FILE_SEARCH_MAXIMUM_RESULTS_V1,
                )
            }
            "tool.files.edit" => {
                require_exact_config_keys(
                    self,
                    &[
                        "authorityMode",
                        "effect",
                        "requiresApproval",
                        "maximumBytes",
                    ],
                )?;
                require_tool_project_scope(self, false)?;
                require_config_string(self, "authorityMode", "project_files")?;
                require_config_string(self, "effect", "write")?;
                require_config_bool(self, "requiresApproval", true)?;
                require_config_u64(self, "maximumBytes", 1, 1_048_576)
            }
            "tool.shell.host" => {
                require_exact_config_keys(
                    self,
                    &[
                        "authorityMode",
                        "requiresApproval",
                        "timeoutSeconds",
                        "maximumOutputBytes",
                    ],
                )?;
                require_tool_project_scope(self, false)?;
                require_config_string(self, "authorityMode", "host_shell")?;
                require_config_bool(self, "requiresApproval", true)?;
                require_config_u64(self, "timeoutSeconds", 1, 300)?;
                require_config_u64(self, "maximumOutputBytes", 1, 262_144)
            }
            "tool.python.host" => {
                require_exact_config_keys(
                    self,
                    &[
                        "authorityMode",
                        "requiresApproval",
                        "isolatedInterpreter",
                        "timeoutSeconds",
                        "maximumOutputBytes",
                    ],
                )?;
                require_tool_project_scope(self, false)?;
                require_config_string(self, "authorityMode", "host_python")?;
                require_config_bool(self, "requiresApproval", true)?;
                require_config_bool(self, "isolatedInterpreter", true)?;
                require_config_u64(self, "timeoutSeconds", 1, 300)?;
                require_config_u64(self, "maximumOutputBytes", 1, 262_144)
            }
            "tool.files.list" => {
                require_exact_config_keys(self, &["authorityMode", "effect", "maximumEntries"])?;
                require_tool_project_scope(self, false)?;
                require_config_string(self, "authorityMode", "project_files")?;
                require_config_string(self, "effect", "list")?;
                require_config_u64(
                    self,
                    "maximumEntries",
                    1,
                    PROJECT_FILE_LIST_MAXIMUM_ENTRIES_V1,
                )
            }
            "tool.files.grep" => {
                require_exact_config_keys(self, &["authorityMode", "effect", "maximumMatches"])?;
                require_tool_project_scope(self, false)?;
                require_config_string(self, "authorityMode", "project_files")?;
                require_config_string(self, "effect", "grep")?;
                require_config_u64(
                    self,
                    "maximumMatches",
                    1,
                    PROJECT_FILE_GREP_MAXIMUM_MATCHES_V1,
                )
            }
            "tool.files.write" => {
                require_exact_config_keys(
                    self,
                    &[
                        "authorityMode",
                        "effect",
                        "requiresApproval",
                        "maximumBytes",
                    ],
                )?;
                require_tool_project_scope(self, false)?;
                require_config_string(self, "authorityMode", "project_files")?;
                require_config_string(self, "effect", "write")?;
                require_config_bool(self, "requiresApproval", true)?;
                require_config_u64(self, "maximumBytes", 1, PROJECT_FILE_WRITE_MAXIMUM_BYTES_V1)
            }
            "tool.todo" => {
                require_exact_config_keys(self, &["authorityMode"])?;
                require_tool_project_scope(self, false)?;
                require_config_string(self, "authorityMode", "run_todo")
            }
            "tool.goal" => {
                require_exact_config_keys(self, &["authorityMode"])?;
                require_tool_project_scope(self, false)?;
                require_config_string(self, "authorityMode", "run_goal")
            }
            "tool.web_search" => {
                require_exact_config_keys(
                    self,
                    &[
                        "backend",
                        "credentialBackend",
                        "providerTier",
                        "maximumResults",
                        "requestTimeoutSeconds",
                        "maximumRetries",
                        "keylessFallback",
                        "keylessRescue",
                        "cacheEnabled",
                        "cacheTtlMinutes",
                        "freshnessValidation",
                        "freshnessMaximumAgeDays",
                        "freshnessBypassCache",
                        "searxngBaseUrl",
                        "providerBaseUrl",
                        "parallelSearchMode",
                        "xaiModel",
                        "xaiAllowedDomains",
                        "xaiExcludedDomains",
                        "deepseekBaseUrl",
                        "deepseekModel",
                        "deepseekMaximumOutputTokens",
                    ],
                )?;
                require_tool_project_scope(self, false)?;
                let backend = require_config_one_of(
                    self,
                    "backend",
                    &[
                        "automatic",
                        "keyless",
                        "duckduckgo",
                        "searxng",
                        "exa",
                        "parallel",
                        "firecrawl",
                        "tavily",
                        "brave",
                        "keenable",
                        "xai",
                        "deepseek",
                    ],
                )?;
                require_config_one_of(
                    self,
                    "credentialBackend",
                    &[
                        "exa",
                        "parallel",
                        "firecrawl",
                        "tavily",
                        "brave",
                        "keenable",
                        "xai",
                        "deepseek",
                    ],
                )?;
                let provider_tier =
                    require_config_one_of(self, "providerTier", &["automatic", "free", "paid"])?;
                require_config_u64(self, "maximumResults", 1, WEB_SEARCH_MAXIMUM_RESULTS_V1)?;
                require_config_u64(self, "requestTimeoutSeconds", 5, 120)?;
                require_config_u64(self, "maximumRetries", 0, 3)?;
                require_config_boolean(self, "keylessFallback")?;
                require_config_boolean(self, "keylessRescue")?;
                require_config_boolean(self, "cacheEnabled")?;
                require_config_u64(self, "cacheTtlMinutes", 1, 1_440)?;
                require_config_boolean(self, "freshnessValidation")?;
                require_config_u64(self, "freshnessMaximumAgeDays", 1, 365)?;
                require_config_boolean(self, "freshnessBypassCache")?;
                require_optional_search_url(self, "searxngBaseUrl", true)?;
                require_optional_search_url(self, "providerBaseUrl", true)?;
                require_config_one_of(
                    self,
                    "parallelSearchMode",
                    &["fast", "one-shot", "agentic"],
                )?;
                require_config_text(self, "xaiModel", 1, 256)?;
                require_search_domain_filters(self)?;
                require_optional_search_url(self, "deepseekBaseUrl", false)?;
                require_config_text(self, "deepseekModel", 1, 256)?;
                require_config_u64(self, "deepseekMaximumOutputTokens", 256, 16_384)?;
                let keyless_fallback = self.configuration["keylessFallback"]
                    .as_bool()
                    .expect("validated keylessFallback");
                let keyless_rescue = self.configuration["keylessRescue"]
                    .as_bool()
                    .expect("validated keylessRescue");
                if keyless_rescue && !keyless_fallback {
                    return Err(
                        "built-in tool 'tool.web_search' keylessRescue requires keylessFallback"
                            .into(),
                    );
                }
                if backend == "searxng"
                    && self.configuration["searxngBaseUrl"]
                        .as_str()
                        .is_none_or(|value| value.trim().is_empty())
                {
                    return Err(
                        "built-in tool 'tool.web_search' requires searxngBaseUrl when backend is searxng"
                            .into(),
                    );
                }
                if backend == "deepseek"
                    && self.configuration["deepseekBaseUrl"]
                        .as_str()
                        .is_none_or(|value| value.trim().is_empty())
                {
                    return Err(
                        "built-in tool 'tool.web_search' requires deepseekBaseUrl when backend is deepseek"
                            .into(),
                    );
                }
                if backend == "automatic" && provider_tier != "automatic" {
                    return Err(
                        "built-in tool 'tool.web_search' providerTier must be automatic when backend is automatic"
                            .into(),
                    );
                }
                if matches!(backend, "keyless" | "duckduckgo" | "searxng")
                    && provider_tier != "automatic"
                {
                    return Err(format!(
                        "built-in tool 'tool.web_search' providerTier must be automatic when backend is '{backend}'"
                    ));
                }
                if matches!(backend, "brave" | "xai" | "deepseek") && provider_tier == "free" {
                    return Err(format!(
                        "built-in tool 'tool.web_search' backend '{backend}' has no anonymous free tier"
                    ));
                }
                if self.credential_bindings.len() > 1
                    || self
                        .credential_bindings
                        .iter()
                        .any(|binding| binding.name != "api_key")
                {
                    return Err(
                        "built-in tool 'tool.web_search' accepts at most one credential binding named 'api_key'"
                            .into(),
                    );
                }
                let dual_tier_backend = matches!(
                    backend,
                    "exa" | "parallel" | "firecrawl" | "tavily" | "keenable"
                );
                let requires_key = matches!(backend, "brave" | "xai" | "deepseek")
                    || (dual_tier_backend && provider_tier == "paid");
                let forbids_key = matches!(backend, "keyless" | "duckduckgo" | "searxng")
                    || (dual_tier_backend && provider_tier == "free");
                if requires_key && self.credential_bindings.len() != 1 {
                    return Err(format!(
                        "built-in tool 'tool.web_search' requires one api_key credential binding for backend '{backend}'"
                    ));
                }
                if forbids_key && !self.credential_bindings.is_empty() {
                    return Err(format!(
                        "built-in tool 'tool.web_search' backend '{backend}' does not consume an api_key credential at the selected tier"
                    ));
                }
                Ok(())
            }
            "tool.web_fetch" | "tool.web_extract" => {
                let mut keys = vec!["maximumDownloadBytes", "maximumExtractBytes"];
                if let Some(value) = self.configuration.get("renderWhenNeeded") {
                    if !value.is_boolean() {
                        return Err("renderWhenNeeded must be boolean".into());
                    }
                    keys.push("renderWhenNeeded");
                }
                require_exact_config_keys(self, &keys)?;
                require_tool_project_scope(self, false)?;
                require_config_u64(
                    self,
                    "maximumDownloadBytes",
                    1,
                    WEB_FETCH_MAXIMUM_DOWNLOAD_BYTES_V1,
                )?;
                require_config_u64(
                    self,
                    "maximumExtractBytes",
                    1,
                    WEB_FETCH_MAXIMUM_EXTRACT_BYTES_V1,
                )
            }
            "tool.subagent" => {
                // Old Settings remain readable; only newly frozen Runs acquire
                // the inherited-tool contract. Existing Chat authority is fixed.
                let mut keys = vec!["authorityMode", "requiresApproval"];
                if self.configuration.contains_key("inheritParentTools") {
                    keys.push("inheritParentTools");
                }
                if self.configuration.contains_key("maximumDepth") {
                    keys.push("maximumDepth");
                }
                if self.configuration.contains_key("maximumChildren") {
                    keys.push("maximumChildren");
                }
                if self.configuration.contains_key("runInBackground") {
                    keys.push("runInBackground");
                }
                require_exact_config_keys(self, &keys)?;
                require_tool_project_scope(self, false)?;
                require_config_string(self, "authorityMode", "run_subagent")?;
                require_config_bool(self, "requiresApproval", true)?;
                if self.configuration.contains_key("inheritParentTools") {
                    require_config_bool(self, "inheritParentTools", true)?;
                }
                if self.configuration.contains_key("maximumDepth") {
                    require_config_u64(self, "maximumDepth", 0, 8)?;
                }
                if self.configuration.contains_key("maximumChildren") {
                    require_config_u64(self, "maximumChildren", 1, 256)?;
                }
                if self.configuration.contains_key("runInBackground") {
                    require_config_boolean(self, "runInBackground")?;
                }
                Ok(())
            }
            "tool.ask_user"
            | "tool.browse"
            | "tool.image.read"
            | "tool.screenshot"
            | "tool.shell.start"
            | "tool.python.start"
            | "tool.job.output"
            | "tool.job.input"
            | "tool.job.stop"
            | "tool.job.list"
            | "tool.job.keep"
            | "tool.job.release"
            | "tool.subagent_fork"
            | "tool.subagent_list"
            | "tool.subagent_message"
            | "tool.subagent_cancel"
            | "tool.subagent_codex"
            | "tool.subagent_claude_code"
            | "tool.telegram.notify" => {
                let manifest = super::tool_registry::native_tool(&self.id)
                    .ok_or_else(|| format!("missing native tool '{}'", self.id))?;
                require_tool_project_scope(self, manifest.requires_project)?;
                if self.configuration != manifest.configuration {
                    return Err(format!("invalid configuration for '{}'", self.id));
                }
                Ok(())
            }
            _ => Err(format!("built-in tool '{}' is not implemented", self.id)),
        }
    }
}

/// Lifecycle state recorded for a discovered or installed extension.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionStatusV2 {
    Discovered,
    Installed,
    Incompatible,
}

/// One trusted-extension record; discovery alone never enables it.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExtensionConfigurationV2 {
    pub id: String,
    pub name: String,
    pub version: String,
    pub status: ExtensionStatusV2,
    pub enabled: bool,
    pub trust_accepted: bool,
    pub manifest_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_point: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compatibility: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<String>,
    pub configuration: BTreeMap<String, Value>,
}

impl ExtensionConfigurationV2 {
    fn validate(&self) -> Result<(), String> {
        validate_stable_id("extension id", &self.id)?;
        validate_label("extension name", &self.name)?;
        validate_nonempty("extension version", &self.version)?;
        validate_nonempty("extension manifest path", &self.manifest_path)?;
        if self.enabled && (self.status != ExtensionStatusV2::Installed || !self.trust_accepted) {
            return Err(format!(
                "extension '{}' has invalid enabled legacy metadata: verified installation and explicit trust metadata are required, and this build does not provide extension enablement or execution",
                self.id
            ));
        }
        if self.trust_accepted && self.status != ExtensionStatusV2::Installed {
            return Err(format!(
                "extension '{}' can accept trust only after verified installation",
                self.id
            ));
        }
        if let Some(entry_point) = self.entry_point.as_deref() {
            validate_nonempty("extension entry point", entry_point)?;
        }
        if let Some(hash) = self.content_hash.as_deref() {
            validate_sha256("extension content hash", hash)?;
        }
        validate_optional_text("extension compatibility", self.compatibility.as_deref())?;
        validate_optional_text("extension provenance", self.provenance.as_deref())?;
        validate_freeform(
            "extension configuration",
            &Value::Object(to_json_map(&self.configuration)),
        )
    }
}

/// Protects core-owned extension lifecycle facts from the generic full-document
/// Settings command. Discovery may add inert records, but only dedicated native
/// commands may register or remove an installed identity.
pub(crate) fn validate_extension_lifecycle_update(
    previous: &SettingsConfigurationV2,
    next: &SettingsConfigurationV2,
) -> Result<(), String> {
    let previous_by_id = previous
        .extensions
        .iter()
        .map(|extension| (extension.id.as_str(), extension))
        .collect::<BTreeMap<_, _>>();
    let next_by_id = next
        .extensions
        .iter()
        .map(|extension| (extension.id.as_str(), extension))
        .collect::<BTreeMap<_, _>>();

    for extension in &next.extensions {
        let Some(prior) = previous_by_id.get(extension.id.as_str()) else {
            if extension.status == ExtensionStatusV2::Installed {
                return Err(format!(
                    "extension '{}' cannot fabricate installation through generic Settings; discover and register it with the dedicated command",
                    extension.id
                ));
            }
            continue;
        };
        if prior.status != extension.status {
            return Err(format!(
                "extension '{}' lifecycle status can change only through a dedicated extension command",
                extension.id
            ));
        }
        if !prior.enabled && extension.enabled {
            return Err(format!(
                "extension '{}' cannot be enabled through generic Settings; extension enablement and execution are unavailable in this build",
                extension.id
            ));
        }
        if prior.version != extension.version
            || prior.manifest_path != extension.manifest_path
            || prior.entry_point != extension.entry_point
            || prior.content_hash != extension.content_hash
            || prior.compatibility != extension.compatibility
            || prior.provenance != extension.provenance
            || protected_extension_facts(prior) != protected_extension_facts(extension)
        {
            return Err(format!(
                "extension '{}' immutable discovery/installation facts can change only after a fresh native inspection",
                extension.id
            ));
        }
    }

    for extension in &previous.extensions {
        if extension.status == ExtensionStatusV2::Installed
            && !next_by_id.contains_key(extension.id.as_str())
        {
            return Err(format!(
                "installed extension '{}' cannot be removed through generic Settings",
                extension.id
            ));
        }
    }
    Ok(())
}

fn protected_extension_facts(extension: &ExtensionConfigurationV2) -> BTreeMap<&str, &Value> {
    const PROTECTED_KEYS: [&str; 12] = [
        "aworkitVersionRequirement",
        "contentHashScope",
        "contributionCount",
        "dependencyCount",
        "entryPointContentHash",
        "entryPointIdentity",
        "inspectionMode",
        "installationState",
        "installedForAworkitVersion",
        "integrityState",
        "manifestContentHash",
        "pluginProtocolVersion",
    ];
    PROTECTED_KEYS
        .into_iter()
        .filter_map(|key| extension.configuration.get(key).map(|value| (key, value)))
        .collect()
}

/// One configured MCP server.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpServerConfigurationV2 {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<super::tool_registry::discovery::ToolPluginPin>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<super::tool_registry::McpToolConfiguration>,
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub auto_connect: bool,
    pub transport: IntegrationTransportV2,
}

impl McpServerConfigurationV2 {
    fn validate(&self, credentials: &BTreeMap<String, BTreeSet<String>>) -> Result<(), String> {
        validate_stable_id("MCP server id", &self.id)?;
        validate_label("MCP server name", &self.name)?;
        super::tool_registry::validate_mcp_catalog(&self.tools)?;
        if self.auto_connect {
            return Err(format!(
                "MCP server '{}' cannot connect at launch because this build implements only explicit one-shot Discover and Test sessions",
                self.id
            ));
        }
        self.transport
            .validate(&format!("MCP server '{}'", self.id), credentials)
    }
}

/// Secret-safe HTTP or standard-I/O connection configuration.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "transport", rename_all = "snake_case", deny_unknown_fields)]
pub enum IntegrationTransportV2 {
    Http {
        url: String,
        headers: Vec<NamedCredentialBindingV2>,
    },
    Stdio {
        command: String,
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        env: Vec<NamedCredentialBindingV2>,
        /// Non-secret environment values for the server process.
        ///
        /// MCP servers routinely need plain configuration in their environment
        /// (`JAVA_HOME`, a tool path, a schema-profile flag). The child is
        /// spawned with `env_clear()` and only a fixed OS allowlist, so without
        /// this a stock server cannot be configured at all. Values are visible
        /// to the user and are never stored in the credential vault; secrets
        /// still belong in `env` bindings.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        environment: BTreeMap<String, String>,
    },
}

impl IntegrationTransportV2 {
    fn validate(
        &self,
        owner: &str,
        credentials: &BTreeMap<String, BTreeSet<String>>,
    ) -> Result<(), String> {
        match self {
            Self::Http { url, headers } => {
                validate_http_url(&format!("{owner} URL"), url)?;
                validate_bindings(owner, headers, credentials)
            }
            Self::Stdio {
                command,
                args,
                cwd,
                env,
                environment,
            } => {
                validate_nonempty(&format!("{owner} command"), command)?;
                if args.len() > MAX_ARGUMENTS {
                    return Err(format!(
                        "{owner} exceeds the {MAX_ARGUMENTS} argument limit"
                    ));
                }
                for argument in args {
                    validate_bounded_text(&format!("{owner} argument"), argument)?;
                }
                validate_optional_text(&format!("{owner} working directory"), cwd.as_deref())?;
                validate_public_environment(owner, environment, env)?;
                validate_bindings(owner, env, credentials)
            }
        }
    }
}

fn transport_bindings(transport: &IntegrationTransportV2) -> &[NamedCredentialBindingV2] {
    match transport {
        IntegrationTransportV2::Http { headers, .. } => headers,
        IntegrationTransportV2::Stdio { env, .. } => env,
    }
}

fn validate_mcp_transport_targets(
    server_id: &str,
    transport: &IntegrationTransportV2,
) -> Result<(), String> {
    let owner = format!("MCP server '{server_id}'");
    match transport {
        IntegrationTransportV2::Http { headers, .. } => {
            validate_http_credential_targets(&owner, headers, true)
        }
        IntegrationTransportV2::Stdio {
            command, env, cwd, ..
        } => {
            if cwd
                .as_ref()
                .is_some_and(|path| !absolute_in_any_platform(Path::new(path)))
            {
                return Err(format!(
                    "{owner} working directory must be absolute when configured"
                ));
            }
            if !launchable_mcp_command(Path::new(unquote_runtime_path(command))) {
                return Err(format!(
                    "{owner} STDIO executable must be absolute or one bare command name from PATH for the installed MCP adapter"
                ));
            }
            validate_environment_credential_targets(&owner, env.iter())
        }
    }
}

/// A quoted executable path is a common, harmless Windows shell copy/paste.
fn unquote_runtime_path(value: &str) -> &str {
    let trimmed = value.trim();
    if trimmed.len() >= 2
        && matches!(trimmed.as_bytes()[0], b'\'' | b'"')
        && trimmed.as_bytes()[0] == *trimmed.as_bytes().last().expect("length checked")
    {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    }
}

/// Absolute in any supported configuration: a POSIX root, a drive root or a
/// Windows rooted/UNC (including `\\?\extended`) form. A saved configuration
/// may have been authored on another platform, so both styles validate on
/// every platform and the host resolves what it understands at launch.
pub(crate) fn absolute_in_any_platform(value: &Path) -> bool {
    let text = value.to_string_lossy();
    if text.starts_with('/') || text.starts_with('\\') {
        return true;
    }
    let bytes = text.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

fn launchable_mcp_command(path: &Path) -> bool {
    absolute_in_any_platform(path)
        || path.components().count() == 1
            && matches!(path.components().next(), Some(Component::Normal(_)))
}

fn validate_external_agent_transport_targets(
    agent: &ExternalAgentConfigurationV2,
) -> Result<(), String> {
    let owner = format!("external agent '{}'", agent.id);
    match &agent.connection {
        IntegrationTransportV2::Http { headers, .. } => {
            validate_http_credential_targets(&owner, headers, false)?;
            validate_environment_credential_targets(&owner, agent.credential_bindings.iter())
        }
        IntegrationTransportV2::Stdio {
            command,
            args,
            cwd,
            env,
            environment: _,
        } => {
            let binding_count = env
                .len()
                .checked_add(agent.credential_bindings.len())
                .ok_or_else(|| format!("{owner} environment binding count overflowed"))?;
            if binding_count > MAX_BINDINGS {
                return Err(format!(
                    "{owner} environment exceeds the {MAX_BINDINGS}-binding limit across connection.env and credentialBindings"
                ));
            }
            validate_environment_credential_targets(
                &owner,
                env.iter().chain(agent.credential_bindings.iter()),
            )?;
            if agent.adapter == "codex_app_server" {
                validate_codex_app_server_stdio_contract(&owner, command, args, cwd.as_deref())?;
            }
            Ok(())
        }
    }
}

fn validate_codex_app_server_stdio_contract(
    owner: &str,
    command: &str,
    args: &[String],
    cwd: Option<&str>,
) -> Result<(), String> {
    if args.first().map(String::as_str) != Some("app-server") {
        return Err(format!(
            "{owner} arguments must begin with the explicit 'app-server' subcommand"
        ));
    }
    if uses_non_stdio_listener(args) {
        return Err(format!(
            "{owner} supports only --listen stdio or --listen stdio://"
        ));
    }
    let path = Path::new(command);
    let mut components = path.components();
    let bare_path_command =
        matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none();
    if !absolute_in_any_platform(path) && !bare_path_command {
        return Err(format!(
            "{owner} executable must be absolute or one bare command name from PATH"
        ));
    }
    if let Some(cwd) = cwd
        && !absolute_in_any_platform(Path::new(cwd))
    {
        return Err(format!(
            "{owner} working directory must be absolute when configured"
        ));
    }
    Ok(())
}

fn uses_non_stdio_listener(arguments: &[String]) -> bool {
    arguments
        .windows(2)
        .any(|pair| pair[0] == "--listen" && pair[1] != "stdio://" && pair[1] != "stdio")
        || arguments.iter().any(|argument| {
            argument
                .strip_prefix("--listen=")
                .is_some_and(|transport| transport != "stdio://" && transport != "stdio")
        })
}

fn validate_http_credential_targets(
    owner: &str,
    bindings: &[NamedCredentialBindingV2],
    reject_mcp_reserved_headers: bool,
) -> Result<(), String> {
    let mut names = BTreeSet::new();
    for binding in bindings {
        if !valid_http_credential_target(&binding.name) {
            return Err(format!(
                "{owner} HTTP credential target '{}' must be at most 128 ASCII letters, digits, hyphens, or underscores",
                binding.name
            ));
        }
        if reject_mcp_reserved_headers && reserved_mcp_header_name(&binding.name) {
            return Err(format!(
                "{owner} HTTP credential target '{}' is reserved by the native MCP transport",
                binding.name
            ));
        }
        if !names.insert(binding.name.to_ascii_lowercase()) {
            return Err(format!(
                "{owner} HTTP credential target '{}' is configured more than once (header names are case-insensitive)",
                binding.name
            ));
        }
    }
    Ok(())
}

/// Bounds for non-secret environment values handed to a STDIO MCP server.
const MAX_PUBLIC_ENVIRONMENT_ENTRIES: usize = 64;
const MAX_PUBLIC_ENVIRONMENT_VALUE_BYTES: usize = 4096;

/// Validates the non-secret environment map of a STDIO transport.
///
/// These values reach the child process verbatim, so they are bounded like
/// other configuration text and may not shadow a credential binding: a silent
/// precedence rule would let one field mask the other.
pub(crate) fn validate_public_environment(
    owner: &str,
    environment: &BTreeMap<String, String>,
    secret_bindings: &[NamedCredentialBindingV2],
) -> Result<(), String> {
    if environment.len() > MAX_PUBLIC_ENVIRONMENT_ENTRIES {
        return Err(format!(
            "{owner} environment exceeds the {MAX_PUBLIC_ENVIRONMENT_ENTRIES}-entry limit"
        ));
    }
    let secret_names = secret_bindings
        .iter()
        .map(|binding| binding.name.to_ascii_lowercase())
        .collect::<BTreeSet<_>>();
    for (name, value) in environment {
        if !valid_environment_credential_target(name) {
            return Err(format!(
                "{owner} environment name '{name}' must be at most 128 ASCII letters, digits, or underscores"
            ));
        }
        if value.len() > MAX_PUBLIC_ENVIRONMENT_VALUE_BYTES || value.contains('\0') {
            return Err(format!(
                "{owner} environment value for '{name}' must be at most {MAX_PUBLIC_ENVIRONMENT_VALUE_BYTES} bytes and contain no NUL"
            ));
        }
        if secret_names.contains(&name.to_ascii_lowercase()) {
            return Err(format!(
                "{owner} environment name '{name}' is also a credential binding; configure each name in exactly one place"
            ));
        }
    }
    Ok(())
}

fn validate_environment_credential_targets<'a>(
    owner: &str,
    bindings: impl IntoIterator<Item = &'a NamedCredentialBindingV2>,
) -> Result<(), String> {
    let mut names = BTreeSet::new();
    for binding in bindings {
        if !valid_environment_credential_target(&binding.name) {
            return Err(format!(
                "{owner} environment credential target '{}' must be at most 128 ASCII letters, digits, or underscores",
                binding.name
            ));
        }
        if !names.insert(binding.name.to_ascii_lowercase()) {
            return Err(format!(
                "{owner} environment credential target '{}' is configured more than once (names are compared case-insensitively for cross-platform portability)",
                binding.name
            ));
        }
    }
    Ok(())
}

fn valid_http_credential_target(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn valid_environment_credential_target(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn reserved_mcp_header_name(value: &str) -> bool {
    let name = value.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "accept"
            | "connection"
            | "content-length"
            | "content-type"
            | "expect"
            | "host"
            | "proxy-authorization"
            | "transfer-encoding"
            | "upgrade"
            | "mcp-session-id"
            | "mcp-protocol-version"
            | "last-event-id"
            | "mcp-method"
            | "mcp-name"
    ) || name.starts_with("mcp-param-")
}

/// Lifecycle features honestly advertised by an external-agent adapter.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExternalAgentCapabilitiesV2 {
    pub progress: bool,
    pub continuation: bool,
    pub cancellation: bool,
    pub approvals: bool,
}

/// Non-interactive permission policy fixed for every delegation from one
/// external-agent target.
///
/// The variants are the products' own vocabulary: an absent value means the
/// adapter's safe default rather than a value Aworkit invented.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ExternalAgentPermissionModeV2 {
    /// Codex: never ask for approval; the native sandbox still applies.
    Never,
    /// Codex: route permission requests through Codex automatic review.
    ApproveForMe,
    /// Codex: skip approval and sandbox enforcement. Explicitly selected only.
    DangerouslyBypassApprovalsAndSandbox,
    /// Claude Code: deny anything not already authorized instead of prompting.
    DontAsk,
    /// Claude Code: accept file edits; remaining prompts are denied.
    AcceptEdits,
    /// Claude Code: let the product's classifier decide each request.
    Auto,
    /// Claude Code: plan only; execution approval is denied.
    Plan,
    /// Claude Code: bypass permission checks. Explicitly selected only.
    BypassPermissions,
}

impl ExternalAgentPermissionModeV2 {
    /// The exact stable wire value, matching the adapter's own vocabulary.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Never => "never",
            Self::ApproveForMe => "approveForMe",
            Self::DangerouslyBypassApprovalsAndSandbox => "dangerouslyBypassApprovalsAndSandbox",
            Self::DontAsk => "dontAsk",
            Self::AcceptEdits => "acceptEdits",
            Self::Auto => "auto",
            Self::Plan => "plan",
            Self::BypassPermissions => "bypassPermissions",
        }
    }

    /// Whether the installed adapter can express this mode.
    #[must_use]
    pub fn supported_by(self, adapter: &str) -> bool {
        match adapter {
            "codex_app_server" => matches!(
                self,
                Self::Never | Self::ApproveForMe | Self::DangerouslyBypassApprovalsAndSandbox
            ),
            "claude_code" => matches!(
                self,
                Self::DontAsk
                    | Self::AcceptEdits
                    | Self::Auto
                    | Self::Plan
                    | Self::BypassPermissions
            ),
            _ => false,
        }
    }
}

/// Reasoning efforts an external-agent target may fix for its delegations.
pub const EXTERNAL_AGENT_REASONING_EFFORTS: &[&str] =
    &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Reasoning efforts the Claude Code CLI accepts.
const CLAUDE_REASONING_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// One configured external-agent target such as Codex App Server or ACP.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExternalAgentConfigurationV2 {
    pub id: String,
    pub name: String,
    pub adapter: String,
    pub enabled: bool,
    pub connection: IntegrationTransportV2,
    pub credential_bindings: Vec<NamedCredentialBindingV2>,
    pub mcp_server_ids: Vec<String>,
    pub capabilities: ExternalAgentCapabilitiesV2,
    pub configuration: BTreeMap<String, Value>,
    /// Fixed non-interactive permission policy. Absent means the adapter's own
    /// safe default, which is how a document saved before this field existed
    /// keeps working.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<ExternalAgentPermissionModeV2>,
    /// Model fixed for every delegation from this target. Absent leaves native
    /// product model selection in force.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Reasoning effort fixed for every delegation from this target. Absent
    /// leaves native product selection in force.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

impl ExternalAgentConfigurationV2 {
    fn validate(
        &self,
        credentials: &BTreeMap<String, BTreeSet<String>>,
        mcp_servers: &BTreeSet<String>,
    ) -> Result<(), String> {
        validate_stable_id("external-agent id", &self.id)?;
        validate_label("external-agent name", &self.name)?;
        validate_symbol("external-agent adapter", &self.adapter)?;
        self.connection
            .validate(&format!("external agent '{}'", self.id), credentials)?;
        validate_bindings(
            &format!("external agent '{}'", self.id),
            &self.credential_bindings,
            credentials,
        )?;
        let ids = unique_ids(
            "external-agent MCP server reference",
            self.mcp_server_ids.iter().map(String::as_str),
        )?;
        for id in ids {
            if !mcp_servers.contains(&id) {
                return Err(format!(
                    "external agent '{}' references unknown MCP server '{}'",
                    self.id, id
                ));
            }
        }
        validate_freeform(
            "external-agent configuration",
            &Value::Object(to_json_map(&self.configuration)),
        )?;
        if let Some(mode) = self.permission_mode {
            if !mode.supported_by(&self.adapter) {
                return Err(format!(
                    "external agent '{}' selects permission mode '{}', which adapter '{}' cannot express",
                    self.id,
                    mode.as_str(),
                    self.adapter
                ));
            }
        }
        if let Some(model) = self.model.as_deref() {
            if model.trim().is_empty() || model.len() > 256 || model.contains('\0') {
                return Err(format!(
                    "external agent '{}' model must be a non-empty name of at most 256 characters",
                    self.id
                ));
            }
        }
        if let Some(effort) = self.reasoning_effort.as_deref() {
            if !EXTERNAL_AGENT_REASONING_EFFORTS.contains(&effort) {
                return Err(format!(
                    "external agent '{}' reasoning effort '{}' is not a known effort",
                    self.id, effort
                ));
            }
            if self.adapter == "claude_code" && !CLAUDE_REASONING_EFFORTS.contains(&effort) {
                return Err(format!(
                    "external agent '{}' reasoning effort '{}' is not accepted by the installed Claude Code adapter",
                    self.id, effort
                ));
            }
        }
        Ok(())
    }
}

/// Desktop integration preferences the shell needs when acting on a file.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DesktopConfigurationV2 {
    /// Command that opens a file in the user's editor, for example `code` or an
    /// absolute executable path. Absent means the operating system's default
    /// application for the file's format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor: Option<String>,
}

/// Local and Git-portable history behavior.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DataConfigurationV2 {
    pub portable_history_enabled: bool,
    pub detailed_capture_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detailed_capture_retention_days: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_history_retention_days: Option<u32>,
    pub portable_directory: String,
}

impl Default for DataConfigurationV2 {
    fn default() -> Self {
        Self {
            portable_history_enabled: false,
            detailed_capture_enabled: false,
            detailed_capture_retention_days: None,
            local_history_retention_days: None,
            portable_directory: ".aworkit/sessions".into(),
        }
    }
}

impl DataConfigurationV2 {
    fn validate(&self) -> Result<(), String> {
        if self.portable_history_enabled {
            return Err(
                "portable Chat history is not composed in this build; local SQLite remains the only active history backend"
                    .into(),
            );
        }
        if self.detailed_capture_enabled
            || self.detailed_capture_retention_days.is_some()
            || self.local_history_retention_days.is_some()
        {
            return Err(
                "detailed capture and retention policies are not composed in this build and must remain disabled"
                    .into(),
            );
        }
        validate_nonempty("portable session directory", &self.portable_directory)?;
        if self.portable_directory.starts_with('/')
            || self.portable_directory.starts_with('\\')
            || self.portable_directory.split('/').any(|part| part == "..")
        {
            return Err("portable session directory must be a project-relative path".into());
        }
        Ok(())
    }
}

/// Supported project workspace categories.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceKindV2 {
    LocalDirectory,
    GitWorktree,
    ContainerMount,
    Remote,
}

/// Resolved project workspace location.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceConfigurationV2 {
    pub kind: WorkspaceKindV2,
    pub location: String,
}

/// One selectable Aworkit project and workspace.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectConfigurationV2 {
    pub id: String,
    pub name: String,
    pub workspace: WorkspaceConfigurationV2,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_workflow_id: Option<String>,
    pub portable_history_enabled: bool,
}

impl ProjectConfigurationV2 {
    fn validate(&self) -> Result<(), String> {
        validate_stable_id("project id", &self.id)?;
        validate_label("project name", &self.name)?;
        validate_nonempty("project workspace location", &self.workspace.location)?;
        validate_optional_stable_id("default workflow id", self.default_workflow_id.as_deref())?;
        if self.portable_history_enabled {
            return Err(format!(
                "project '{}' cannot enable portable history because this build uses only local SQLite Chat history",
                self.id
            ));
        }
        Ok(())
    }
}

/// Desktop color mode.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AppearanceModeV2 {
    #[default]
    System,
    Light,
    Dark,
}

/// Desktop appearance settings.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AppearanceConfigurationV2 {
    pub mode: AppearanceModeV2,
    pub font_scale: f64,
}

impl Default for AppearanceConfigurationV2 {
    fn default() -> Self {
        Self {
            mode: AppearanceModeV2::System,
            font_scale: 1.0,
        }
    }
}

impl AppearanceConfigurationV2 {
    fn validate(&self) -> Result<(), String> {
        if !self.font_scale.is_finite() || !(0.75..=2.0).contains(&self.font_scale) {
            return Err("appearance fontScale must be between 0.75 and 2.0".into());
        }
        Ok(())
    }
}

/// The last Chat selections reused when a new Chat is created.
///
/// Every field is optional: a document written before this section existed, or
/// after clearing a selection, remembers nothing and falls back to the
/// configured approval default and the library default workflow.
#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChatDefaultsConfigurationV2 {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<super::approvals::ApprovalMode>,
}

impl ChatDefaultsConfigurationV2 {
    fn validate(&self) -> Result<(), String> {
        validate_optional_stable_id("remembered workflow id", self.workflow_id.as_deref())?;
        validate_optional_stable_id("remembered project id", self.project_id.as_deref())?;
        Ok(())
    }
}

/// Persisted desktop window placement and panel separator layout.
///
/// `x`/`y` are the outer window frame origin in physical pixels, exactly as the
/// operating system reports it, and are restored as the frame origin. `width`
/// and `height` are the size the restore applies, in physical pixels: the Win32
/// outer rectangle on Windows and the client size on the platforms whose
/// `set_size` takes a client size. Capturing exactly what restore applies keeps
/// the round trip a bijection, so a framed window never drifts smaller or
/// larger on every restart. Panel
/// separators are persisted separately because they are logical, not physical.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LayoutConfigurationV2 {
    /// Reopen maximized while retaining the last normal outer frame.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub maximized: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_pane_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inspector_pane_width: Option<u32>,
    /// Device pixel ratio the persisted frame was captured at. The frame itself
    /// is physical, so it is re-seated unchanged; the ratio records which display
    /// produced the placement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale_factor: Option<f64>,
}

/// Global presentation preference for delegated-subagent conversation tabs.
///
/// This is a user preference, never part of a Chat's frozen tool contract: it
/// decides only whether Aworkit may open a new child's tab in the background
/// and whether it may close a settled child's inactive tab.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubagentViewPreferenceV1 {
    /// Open a newly created child's tab in the background without focusing it.
    #[serde(default = "default_subagent_auto_open")]
    pub auto_open: bool,
    /// Close a terminal child's tab when it is open and not the active tab.
    #[serde(default)]
    pub auto_close: bool,
}

/// A new child is worth surfacing; focus stays wherever the user left it.
fn default_subagent_auto_open() -> bool {
    true
}

impl Default for SubagentViewPreferenceV1 {
    fn default() -> Self {
        Self {
            auto_open: true,
            auto_close: false,
        }
    }
}

impl LayoutConfigurationV2 {
    /// Validate native measurements before staging or persisting them.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(x) = self.x
            && x.unsigned_abs() > MAXIMUM_WINDOW_COORDINATE_V2.unsigned_abs()
        {
            return Err(format!(
                "layout x must be within {MAXIMUM_WINDOW_COORDINATE_V2} pixels"
            ));
        }
        if let Some(y) = self.y
            && y.unsigned_abs() > MAXIMUM_WINDOW_COORDINATE_V2.unsigned_abs()
        {
            return Err(format!(
                "layout y must be within {MAXIMUM_WINDOW_COORDINATE_V2} pixels"
            ));
        }
        for (label, value) in [("width", self.width), ("height", self.height)] {
            if let Some(value) = value
                && !(1..=MAXIMUM_WINDOW_DIMENSION_V2).contains(&value)
            {
                return Err(format!(
                    "layout {label} must be between 1 and {MAXIMUM_WINDOW_DIMENSION_V2} pixels"
                ));
            }
        }
        for (label, value) in [
            ("historyPaneWidth", self.history_pane_width),
            ("inspectorPaneWidth", self.inspector_pane_width),
        ] {
            if let Some(value) = value
                && !(1..=MAXIMUM_PANE_WIDTH_V2).contains(&value)
            {
                return Err(format!(
                    "layout {label} must be between 1 and {MAXIMUM_PANE_WIDTH_V2} pixels"
                ));
            }
        }
        if let Some(scale) = self.scale_factor
            && (!scale.is_finite()
                || !(MINIMUM_SCALE_FACTOR_V2..=MAXIMUM_SCALE_FACTOR_V2).contains(&scale))
        {
            return Err(format!(
                "layout scaleFactor must be between {MINIMUM_SCALE_FACTOR_V2} and {MAXIMUM_SCALE_FACTOR_V2}"
            ));
        }
        Ok(())
    }
}

pub(crate) fn standard_model_tiers() -> Vec<ModelTierConfigurationV2> {
    STANDARD_TIERS
        .iter()
        .map(|(id, name)| ModelTierConfigurationV2 {
            id: (*id).into(),
            name: (*name).into(),
            kind: ModelTierKindV2::Standard,
            resolution: ModelTierResolutionV2::Unconfigured,
        })
        .collect()
}

fn default_builtin_tools() -> Vec<BuiltInToolConfigurationV2> {
    super::tool_registry::native_defaults()
}

pub(crate) fn web_search_default_configuration() -> BTreeMap<String, Value> {
    super::tool_registry::native_tool("tool.web_search")
        .expect("installed web search tool")
        .configuration
        .clone()
}

fn validate_tiers(
    tiers: &[ModelTierConfigurationV2],
    models: &BTreeSet<(String, String)>,
) -> Result<(), String> {
    let mut ids = BTreeSet::new();
    for tier in tiers {
        validate_tier_id(&tier.id)?;
        validate_label("model tier name", &tier.name)?;
        if !ids.insert(tier.id.clone()) {
            return Err(format!("duplicate model tier id '{}'", tier.id));
        }
        let is_standard = STANDARD_TIERS.iter().any(|(id, _)| *id == tier.id);
        if is_standard != (tier.kind == ModelTierKindV2::Standard) {
            return Err(format!(
                "model tier '{}' has the wrong standard/custom kind",
                tier.id
            ));
        }
        match &tier.resolution {
            ModelTierResolutionV2::Unconfigured => {}
            ModelTierResolutionV2::Exact { target } => {
                validate_model_target(&tier.id, target, models)?;
            }
            ModelTierResolutionV2::Fallback { targets } => {
                validate_tier_targets(&tier.id, targets, models)?;
                if targets.len() < 2 {
                    return Err(format!(
                        "model tier '{}' fallback strategy requires at least two targets",
                        tier.id
                    ));
                }
            }
            ModelTierResolutionV2::Policy { candidates, .. } => {
                validate_tier_targets(&tier.id, candidates, models)?;
                if candidates.is_empty() {
                    return Err(format!(
                        "model tier '{}' policy requires at least one candidate",
                        tier.id
                    ));
                }
            }
        }
    }
    for (standard, _) in STANDARD_TIERS {
        if !ids.contains(standard) {
            return Err(format!(
                "standard model tier '{standard}' must always be present"
            ));
        }
    }
    Ok(())
}

fn validate_tier_targets(
    tier_id: &str,
    targets: &[ModelTargetV2],
    models: &BTreeSet<(String, String)>,
) -> Result<(), String> {
    if targets.len() > MAX_COLLECTION_ITEMS {
        return Err(format!("model tier '{tier_id}' has too many targets"));
    }
    let mut seen = BTreeSet::new();
    for target in targets {
        validate_model_target(tier_id, target, models)?;
        if !seen.insert(target.clone()) {
            return Err(format!(
                "model tier '{tier_id}' contains duplicate target '{}:{}'",
                target.provider_id, target.model_id
            ));
        }
    }
    Ok(())
}

fn validate_model_target(
    tier_id: &str,
    target: &ModelTargetV2,
    models: &BTreeSet<(String, String)>,
) -> Result<(), String> {
    validate_stable_id("model target provider id", &target.provider_id)?;
    validate_stable_id("model target model id", &target.model_id)?;
    if !models.contains(&(target.provider_id.clone(), target.model_id.clone())) {
        return Err(format!(
            "model tier '{tier_id}' references unknown model '{}:{}'",
            target.provider_id, target.model_id
        ));
    }
    Ok(())
}

fn validate_bindings(
    owner: &str,
    bindings: &[NamedCredentialBindingV2],
    credentials: &BTreeMap<String, BTreeSet<String>>,
) -> Result<(), String> {
    if bindings.len() > MAX_BINDINGS {
        return Err(format!(
            "{owner} exceeds the {MAX_BINDINGS} credential-binding limit"
        ));
    }
    let mut names = BTreeSet::new();
    for binding in bindings {
        binding.validate(owner, credentials)?;
        if !names.insert(binding.name.clone()) {
            return Err(format!(
                "{owner} contains duplicate credential binding name '{}'",
                binding.name
            ));
        }
    }
    Ok(())
}

fn require_tool_project_scope(
    tool: &BuiltInToolConfigurationV2,
    expected: bool,
) -> Result<(), String> {
    if tool.requires_project == expected {
        Ok(())
    } else {
        Err(format!(
            "built-in tool '{}' requiresProject must be {expected}",
            tool.id
        ))
    }
}

fn require_exact_config_keys(
    tool: &BuiltInToolConfigurationV2,
    expected: &[&str],
) -> Result<(), String> {
    let actual = tool
        .configuration
        .keys()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    let expected = expected.iter().copied().collect::<BTreeSet<_>>();
    if actual == expected {
        Ok(())
    } else {
        Err(format!(
            "built-in tool '{}' configuration must contain exactly the installed adapter fields",
            tool.id
        ))
    }
}

fn require_config_string(
    tool: &BuiltInToolConfigurationV2,
    field: &str,
    expected: &str,
) -> Result<(), String> {
    if tool.configuration.get(field).and_then(Value::as_str) == Some(expected) {
        Ok(())
    } else {
        Err(format!(
            "built-in tool '{}' configuration.{field} must be '{expected}'",
            tool.id
        ))
    }
}

fn require_config_one_of<'a>(
    tool: &BuiltInToolConfigurationV2,
    field: &str,
    expected: &'a [&str],
) -> Result<&'a str, String> {
    let Some(value) = tool.configuration.get(field).and_then(Value::as_str) else {
        return Err(format!(
            "built-in tool '{}' configuration.{field} must be one of {}",
            tool.id,
            expected.join(", ")
        ));
    };
    expected
        .iter()
        .copied()
        .find(|candidate| *candidate == value)
        .ok_or_else(|| {
            format!(
                "built-in tool '{}' configuration.{field} must be one of {}",
                tool.id,
                expected.join(", ")
            )
        })
}

fn require_config_boolean(tool: &BuiltInToolConfigurationV2, field: &str) -> Result<(), String> {
    if tool.configuration.get(field).is_some_and(Value::is_boolean) {
        Ok(())
    } else {
        Err(format!(
            "built-in tool '{}' configuration.{field} must be a boolean",
            tool.id
        ))
    }
}

fn require_config_text(
    tool: &BuiltInToolConfigurationV2,
    field: &str,
    minimum: usize,
    maximum: usize,
) -> Result<(), String> {
    if tool
        .configuration
        .get(field)
        .and_then(Value::as_str)
        .is_some_and(|value| {
            value.trim().len() >= minimum
                && value.len() <= maximum
                && !value.contains(['\0', '\r', '\n'])
        })
    {
        Ok(())
    } else {
        Err(format!(
            "built-in tool '{}' configuration.{field} must contain {minimum} through {maximum} safe text bytes",
            tool.id
        ))
    }
}

fn require_optional_search_url(
    tool: &BuiltInToolConfigurationV2,
    field: &str,
    allow_loopback_http: bool,
) -> Result<(), String> {
    let value = tool
        .configuration
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| {
            format!(
                "built-in tool '{}' configuration.{field} must be a URL string",
                tool.id
            )
        })?;
    if value.trim().is_empty() {
        return Ok(());
    }
    validate_http_url(field, value)?;
    let url = Url::parse(value).map_err(|_| format!("{field} is invalid"))?;
    let loopback = url
        .host_str()
        .is_some_and(|host| matches!(host, "localhost" | "127.0.0.1" | "::1"));
    if url.scheme() == "https" || (allow_loopback_http && url.scheme() == "http" && loopback) {
        Ok(())
    } else {
        Err(format!(
            "built-in tool '{}' configuration.{field} must use HTTPS{}",
            tool.id,
            if allow_loopback_http {
                " or loopback HTTP"
            } else {
                ""
            }
        ))
    }
}

fn require_search_domain_filters(tool: &BuiltInToolConfigurationV2) -> Result<(), String> {
    fn read<'a>(tool: &'a BuiltInToolConfigurationV2, field: &str) -> Result<Vec<&'a str>, String> {
        let values = tool
            .configuration
            .get(field)
            .and_then(Value::as_array)
            .ok_or_else(|| {
                format!(
                    "built-in tool '{}' configuration.{field} must be an array",
                    tool.id
                )
            })?;
        if values.len() > 5 {
            return Err(format!(
                "built-in tool '{}' configuration.{field} accepts at most five domains",
                tool.id
            ));
        }
        values
            .iter()
            .map(|value| {
                let domain = value.as_str().ok_or_else(|| {
                    format!(
                        "built-in tool '{}' configuration.{field} entries must be strings",
                        tool.id
                    )
                })?;
                let safe = !domain.is_empty()
                    && domain.len() <= 253
                    && domain.split('.').all(|label| {
                        !label.is_empty()
                            && label.len() <= 63
                            && !label.starts_with('-')
                            && !label.ends_with('-')
                            && label
                                .bytes()
                                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                    });
                safe.then_some(domain).ok_or_else(|| {
                    format!(
                        "built-in tool '{}' configuration.{field} contains an invalid domain",
                        tool.id
                    )
                })
            })
            .collect()
    }

    let allowed = read(tool, "xaiAllowedDomains")?;
    let excluded = read(tool, "xaiExcludedDomains")?;
    if !allowed.is_empty() && !excluded.is_empty() {
        return Err(
            "built-in tool 'tool.web_search' xaiAllowedDomains and xaiExcludedDomains are mutually exclusive"
                .into(),
        );
    }
    Ok(())
}

fn require_config_bool(
    tool: &BuiltInToolConfigurationV2,
    field: &str,
    expected: bool,
) -> Result<(), String> {
    if tool.configuration.get(field).and_then(Value::as_bool) == Some(expected) {
        Ok(())
    } else {
        Err(format!(
            "built-in tool '{}' configuration.{field} must be {expected}",
            tool.id
        ))
    }
}

fn require_config_u64(
    tool: &BuiltInToolConfigurationV2,
    field: &str,
    minimum: u64,
    maximum: u64,
) -> Result<(), String> {
    if tool
        .configuration
        .get(field)
        .and_then(Value::as_u64)
        .is_some_and(|value| (minimum..=maximum).contains(&value))
    {
        Ok(())
    } else {
        Err(format!(
            "built-in tool '{}' configuration.{field} must be an integer from {minimum} through {maximum}",
            tool.id
        ))
    }
}

fn validate_collection_size(label: &str, size: usize) -> Result<(), String> {
    if size <= MAX_COLLECTION_ITEMS {
        Ok(())
    } else {
        Err(format!(
            "settings {label} exceeds the {MAX_COLLECTION_ITEMS} item limit"
        ))
    }
}

fn unique_ids<'a>(
    label: &str,
    ids: impl Iterator<Item = &'a str>,
) -> Result<BTreeSet<String>, String> {
    let mut unique = BTreeSet::new();
    for id in ids {
        if label == "credential reference" {
            validate_credential_ref(id)?;
        } else {
            validate_stable_id(&format!("{label} id"), id)?;
        }
        if !unique.insert(id.to_owned()) {
            return Err(format!("duplicate {label} '{id}'"));
        }
    }
    Ok(unique)
}

fn unique_symbols(label: &str, values: &[String]) -> Result<(), String> {
    let mut unique = BTreeSet::new();
    for value in values {
        validate_symbol(label, value)?;
        if !unique.insert(value) {
            return Err(format!("duplicate {label} '{value}'"));
        }
    }
    Ok(())
}

fn validate_stable_id(label: &str, value: &str) -> Result<(), String> {
    StableId::parse(value.to_owned())
        .map(|_| ())
        .map_err(|_| format!("{label} '{value}' is not a valid stable identifier"))
}

fn validate_optional_stable_id(label: &str, value: Option<&str>) -> Result<(), String> {
    value.map_or(Ok(()), |value| validate_stable_id(label, value))
}

fn validate_credential_ref(value: &str) -> Result<(), String> {
    validate_stable_id("credential reference", value)?;
    if value.starts_with("credential.") {
        Ok(())
    } else {
        Err(format!(
            "credential reference '{value}' must use the credential. namespace"
        ))
    }
}

fn validate_tier_id(value: &str) -> Result<(), String> {
    let Some(suffix) = value.strip_prefix("tier:") else {
        return Err(format!("model tier id '{value}' must start with tier:"));
    };
    if suffix.is_empty()
        || suffix.len() > 96
        || !suffix.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'.')
        })
    {
        return Err(format!("model tier id '{value}' is invalid"));
    }
    Ok(())
}

fn validate_symbol(label: &str, value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 128
        || !value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':' | b'/')
        })
    {
        Err(format!("{label} '{value}' is invalid"))
    } else {
        Ok(())
    }
}

fn validate_label(label: &str, value: &str) -> Result<(), String> {
    validate_nonempty(label, value)
}

/// Rejects a price that could never be charged: it must be a real, finite,
/// non-negative amount. An absent price stays absent — it is never defaulted.
fn validate_price(label: &str, value: Option<f64>) -> Result<(), String> {
    match value {
        Some(value) if !value.is_finite() || value < 0.0 => Err(format!(
            "{label} must be a finite, non-negative amount in US dollars per million tokens"
        )),
        _ => Ok(()),
    }
}

fn validate_nonempty(label: &str, value: &str) -> Result<(), String> {
    validate_bounded_text(label, value)?;
    if value.trim().is_empty() {
        Err(format!("{label} cannot be empty"))
    } else {
        Ok(())
    }
}

fn validate_optional_text(label: &str, value: Option<&str>) -> Result<(), String> {
    value.map_or(Ok(()), |value| validate_nonempty(label, value))
}

pub(crate) fn validate_bounded_text(label: &str, value: &str) -> Result<(), String> {
    if value.len() > MAX_STRING_BYTES {
        return Err(format!("{label} exceeds the {MAX_STRING_BYTES}-byte limit"));
    }
    if value.contains('\0') {
        return Err(format!("{label} contains NUL"));
    }
    Ok(())
}

pub(crate) fn validate_http_url(label: &str, value: &str) -> Result<(), String> {
    validate_nonempty(label, value)?;
    let url = Url::parse(value).map_err(|_| {
        format!("{label} must be an absolute HTTP(S) URL without credentials, query, or fragment")
    })?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.cannot_be_a_base()
    {
        return Err(format!(
            "{label} must be an absolute HTTP(S) URL without credentials, query, or fragment"
        ));
    }
    Ok(())
}

fn validate_sha256(label: &str, value: &str) -> Result<(), String> {
    let Some(digest) = value.strip_prefix("sha256:") else {
        return Err(format!("{label} must start with sha256:"));
    };
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!("{label} must contain a 64-character hex digest"));
    }
    Ok(())
}

fn validate_freeform(label: &str, value: &Value) -> Result<(), String> {
    let encoded =
        serde_json::to_vec(value).map_err(|error| format!("cannot encode {label}: {error}"))?;
    if encoded.len() > MAX_FREEFORM_BYTES {
        return Err(format!(
            "{label} exceeds the {MAX_FREEFORM_BYTES}-byte limit"
        ));
    }
    validate_freeform_value(label, value, 0)
}

fn validate_freeform_value(label: &str, value: &Value, depth: usize) -> Result<(), String> {
    if depth > MAX_FREEFORM_DEPTH {
        return Err(format!("{label} exceeds the maximum nesting depth"));
    }
    match value {
        Value::Object(object) => {
            for (key, nested) in object {
                validate_bounded_text(&format!("{label} key"), key)?;
                validate_freeform_value(label, nested, depth + 1)?;
            }
        }
        Value::Array(values) => {
            if values.len() > MAX_COLLECTION_ITEMS {
                return Err(format!("{label} contains an oversized array"));
            }
            for nested in values {
                validate_freeform_value(label, nested, depth + 1)?;
            }
        }
        Value::String(value) => validate_bounded_text(label, value)?,
        Value::Number(_) | Value::Bool(_) | Value::Null => {}
    }
    Ok(())
}

fn to_json_map(values: &BTreeMap<String, Value>) -> serde_json::Map<String, Value> {
    values
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plain configuration (`JAVA_HOME`, a tool path, a schema flag) is what
    /// stock MCP servers need in their environment; the child is spawned with
    /// `env_clear()`, so it must be expressible and it must not silently shadow
    /// a credential binding of the same name.
    #[test]
    fn stdio_public_environment_is_bounded_and_cannot_shadow_secrets() {
        let mut environment = BTreeMap::new();
        environment.insert(
            "JAVA_HOME".to_owned(),
            "C:\\Program Files\\Java\\jdk-17".to_owned(),
        );
        environment.insert("REA_MCP_OUTPUT_SCHEMA_PROFILE".to_owned(), "off".to_owned());
        assert!(validate_public_environment("MCP STDIO", &environment, &[]).is_ok());

        let secret = NamedCredentialBindingV2 {
            name: "java_home".to_owned(),
            credential_ref: "credential.fixture".to_owned(),
            field: "value".to_owned(),
        };
        assert!(
            validate_public_environment("MCP STDIO", &environment, std::slice::from_ref(&secret))
                .is_err(),
            "a public value must not mask a credential binding"
        );

        let mut invalid_name = BTreeMap::new();
        invalid_name.insert("NOT-VALID".to_owned(), "x".to_owned());
        assert!(validate_public_environment("MCP STDIO", &invalid_name, &[]).is_err());

        let mut oversized = BTreeMap::new();
        oversized.insert(
            "BIG".to_owned(),
            "x".repeat(MAX_PUBLIC_ENVIRONMENT_VALUE_BYTES + 1),
        );
        assert!(validate_public_environment("MCP STDIO", &oversized, &[]).is_err());
    }

    fn configured() -> SettingsConfigurationV2 {
        let mut settings = SettingsConfigurationV2::default();
        settings
            .credentials
            .push(CredentialMetadataConfigurationV2 {
                credential_ref: "credential.fixture".into(),
                label: "Fixture API key".into(),
                kind: "api_key".into(),
                field_names: vec!["api_key".into()],
                revision: 1,
                bound_provider_id: Some("provider.fixture".into()),
                bound_endpoint: Some("https://provider.example/v1".into()),
            });
        settings.providers.push(ProviderConfigurationV2 {
            id: "provider.fixture".into(),
            name: "Fixture".into(),
            kind: "openai_compatible".into(),
            base_url: "https://provider.example/v1".into(),
            enabled: true,
            credential_ref: Some("credential.fixture".into()),
            models: vec![ModelConfigurationV2 {
                id: "model.fixture".into(),
                name: "Fixture model".into(),
                remote_id: "fixture-model".into(),
                enabled: true,
                context_window: Some(32_768),
                max_output_tokens: Some(4_096),
                compaction: None,
                input_usd_per_million: None,
                output_usd_per_million: None,
                capabilities: vec!["text".into(), "tools".into()],
                parameters: BTreeMap::from([("reasoningEffort".into(), Value::from("medium"))]),
            }],
            configuration: BTreeMap::from([
                (
                    "requestTimeoutSeconds".into(),
                    Value::from(DEFAULT_PROVIDER_REQUEST_TIMEOUT_SECONDS_V1),
                ),
                (
                    "maximumToolOutputBytes".into(),
                    Value::from(DEFAULT_MAXIMUM_TOOL_OUTPUT_BYTES_V1),
                ),
            ]),
        });
        settings.model_tiers[2].resolution = ModelTierResolutionV2::Exact {
            target: ModelTargetV2 {
                provider_id: "provider.fixture".into(),
                model_id: "model.fixture".into(),
            },
        };
        settings
    }

    fn add_integration_credential(settings: &mut SettingsConfigurationV2) {
        settings
            .credentials
            .push(CredentialMetadataConfigurationV2 {
                credential_ref: "credential.integration".into(),
                label: "Integration token".into(),
                kind: "token".into(),
                field_names: vec!["token".into()],
                revision: 1,
                bound_provider_id: None,
                bound_endpoint: None,
            });
    }

    fn integration_binding(name: &str) -> NamedCredentialBindingV2 {
        NamedCredentialBindingV2 {
            name: name.into(),
            credential_ref: "credential.integration".into(),
            field: "token".into(),
        }
    }

    fn codex_agent<I, S>(
        command: impl Into<String>,
        args: I,
        cwd: Option<String>,
    ) -> ExternalAgentConfigurationV2
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        ExternalAgentConfigurationV2 {
            id: "agent.codex".into(),
            name: "Codex".into(),
            adapter: "codex_app_server".into(),
            enabled: false,
            connection: IntegrationTransportV2::Stdio {
                command: command.into(),
                args: args.into_iter().map(Into::into).collect(),
                cwd,
                env: Vec::new(),

                environment: Default::default(),
            },
            credential_bindings: Vec::new(),
            mcp_server_ids: Vec::new(),
            capabilities: ExternalAgentCapabilitiesV2::default(),
            configuration: BTreeMap::new(),
            permission_mode: None,
            model: None,
            reasoning_effort: None,
        }
    }

    #[test]
    fn default_document_has_all_standard_tiers_and_is_valid() {
        let mut settings = SettingsConfigurationV2::default();
        settings.validate().unwrap();
        assert_eq!(
            settings
                .model_tiers
                .iter()
                .map(|tier| tier.id.as_str())
                .collect::<Vec<_>>(),
            vec!["tier:fast", "tier:simple", "tier:balanced", "tier:quality"]
        );
        assert_eq!(
            settings
                .tools
                .iter()
                .map(|tool| tool.id.as_str())
                .collect::<Vec<_>>(),
            vec![
                "tool.files.read",
                "tool.files.search",
                "tool.files.edit",
                "tool.files.list",
                "tool.files.grep",
                "tool.files.write",
                "tool.shell.host",
                "tool.python.host",
                "tool.todo",
                "tool.goal",
                "tool.ask_user",
                "tool.browse",
                "tool.telegram.notify",
                "tool.web_search",
                "tool.web_fetch",
                "tool.web_extract",
                "tool.subagent",
                "tool.subagent_codex",
                "tool.subagent_claude_code",
                "tool.subagent_fork",
                "tool.subagent_list",
                "tool.subagent_message",
                "tool.subagent_cancel",
                "tool.skill",
                "tool.workspace_instructions",
                "tool.context",
                "tool.image.read",
                "tool.screenshot",
                "tool.shell.start",
                "tool.job.output",
                "tool.job.input",
                "tool.job.stop",
                "tool.job.list",
                "tool.job.keep",
                "tool.job.release",
                "tool.python.start",
            ]
        );
        // Every bundled tool is available by default; the document records that
        // the choice was made so the one-time migration never re-runs.
        assert!(settings.tools.iter().all(|tool| tool.enabled));
        assert!(settings.tools_defaulted_enabled);
        assert!(
            settings
                .tools
                .iter()
                .all(|tool| tool.id != "tool.python.sandboxed")
        );
    }

    #[test]
    fn web_extract_migration_inherits_the_legacy_fetch_enabled_state() {
        let mut settings = SettingsConfigurationV2::default();
        settings.tools.retain(|tool| tool.id != "tool.web_extract");
        settings
            .tools
            .iter_mut()
            .find(|tool| tool.id == "tool.web_fetch")
            .expect("legacy web fetch")
            .enabled = true;

        assert!(settings.reconcile_builtin_tools());
        let extract = settings
            .tools
            .iter()
            .find(|tool| tool.id == "tool.web_extract")
            .expect("reconciled web extract");
        assert!(extract.enabled);
        settings.validate().expect("reconciled settings");
    }

    #[test]
    fn web_search_provider_tiers_enforce_exact_credential_contracts() {
        let mut settings = SettingsConfigurationV2::default();
        let web_search = settings
            .tools
            .iter_mut()
            .find(|tool| tool.id == "tool.web_search")
            .expect("web-search tool");
        web_search
            .configuration
            .insert("backend".into(), Value::from("exa"));
        web_search
            .configuration
            .insert("providerTier".into(), Value::from("paid"));
        assert!(
            settings
                .validate()
                .unwrap_err()
                .contains("requires one api_key")
        );

        add_integration_credential(&mut settings);
        settings
            .tools
            .iter_mut()
            .find(|tool| tool.id == "tool.web_search")
            .expect("web-search tool")
            .credential_bindings = vec![integration_binding("api_key")];
        settings.validate().expect("paid Exa configuration");
        settings
            .validate_installed_runtime_consumers()
            .expect("installed paid Exa consumer");

        let web_search = settings
            .tools
            .iter_mut()
            .find(|tool| tool.id == "tool.web_search")
            .expect("web-search tool");
        web_search
            .configuration
            .insert("providerTier".into(), Value::from("free"));
        assert!(
            settings
                .validate()
                .unwrap_err()
                .contains("does not consume an api_key")
        );
        settings
            .tools
            .iter_mut()
            .find(|tool| tool.id == "tool.web_search")
            .expect("web-search tool")
            .credential_bindings
            .clear();
        settings.validate().expect("anonymous Exa configuration");

        let web_search = settings
            .tools
            .iter_mut()
            .find(|tool| tool.id == "tool.web_search")
            .expect("web-search tool");
        web_search
            .configuration
            .insert("backend".into(), Value::from("deepseek"));
        web_search
            .configuration
            .insert("providerTier".into(), Value::from("paid"));
        assert!(
            settings
                .validate()
                .unwrap_err()
                .contains("requires one api_key")
        );
    }

    #[test]
    fn provider_runtime_limits_default_and_reject_unconsumed_fields() {
        let mut provider = configured().providers.remove(0);
        provider.configuration.clear();
        assert_eq!(
            provider.runtime_limits().unwrap(),
            ProviderRuntimeLimitsV1 {
                request_timeout_seconds: 300,
                maximum_tool_output_bytes: 65_536,
            }
        );

        provider
            .configuration
            .insert("requestTimeoutSeconds".into(), Value::from(600));
        provider
            .configuration
            .insert("maximumToolOutputBytes".into(), Value::from(4096));
        assert_eq!(
            provider.runtime_limits().unwrap().request_timeout_seconds,
            600
        );
        assert_eq!(
            provider.runtime_limits().unwrap().maximum_tool_output_bytes,
            4096
        );

        provider
            .configuration
            .insert("requestTimeoutSeconds".into(), Value::from(3_601));
        assert!(
            provider
                .runtime_limits()
                .unwrap_err()
                .contains("1 through 3600")
        );
        provider
            .configuration
            .insert("requestTimeoutSeconds".into(), Value::from(600));

        provider
            .configuration
            .insert("ignoredByRuntime".into(), Value::Bool(true));
        assert!(
            provider
                .runtime_limits()
                .unwrap_err()
                .contains("unsupported")
        );
    }

    #[test]
    fn complete_multi_section_document_is_valid() {
        let mut settings = configured();
        let binding = NamedCredentialBindingV2 {
            name: "AUTHORIZATION".into(),
            credential_ref: "credential.fixture".into(),
            field: "api_key".into(),
        };
        settings.tools[3].enabled = true;
        settings.tools[3].credential_bindings = vec![binding.clone()];
        settings.mcp_servers.push(McpServerConfigurationV2 {
            plugin: None,
            tools: Vec::new(),
            id: "mcp.fixture".into(),
            name: "Fixture MCP".into(),
            enabled: true,
            auto_connect: false,
            transport: IntegrationTransportV2::Http {
                url: "https://mcp.example/rpc".into(),
                headers: vec![binding],
            },
        });
        settings.external_agents.push(ExternalAgentConfigurationV2 {
            id: "agent.codex".into(),
            name: "Codex".into(),
            adapter: "codex_app_server".into(),
            enabled: true,
            connection: IntegrationTransportV2::Stdio {
                command: "codex".into(),
                args: vec!["app-server".into()],
                cwd: None,
                env: Vec::new(),

                environment: Default::default(),
            },
            credential_bindings: Vec::new(),
            mcp_server_ids: vec!["mcp.fixture".into()],
            capabilities: ExternalAgentCapabilitiesV2 {
                progress: true,
                continuation: true,
                cancellation: true,
                approvals: true,
            },
            configuration: BTreeMap::new(),
            permission_mode: None,
            model: None,
            reasoning_effort: None,
        });
        settings.extensions.push(ExtensionConfigurationV2 {
            id: "extension.fixture".into(),
            name: "Fixture extension".into(),
            version: "1.0.0".into(),
            status: ExtensionStatusV2::Installed,
            enabled: true,
            trust_accepted: true,
            manifest_path: "/opt/fixture/manifest.json".into(),
            entry_point: Some("/opt/fixture/run".into()),
            content_hash: Some(format!("sha256:{}", "a".repeat(64))),
            compatibility: Some(">=0.1".into()),
            provenance: Some("local installation".into()),
            configuration: BTreeMap::new(),
        });
        settings.projects.push(ProjectConfigurationV2 {
            id: "project.fixture".into(),
            name: "Fixture".into(),
            workspace: WorkspaceConfigurationV2 {
                kind: WorkspaceKindV2::GitWorktree,
                location: "/workspace/fixture".into(),
            },
            default_workflow_id: Some("workflow.simple-chat".into()),
            portable_history_enabled: false,
        });
        settings.appearance.font_scale = 1.25;
        settings.validate().unwrap();
    }

    #[test]
    fn built_in_tool_configuration_rejects_unknown_adapter_fields_at_save_time() {
        let mut settings = SettingsConfigurationV2::default();
        // The bundled read default is one 64 KiB page — the largest result the
        // tool-result pruner keeps whole — while the Settings ceiling is higher
        // so a large file can still be paged deliberately.
        assert_eq!(
            settings.tools[0].configuration["maximumBytes"],
            crate::runtime::tool_registry::native_defaults()
                .into_iter()
                .find(|tool| tool.id == "tool.files.read")
                .expect("bundled read tool")
                .configuration["maximumBytes"]
        );
        assert_eq!(
            settings.tools[1].configuration["maximumResults"],
            Value::from(PROJECT_FILE_SEARCH_MAXIMUM_RESULTS_V1)
        );
        settings.tools[0]
            .configuration
            .insert("ignoredByRuntime".into(), Value::Bool(true));

        let error = settings.validate().unwrap_err();
        assert!(
            error.contains("exactly the installed adapter fields"),
            "{error}"
        );

        let mut settings = SettingsConfigurationV2::default();
        settings.tools[0].configuration.insert(
            "maximumBytes".into(),
            Value::from(PROJECT_FILE_READ_MAXIMUM_BYTES_V1 + 1),
        );
        assert!(settings.validate().unwrap_err().contains("maximumBytes"));
    }

    #[test]
    fn validation_rejects_dangling_cross_section_references() {
        let mut settings = configured();
        settings.providers[0].credential_ref = Some("credential.missing".into());
        assert!(
            settings
                .validate()
                .unwrap_err()
                .contains("unknown credential")
        );

        let mut settings = configured();
        settings.model_tiers[0].resolution = ModelTierResolutionV2::Exact {
            target: ModelTargetV2 {
                provider_id: "provider.fixture".into(),
                model_id: "model.missing".into(),
            },
        };
        assert!(settings.validate().unwrap_err().contains("unknown model"));
    }

    #[test]
    fn validation_accepts_application_keys_in_freeform_configuration() {
        for (key, nested) in [
            ("apiKeyValue", Value::from("must-not-persist")),
            ("authHeader", Value::from("Bearer must-not-persist")),
            (
                "public",
                serde_json::json!({"nested":{"credentials":"must-not-persist"}}),
            ),
            ("credentialRef", Value::from("credential.fixture")),
        ] {
            let mut settings = configured();
            settings.providers[0].models[0]
                .parameters
                .insert(key.into(), nested);
            settings.validate().unwrap();
        }
    }

    #[test]
    fn validation_distinguishes_endpoint_urls_from_stdio_arguments() {
        for url in [
            "https://user@example.test/v1",
            "https://user:password@example.test/v1",
            "https://example.test/v1?api_key=value",
            "https://example.test/v1#credential",
        ] {
            let mut settings = configured();
            settings.providers[0].base_url = url.into();
            let error = settings.validate().unwrap_err();
            assert!(error.contains("without credentials, query, or fragment"));
        }

        let mut settings = configured();
        settings.external_agents.push(ExternalAgentConfigurationV2 {
            id: "agent.unsafe".into(),
            name: "Unsafe".into(),
            adapter: "codex_app_server".into(),
            enabled: false,
            connection: IntegrationTransportV2::Stdio {
                command: "codex".into(),
                args: vec!["app-server".into(), "--api-key=plaintext".into()],
                cwd: None,
                env: Vec::new(),

                environment: Default::default(),
            },
            credential_bindings: Vec::new(),
            mcp_server_ids: Vec::new(),
            capabilities: ExternalAgentCapabilitiesV2::default(),
            configuration: BTreeMap::new(),
            permission_mode: None,
            model: None,
            reasoning_effort: None,
        });
        settings.validate().unwrap();
    }

    #[test]
    fn validation_enforces_extension_trust_and_transport_shapes() {
        let mut settings = configured();
        settings.extensions.push(ExtensionConfigurationV2 {
            id: "extension.untrusted".into(),
            name: "Untrusted".into(),
            version: "1".into(),
            status: ExtensionStatusV2::Discovered,
            enabled: true,
            trust_accepted: false,
            manifest_path: "/tmp/manifest.json".into(),
            entry_point: None,
            content_hash: None,
            compatibility: None,
            provenance: None,
            configuration: BTreeMap::new(),
        });
        assert!(settings.validate().unwrap_err().contains("explicit trust"));

        settings.extensions.clear();
        settings.mcp_servers.push(McpServerConfigurationV2 {
            plugin: None,
            tools: Vec::new(),
            id: "mcp.invalid".into(),
            name: "Invalid".into(),
            enabled: true,
            auto_connect: false,
            transport: IntegrationTransportV2::Http {
                url: "file:///tmp/socket".into(),
                headers: Vec::new(),
            },
        });
        assert!(settings.validate().unwrap_err().contains("HTTP(S)"));
    }

    #[test]
    fn inactive_runtime_controls_fail_closed_and_legacy_values_normalize_once() {
        let mut settings = configured();
        settings.mcp_servers.push(McpServerConfigurationV2 {
            plugin: None,
            tools: Vec::new(),
            id: "mcp.inactive".into(),
            name: "Inactive".into(),
            enabled: false,
            auto_connect: true,
            transport: IntegrationTransportV2::Http {
                url: "https://mcp.example/rpc".into(),
                headers: Vec::new(),
            },
        });
        settings.data.portable_history_enabled = true;
        settings.data.detailed_capture_enabled = true;
        settings.data.detailed_capture_retention_days = Some(7);
        settings.data.local_history_retention_days = Some(30);
        settings.projects.push(ProjectConfigurationV2 {
            id: "project.inactive".into(),
            name: "Inactive".into(),
            workspace: WorkspaceConfigurationV2 {
                kind: WorkspaceKindV2::LocalDirectory,
                location: "/workspace/inactive".into(),
            },
            default_workflow_id: None,
            portable_history_enabled: true,
        });
        assert!(settings.validate().is_err());
        assert!(settings.disable_inactive_runtime_controls());
        settings.validate().unwrap();
        assert!(!settings.disable_inactive_runtime_controls());
        assert!(!settings.mcp_servers[0].auto_connect);
        assert!(!settings.data.portable_history_enabled);
        assert_eq!(settings.data.detailed_capture_retention_days, None);
        assert_eq!(settings.data.local_history_retention_days, None);
        assert!(!settings.projects[0].portable_history_enabled);
    }

    #[test]
    fn legacy_subagent_turn_limit_is_removed_once() {
        let mut settings = SettingsConfigurationV2::default();
        let subagent = settings
            .tools
            .iter_mut()
            .find(|tool| tool.id == "tool.subagent")
            .expect("subagent tool");
        subagent
            .configuration
            .insert("maximumTurns".into(), Value::from(4));

        assert!(settings.normalize_legacy_agent_turn_limits());
        assert!(!settings.normalize_legacy_agent_turn_limits());
        settings.validate().expect("normalized settings");
        let subagent = settings
            .tools
            .iter_mut()
            .find(|t| t.id == "tool.subagent")
            .unwrap();
        subagent.configuration.remove("inheritParentTools");
        let old = subagent.clone();
        let frozen = crate::runtime::tool_registry::freeze_settings(subagent).unwrap();
        assert_eq!(frozen.configuration["inheritParentTools"], true);
        assert_eq!(
            subagent.configuration, old.configuration,
            "only the new Chat snapshot changes"
        );
        settings
            .validate()
            .expect("pre-upgrade Settings remain valid");
    }

    #[test]
    fn generic_commit_contract_rejects_values_installed_adapters_ignore() {
        let mut missing_api_key = configured();
        missing_api_key.credentials[0].field_names = vec!["token".into()];
        missing_api_key
            .validate()
            .expect("lossless document remains readable");
        assert!(
            missing_api_key
                .validate_installed_runtime_consumers()
                .unwrap_err()
                .contains("no api_key field")
        );

        let binding = NamedCredentialBindingV2 {
            name: "SECRET".into(),
            credential_ref: "credential.fixture".into(),
            field: "api_key".into(),
        };
        let mut bound_tool = configured();
        bound_tool.tools[0].credential_bindings = vec![binding.clone()];
        bound_tool
            .validate()
            .expect("lossless document remains readable");
        assert!(
            bound_tool
                .validate_installed_runtime_consumers()
                .unwrap_err()
                .contains("cannot consume")
        );

        let mut scoped_mcp = configured();
        scoped_mcp.mcp_servers.push(McpServerConfigurationV2 {
            plugin: None,
            tools: Vec::new(),
            id: "mcp.scoped".into(),
            name: "Scoped".into(),
            enabled: false,
            auto_connect: false,
            transport: IntegrationTransportV2::Http {
                url: "https://mcp.example/rpc".into(),
                headers: vec![binding],
            },
        });
        scoped_mcp
            .validate()
            .expect("generic binding is structurally valid");
        assert!(
            scoped_mcp
                .validate_installed_runtime_consumers()
                .unwrap_err()
                .contains("provider-scoped")
        );

        let mut ignored_external = configured();
        ignored_external
            .external_agents
            .push(ExternalAgentConfigurationV2 {
                id: "agent.codex".into(),
                name: "Codex".into(),
                adapter: "codex_app_server".into(),
                enabled: false,
                connection: IntegrationTransportV2::Stdio {
                    command: "codex".into(),
                    args: vec!["app-server".into()],
                    cwd: None,
                    env: Vec::new(),

                    environment: Default::default(),
                },
                credential_bindings: Vec::new(),
                mcp_server_ids: vec!["mcp.future".into()],
                capabilities: ExternalAgentCapabilitiesV2::default(),
                configuration: BTreeMap::new(),
                permission_mode: None,
                model: None,
                reasoning_effort: None,
            });
        ignored_external.mcp_servers.push(McpServerConfigurationV2 {
            plugin: None,
            tools: Vec::new(),
            id: "mcp.future".into(),
            name: "Future".into(),
            enabled: false,
            auto_connect: false,
            transport: IntegrationTransportV2::Http {
                url: "https://mcp.example/rpc".into(),
                headers: Vec::new(),
            },
        });
        ignored_external
            .validate()
            .expect("forwarding metadata remains losslessly readable");
        assert!(
            ignored_external
                .validate_installed_runtime_consumers()
                .unwrap_err()
                .contains("cannot consume")
        );
    }

    #[test]
    fn installed_mcp_transport_targets_match_the_native_consumer() {
        let mut settings = configured();
        add_integration_credential(&mut settings);
        settings.mcp_servers.push(McpServerConfigurationV2 {
            plugin: None,
            tools: Vec::new(),
            id: "mcp.targets".into(),
            name: "Targets".into(),
            enabled: false,
            auto_connect: false,
            transport: IntegrationTransportV2::Http {
                url: "https://mcp.example/rpc".into(),
                headers: vec![integration_binding("X.Invalid")],
            },
        });
        settings
            .validate()
            .expect("legacy target remains losslessly readable");
        assert!(
            settings
                .validate_installed_runtime_consumers()
                .unwrap_err()
                .contains("ASCII letters, digits, hyphens")
        );

        let IntegrationTransportV2::Http { headers, .. } = &mut settings.mcp_servers[0].transport
        else {
            unreachable!()
        };
        headers[0].name = "McP-PrOtOcOl-VeRsIoN".into();
        settings
            .validate()
            .expect("legacy reserved target remains losslessly readable");
        assert!(
            settings
                .validate_installed_runtime_consumers()
                .unwrap_err()
                .contains("reserved by the native MCP transport")
        );

        let IntegrationTransportV2::Http { headers, .. } = &mut settings.mcp_servers[0].transport
        else {
            unreachable!()
        };
        headers[0].name = "MCP-PARAM-Cursor".into();
        assert!(
            settings
                .validate_installed_runtime_consumers()
                .unwrap_err()
                .contains("reserved by the native MCP transport")
        );

        let IntegrationTransportV2::Http { headers, .. } = &mut settings.mcp_servers[0].transport
        else {
            unreachable!()
        };
        *headers = vec![
            integration_binding("Authorization"),
            integration_binding("authorization"),
        ];
        settings
            .validate()
            .expect("case variants remain readable before an explicit repair commit");
        assert!(
            settings
                .validate_installed_runtime_consumers()
                .unwrap_err()
                .contains("header names are case-insensitive")
        );

        let too_long = integration_binding(&"X".repeat(129));
        assert!(
            validate_http_credential_targets("MCP fixture", &[too_long], true)
                .unwrap_err()
                .contains("at most 128")
        );
    }

    #[test]
    fn installed_mcp_stdio_contract_accepts_quoted_paths_and_validates_cwd() {
        let mut settings = configured();
        add_integration_credential(&mut settings);
        settings.mcp_servers.push(McpServerConfigurationV2 {
            plugin: None,
            tools: Vec::new(),
            id: "mcp.stdio".into(),
            name: "STDIO".into(),
            enabled: false,
            auto_connect: false,
            transport: IntegrationTransportV2::Stdio {
                command: "bin/mcp-server".into(),
                args: Vec::new(),
                cwd: None,
                env: Vec::new(),

                environment: Default::default(),
            },
        });
        settings
            .validate()
            .expect("legacy relative executable remains losslessly readable");
        assert!(
            settings
                .validate_installed_runtime_consumers()
                .unwrap_err()
                .contains("absolute or one bare command name from PATH")
        );

        let IntegrationTransportV2::Stdio { command, cwd, .. } =
            &mut settings.mcp_servers[0].transport
        else {
            unreachable!()
        };
        let executable = std::env::current_exe()
            .expect("current executable")
            .to_string_lossy()
            .into_owned();
        *command = format!("\"{executable}\"");
        *cwd = Some("relative/workspace".into());
        assert!(
            settings
                .validate_installed_runtime_consumers()
                .unwrap_err()
                .contains("working directory must be absolute")
        );
        let IntegrationTransportV2::Stdio { cwd, .. } = &mut settings.mcp_servers[0].transport
        else {
            unreachable!()
        };
        *cwd = Some(std::env::temp_dir().to_string_lossy().into_owned());
        settings
            .validate_installed_runtime_consumers()
            .expect("quoted executable and absolute cwd are accepted");

        let IntegrationTransportV2::Stdio { cwd: _, env, .. } =
            &mut settings.mcp_servers[0].transport
        else {
            unreachable!()
        };
        *env = vec![integration_binding("API-KEY")];
        settings
            .validate()
            .expect("legacy environment target remains losslessly readable");
        assert!(
            settings
                .validate_installed_runtime_consumers()
                .unwrap_err()
                .contains("ASCII letters, digits, or underscores")
        );

        let IntegrationTransportV2::Stdio { env, .. } = &mut settings.mcp_servers[0].transport
        else {
            unreachable!()
        };
        *env = vec![integration_binding("Token"), integration_binding("token")];
        settings
            .validate()
            .expect("case variants remain readable before an explicit repair commit");
        assert!(
            settings
                .validate_installed_runtime_consumers()
                .unwrap_err()
                .contains("cross-platform portability")
        );

        let too_long = integration_binding(&"X".repeat(129));
        assert!(
            validate_environment_credential_targets("MCP fixture", [&too_long])
                .unwrap_err()
                .contains("at most 128")
        );
    }

    #[test]
    fn the_desktop_editor_command_is_validated_as_launchable_or_absent() {
        let mut settings = configured();
        settings.validate().expect("no editor is valid");
        let absolute_editor = if cfg!(windows) {
            r"C:\Program Files\Microsoft VS Code\Code.exe"
        } else {
            "/usr/bin/code"
        };
        for accepted in ["code", absolute_editor, "  code  "] {
            settings.desktop.editor = Some(accepted.to_owned());
            settings
                .validate()
                .unwrap_or_else(|error| panic!("{accepted} must be accepted: {error}"));
        }
        for refused in [
            "",
            "   ",
            "bin/code",
            "../code",
            "/usr/bin/co\u{0}de",
            "co\nde",
        ] {
            settings.desktop.editor = Some(refused.to_owned());
            assert!(settings.validate().is_err(), "{refused:?} must be refused");
        }
        // The section is additive: an older document simply has no editor.
        settings.desktop.editor = None;
        let encoded = serde_json::to_value(&settings).expect("serializes");
        assert!(encoded["desktop"].get("editor").is_none());
        let mut legacy = encoded.clone();
        legacy.as_object_mut().expect("object").remove("desktop");
        let decoded: SettingsConfigurationV2 =
            serde_json::from_value(legacy).expect("an older document still decodes");
        assert_eq!(decoded.desktop.editor, None);
    }

    #[test]
    fn external_agent_delegation_defaults_are_optional() {
        let agent = ExternalAgentConfigurationV2 {
            id: "agent.fixture".into(),
            name: "Fixture".into(),
            adapter: "codex_app_server".into(),
            enabled: true,
            connection: IntegrationTransportV2::Stdio {
                command: "codex".into(),
                args: vec!["app-server".into()],
                cwd: None,
                env: Vec::new(),

                environment: Default::default(),
            },
            credential_bindings: Vec::new(),
            mcp_server_ids: Vec::new(),
            capabilities: ExternalAgentCapabilitiesV2::default(),
            configuration: BTreeMap::new(),
            permission_mode: None,
            model: None,
            reasoning_effort: None,
        };
        // A document saved before these fields existed carries none of them.
        let encoded = serde_json::to_value(&agent).expect("serializes");
        assert!(encoded.get("permissionMode").is_none());
        assert!(encoded.get("model").is_none());
        assert!(encoded.get("reasoningEffort").is_none());
        let decoded: ExternalAgentConfigurationV2 =
            serde_json::from_value(encoded).expect("an older document still decodes");
        assert_eq!(decoded, agent);

        // And a selected mode, model and effort round-trip by their stable names.
        let mut selected = agent.clone();
        selected.permission_mode = Some(ExternalAgentPermissionModeV2::ApproveForMe);
        selected.model = Some("gpt-5".into());
        selected.reasoning_effort = Some("high".into());
        let encoded = serde_json::to_value(&selected).expect("serializes");
        assert_eq!(encoded["permissionMode"], "approveForMe");
        assert_eq!(encoded["model"], "gpt-5");
        assert_eq!(encoded["reasoningEffort"], "high");
        let decoded: ExternalAgentConfigurationV2 =
            serde_json::from_value(encoded).expect("decodes");
        assert_eq!(decoded, selected);
    }

    #[test]
    fn external_agent_delegation_settings_follow_the_selected_adapter() {
        let base = |adapter: &str| ExternalAgentConfigurationV2 {
            id: "agent.fixture".into(),
            name: "Fixture".into(),
            adapter: adapter.into(),
            enabled: true,
            connection: IntegrationTransportV2::Stdio {
                command: "agent".into(),
                args: Vec::new(),
                cwd: None,
                env: Vec::new(),

                environment: Default::default(),
            },
            credential_bindings: Vec::new(),
            mcp_server_ids: Vec::new(),
            capabilities: ExternalAgentCapabilitiesV2::default(),
            configuration: BTreeMap::new(),
            permission_mode: None,
            model: None,
            reasoning_effort: None,
        };
        let credentials = BTreeMap::new();
        let mcp_servers = BTreeSet::new();

        // Each adapter refuses the other product's vocabulary.
        let mut codex = base("codex_app_server");
        codex.permission_mode = Some(ExternalAgentPermissionModeV2::DontAsk);
        assert!(
            codex
                .validate(&credentials, &mcp_servers)
                .unwrap_err()
                .contains("cannot express")
        );
        let mut claude = base("claude_code");
        claude.permission_mode = Some(ExternalAgentPermissionModeV2::Never);
        assert!(
            claude
                .validate(&credentials, &mcp_servers)
                .unwrap_err()
                .contains("cannot express")
        );
        claude.permission_mode = Some(ExternalAgentPermissionModeV2::DontAsk);
        claude
            .validate(&credentials, &mcp_servers)
            .expect("a Claude mode is accepted by the Claude adapter");

        // Efforts follow the product: the CLI accepts no none or minimal level.
        claude.reasoning_effort = Some("minimal".into());
        assert!(
            claude
                .validate(&credentials, &mcp_servers)
                .unwrap_err()
                .contains("not accepted by the installed Claude Code adapter")
        );
        claude.reasoning_effort = Some("high".into());
        claude
            .validate(&credentials, &mcp_servers)
            .expect("a supported effort is accepted");

        // An invented effort and an empty model are refused everywhere.
        let mut codex = base("codex_app_server");
        codex.reasoning_effort = Some("turbo".into());
        assert!(
            codex
                .validate(&credentials, &mcp_servers)
                .unwrap_err()
                .contains("is not a known effort")
        );
        codex.reasoning_effort = None;
        codex.model = Some("   ".into());
        assert!(
            codex
                .validate(&credentials, &mcp_servers)
                .unwrap_err()
                .contains("model must be a non-empty name")
        );
    }

    #[test]
    fn installed_external_agent_contract_unifies_environment_and_rejects_forged_capabilities() {
        let mut settings = configured();
        add_integration_credential(&mut settings);
        settings.external_agents.push(ExternalAgentConfigurationV2 {
            id: "agent.fixture".into(),
            name: "Fixture".into(),
            adapter: "acp".into(),
            enabled: false,
            connection: IntegrationTransportV2::Stdio {
                command: "fixture-agent".into(),
                args: Vec::new(),
                cwd: None,
                env: vec![integration_binding("TOKEN")],

                environment: Default::default(),
            },
            credential_bindings: vec![integration_binding("token")],
            mcp_server_ids: Vec::new(),
            capabilities: ExternalAgentCapabilitiesV2::default(),
            configuration: BTreeMap::new(),
            permission_mode: None,
            model: None,
            reasoning_effort: None,
        });
        settings
            .validate()
            .expect("cross-list case variants remain losslessly readable");
        assert!(
            settings
                .validate_installed_runtime_consumers()
                .unwrap_err()
                .contains("cross-platform portability")
        );

        settings.external_agents[0].credential_bindings = vec![integration_binding("API-KEY")];
        assert!(
            settings
                .validate_installed_runtime_consumers()
                .unwrap_err()
                .contains("ASCII letters, digits, or underscores")
        );

        settings.external_agents[0].credential_bindings = vec![integration_binding("SECOND_TOKEN")];
        settings.external_agents[0].capabilities.progress = true;
        settings
            .validate()
            .expect("legacy negotiated capabilities remain losslessly readable");
        assert!(
            settings
                .validate_installed_runtime_consumers()
                .unwrap_err()
                .contains("ephemeral probe output")
        );
    }

    #[test]
    fn installed_external_agent_environment_enforces_the_combined_consumer_limit() {
        let mut settings = configured();
        add_integration_credential(&mut settings);
        let connection_bindings = (0..128)
            .map(|index| integration_binding(&format!("CONNECTION_{index}")))
            .collect();
        let adapter_bindings = (0..129)
            .map(|index| integration_binding(&format!("ADAPTER_{index}")))
            .collect();
        settings.external_agents.push(ExternalAgentConfigurationV2 {
            id: "agent.bindings".into(),
            name: "Bindings".into(),
            adapter: "acp".into(),
            enabled: false,
            connection: IntegrationTransportV2::Stdio {
                command: "fixture-agent".into(),
                args: Vec::new(),
                cwd: None,
                env: connection_bindings,

                environment: Default::default(),
            },
            credential_bindings: adapter_bindings,
            mcp_server_ids: Vec::new(),
            capabilities: ExternalAgentCapabilitiesV2::default(),
            configuration: BTreeMap::new(),
            permission_mode: None,
            model: None,
            reasoning_effort: None,
        });

        settings
            .validate()
            .expect("each legacy binding list remains independently readable");
        let error = settings.validate_installed_runtime_consumers().unwrap_err();
        assert!(error.contains("256-binding limit"), "{error}");
        assert!(error.contains("connection.env"), "{error}");

        settings.external_agents[0].credential_bindings.pop();
        settings
            .validate_installed_runtime_consumers()
            .expect("the consumer's exact 256-binding boundary remains accepted");
    }

    #[test]
    fn installed_codex_settings_match_the_probe_command_grammar() {
        let mut settings = configured();
        settings
            .external_agents
            .push(codex_agent("codex", ["serve"], None));
        settings
            .validate()
            .expect("legacy Codex command remains losslessly readable");
        assert!(
            settings
                .validate_installed_runtime_consumers()
                .unwrap_err()
                .contains("must begin with the explicit 'app-server'")
        );

        let IntegrationTransportV2::Stdio { args, .. } =
            &mut settings.external_agents[0].connection
        else {
            unreachable!()
        };
        *args = vec![
            "app-server".into(),
            "--listen".into(),
            "http://127.0.0.1:4500".into(),
        ];
        assert!(
            settings
                .validate_installed_runtime_consumers()
                .unwrap_err()
                .contains("only --listen stdio")
        );

        let IntegrationTransportV2::Stdio { args, .. } =
            &mut settings.external_agents[0].connection
        else {
            unreachable!()
        };
        *args = vec!["app-server".into(), "--listen=http://127.0.0.1:4500".into()];
        assert!(
            settings
                .validate_installed_runtime_consumers()
                .unwrap_err()
                .contains("only --listen stdio")
        );

        let IntegrationTransportV2::Stdio { command, args, .. } =
            &mut settings.external_agents[0].connection
        else {
            unreachable!()
        };
        *args = vec!["app-server".into()];
        *command = "bin/codex".into();
        assert!(
            settings
                .validate_installed_runtime_consumers()
                .unwrap_err()
                .contains("one bare command name from PATH")
        );

        let IntegrationTransportV2::Stdio { command, cwd, .. } =
            &mut settings.external_agents[0].connection
        else {
            unreachable!()
        };
        *command = "codex".into();
        *cwd = Some("relative/workspace".into());
        assert!(
            settings
                .validate_installed_runtime_consumers()
                .unwrap_err()
                .contains("working directory must be absolute")
        );

        let IntegrationTransportV2::Stdio { args, cwd, .. } =
            &mut settings.external_agents[0].connection
        else {
            unreachable!()
        };
        *args = vec!["app-server".into(), "--listen=stdio://".into()];
        *cwd = None;
        settings
            .validate_installed_runtime_consumers()
            .expect("bare PATH command and explicit STDIO listener");

        let IntegrationTransportV2::Stdio {
            command, args, cwd, ..
        } = &mut settings.external_agents[0].connection
        else {
            unreachable!()
        };
        *command = std::env::current_exe()
            .expect("current executable")
            .to_string_lossy()
            .into_owned();
        *args = vec!["app-server".into(), "--listen".into(), "stdio".into()];
        *cwd = Some(
            std::env::current_dir()
                .expect("current directory")
                .to_string_lossy()
                .into_owned(),
        );
        settings
            .validate_installed_runtime_consumers()
            .expect("absolute command and cwd with split STDIO listener");
    }

    #[test]
    fn generic_settings_cannot_fabricate_or_mutate_installed_extension_facts() {
        let previous = SettingsConfigurationV2::default();
        let mut invented = previous.clone();
        invented.extensions.push(ExtensionConfigurationV2 {
            id: "extension.invented".into(),
            name: "Invented".into(),
            version: "1.0.0".into(),
            status: ExtensionStatusV2::Installed,
            enabled: false,
            trust_accepted: false,
            manifest_path: "/opt/invented/extension.json".into(),
            entry_point: Some("/opt/invented/run".into()),
            content_hash: Some(format!("sha256:{}", "a".repeat(64))),
            compatibility: Some("compatible".into()),
            provenance: Some("fabricated".into()),
            configuration: BTreeMap::new(),
        });
        assert!(
            validate_extension_lifecycle_update(&previous, &invented)
                .unwrap_err()
                .contains("cannot fabricate installation")
        );

        let mut registered = previous.clone();
        registered.extensions.push(ExtensionConfigurationV2 {
            id: "extension.registered".into(),
            name: "Registered".into(),
            version: "1.0.0".into(),
            status: ExtensionStatusV2::Installed,
            enabled: false,
            trust_accepted: false,
            manifest_path: "/opt/registered/extension.json".into(),
            entry_point: Some("/opt/registered/run".into()),
            content_hash: Some(format!("sha256:{}", "b".repeat(64))),
            compatibility: Some("compatible".into()),
            provenance: Some("verified".into()),
            configuration: BTreeMap::from([(
                "entryPointIdentity".into(),
                Value::String(format!("sha256:{}", "c".repeat(64))),
            )]),
        });
        let mut forbidden_enablement = registered.clone();
        forbidden_enablement.extensions[0].trust_accepted = true;
        forbidden_enablement.extensions[0].enabled = true;
        assert!(
            validate_extension_lifecycle_update(&registered, &forbidden_enablement)
                .unwrap_err()
                .contains("cannot be enabled through generic Settings")
        );

        let mut trusted_metadata = registered.clone();
        trusted_metadata.extensions[0].name = "Friendly label".into();
        trusted_metadata.extensions[0].trust_accepted = true;
        validate_extension_lifecycle_update(&registered, &trusted_metadata)
            .expect("trust metadata, name, and user configuration remain editable");

        let mut legacy_enabled = trusted_metadata.clone();
        legacy_enabled.extensions[0].enabled = true;
        validate_extension_lifecycle_update(&legacy_enabled, &legacy_enabled)
            .expect("existing enabled legacy metadata remains lossless");
        let mut disabled_legacy = legacy_enabled.clone();
        disabled_legacy.extensions[0].enabled = false;
        validate_extension_lifecycle_update(&legacy_enabled, &disabled_legacy)
            .expect("enabled legacy metadata can be disabled");

        let mut drifted = registered.clone();
        drifted.extensions[0].content_hash = Some(format!("sha256:{}", "d".repeat(64)));
        assert!(
            validate_extension_lifecycle_update(&registered, &drifted)
                .unwrap_err()
                .contains("immutable")
        );

        let mut removed = registered.clone();
        removed.extensions.clear();
        assert!(
            validate_extension_lifecycle_update(&registered, &removed)
                .unwrap_err()
                .contains("cannot be removed")
        );
    }

    #[test]
    fn generic_settings_may_enable_an_external_agent_target() {
        // External-agent execution is installed, so a connected target is a
        // normal enablement rather than an unavailable-executor claim. The
        // readiness check gates it in the UI; native Settings accepts it.
        let mut settings = SettingsConfigurationV2::default();
        settings
            .external_agents
            .push(codex_agent("codex", ["app-server"], None));
        settings.external_agents[0].enabled = true;
        settings
            .validate()
            .expect("an enabled external-agent target is valid");

        settings.external_agents[0].enabled = false;
        settings
            .validate()
            .expect("a disconnected external-agent target is valid");
    }

    #[test]
    fn built_in_tool_contracts_cannot_claim_weaker_authority_defaults() {
        let mut settings = SettingsConfigurationV2::default();
        settings.tools[2]
            .configuration
            .insert("requiresApproval".into(), Value::Bool(false));
        assert!(
            settings
                .validate()
                .unwrap_err()
                .contains("requiresApproval must be true")
        );

        let mut settings = SettingsConfigurationV2::default();
        settings.tools[7]
            .configuration
            .insert("authorityMode".into(), Value::from("sandboxed_python"));
        assert!(
            settings
                .validate()
                .unwrap_err()
                .contains("must be 'host_python'")
        );
    }

    #[test]
    fn settings_still_reject_an_unknown_field_inside_a_tool_configuration() {
        // `BuiltInToolConfigurationV2` is shared with frozen Chat snapshots,
        // where an unknown key is dropped rather than failing the record. A
        // human-edited Settings document must still report the typo.
        let clean = serde_json::to_value(configured()).unwrap();
        reject_unknown_tool_fields(&clean).unwrap();

        let mut document = serde_json::to_value(configured()).unwrap();
        document["tools"][0]["bridgeServerId"] = serde_json::json!("bridge.local");
        assert!(
            reject_unknown_tool_fields(&document)
                .unwrap_err()
                .contains("bridgeServerId")
        );

        let mut document = serde_json::to_value(configured()).unwrap();
        document["tools"][0]["options"] = serde_json::json!({"futureOption": true});
        assert!(
            reject_unknown_tool_fields(&document)
                .unwrap_err()
                .contains("futureOption")
        );

        let mut document = serde_json::to_value(configured()).unwrap();
        document["tools"][0]["credentialBindings"] = serde_json::json!([
            {"name": "key", "credentialRef": "credential.fixture", "field": "apiKey", "futureBinding": true}
        ]);
        assert!(
            reject_unknown_tool_fields(&document)
                .unwrap_err()
                .contains("credential binding")
        );
    }

    #[test]
    fn serde_rejects_unknown_fields_and_never_has_secret_value_slots() {
        let value = serde_json::to_value(configured()).unwrap();
        let encoded = serde_json::to_string(&value).unwrap();
        assert!(!encoded.contains("must-not-persist"));

        let mut object = value.as_object().unwrap().clone();
        object.insert("unexpected".into(), Value::Bool(true));
        assert!(serde_json::from_value::<SettingsConfigurationV2>(Value::Object(object)).is_err());
    }

    #[test]
    fn model_prices_are_optional_and_round_trip_without_inventing_a_value() {
        let mut unpriced = configured();
        unpriced.validate().expect("unpriced settings stay valid");
        let document = serde_json::to_value(&unpriced).expect("serialise unpriced settings");
        let model = &document["providers"][0]["models"][0];
        assert!(
            model.get("inputUsdPerMillion").is_none(),
            "an absent price is omitted, never written as zero"
        );
        assert!(model.get("outputUsdPerMillion").is_none());
        let restored: SettingsConfigurationV2 =
            serde_json::from_value(document).expect("restore unpriced settings");
        assert_eq!(restored.providers[0].models[0].input_usd_per_million, None);
        assert_eq!(restored.providers[0].models[0].output_usd_per_million, None);

        let mut priced = configured();
        priced.providers[0].models[0].input_usd_per_million = Some(3.0);
        priced.providers[0].models[0].output_usd_per_million = Some(15.0);
        priced.validate().expect("a priced model is valid");
        let document = serde_json::to_value(&priced).expect("serialise priced settings");
        let model = &document["providers"][0]["models"][0];
        assert_eq!(model["inputUsdPerMillion"], Value::from(3.0));
        assert_eq!(model["outputUsdPerMillion"], Value::from(15.0));
        let restored: SettingsConfigurationV2 =
            serde_json::from_value(document).expect("restore priced settings");
        assert_eq!(
            restored.providers[0].models[0].input_usd_per_million,
            Some(3.0)
        );
        assert_eq!(
            restored.providers[0].models[0].output_usd_per_million,
            Some(15.0)
        );
    }

    #[test]
    fn a_negative_or_non_finite_model_price_is_rejected() {
        for price in [-0.5, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut settings = configured();
            settings.providers[0].models[0].input_usd_per_million = Some(price);
            settings.providers[0].models[0].output_usd_per_million = Some(1.0);
            assert!(
                settings.validate().is_err(),
                "price {price} must be rejected"
            );
        }
        for price in [-1.0, f64::NAN] {
            let mut settings = configured();
            settings.providers[0].models[0].input_usd_per_million = Some(1.0);
            settings.providers[0].models[0].output_usd_per_million = Some(price);
            assert!(
                settings.validate().is_err(),
                "output price {price} must be rejected"
            );
        }
    }
}
