use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use aworkit_local_store::{
    DocumentAccessMode, DocumentKind, DocumentRepository, JsonDocument, RepositoryRoot,
    StoredDocument,
};
use aworkit_protocol::StableId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    dto::{
        ProviderSettingsSnapshot, SettingsSnapshot, WorkflowEntryDto, WorkflowLibrarySnapshot,
        WorkflowSnapshot,
    },
    pipeline::MAXIMUM_WORKFLOW_SNAPSHOT_BYTES,
    provider_health::ProviderHealth,
    settings_v2::{
        AppearanceConfigurationV2, AppearanceModeV2, ChatDefaultsConfigurationV2,
        CredentialMetadataConfigurationV2, LayoutConfigurationV2, ModelConfigurationV2,
        ModelTargetV2, ModelTierResolutionV2, ProjectConfigurationV2, ProviderConfigurationV2,
        SETTINGS_SCHEMA_VERSION_V2, SettingsConfigurationV2, SubagentViewPreferenceV1,
        WorkspaceConfigurationV2, WorkspaceKindV2,
    },
};

const SETTINGS_ID: &str = "settings.desktop";
const WORKFLOW_LIBRARY_ID: &str = "workflow-library.desktop";
const WORKFLOW_LIBRARY_SCHEMA_VERSION: u64 = 1;
const SUPPORTED_WORKFLOW_SCHEMA_VERSION: u64 = 1;
const BUNDLED_WORKFLOW_LIBRARY_JSON: &str =
    include_str!("../../../workflows/default-workflows.json");
const MAXIMUM_WORKFLOW_NAME_BYTES: usize = 128;
const MAXIMUM_MODEL_CALL_INSTRUCTIONS_BYTES: usize = 64 * 1024;
const MAXIMUM_MODEL_CALL_TOKENS: u64 = 8192;
pub(crate) const KNOWN_NODE_TYPES: &[&str] = &[
    "input",
    "loop",
    "agent",
    "model_call",
    "tool",
    "external_agent",
    "condition",
    "parallel",
    "approval",
    "output",
    "wait",
    "completion",
];

/// One node type's configuration contract: the keys the executable catalog
/// requires and the further keys it accepts.
///
/// Validation reads this table, and the bundled `aworkit-workflows` skill
/// enumerates it, so a node type or configuration key cannot change here
/// without the drift test demanding the same change in the skill.
pub(crate) struct NodeConfigurationContractV1 {
    pub node_type: &'static str,
    pub required: &'static [&'static str],
    pub optional: &'static [&'static str],
}

/// The closed configuration catalog, in catalog order.
pub(crate) const NODE_CONFIGURATION_CONTRACTS_V1: &[NodeConfigurationContractV1] = &[
    NodeConfigurationContractV1 {
        node_type: "input",
        required: &[],
        optional: &[],
    },
    NodeConfigurationContractV1 {
        node_type: "loop",
        required: &["exitCondition"],
        optional: &["maximumIterations"],
    },
    NodeConfigurationContractV1 {
        node_type: "agent",
        required: &["modelTierId", "toolIds"],
        optional: &[
            "compaction",
            "enableThinking",
            "freshContext",
            "instructions",
            "outputContract",
            "reasoningEffort",
            "timeoutSeconds",
        ],
    },
    NodeConfigurationContractV1 {
        node_type: "model_call",
        required: &["modelTierId"],
        optional: &[
            "enableThinking",
            "freshContext",
            "instructions",
            "maximumTokens",
            "outputContract",
            "reasoningEffort",
        ],
    },
    NodeConfigurationContractV1 {
        node_type: "tool",
        required: &["toolId"],
        optional: &["parameters"],
    },
    NodeConfigurationContractV1 {
        node_type: "external_agent",
        required: &["toolId"],
        optional: &["instructions", "model", "reasoningEffort"],
    },
    NodeConfigurationContractV1 {
        node_type: "condition",
        required: &["predicate"],
        optional: &[],
    },
    NodeConfigurationContractV1 {
        node_type: "parallel",
        required: &[],
        optional: &[],
    },
    NodeConfigurationContractV1 {
        node_type: "approval",
        required: &[],
        optional: &["message", "title"],
    },
    NodeConfigurationContractV1 {
        node_type: "output",
        required: &[],
        optional: &[],
    },
    NodeConfigurationContractV1 {
        node_type: "wait",
        required: &[],
        optional: &[],
    },
    NodeConfigurationContractV1 {
        node_type: "completion",
        required: &[],
        optional: &[],
    },
];

fn node_contract(node_type: &str) -> &'static NodeConfigurationContractV1 {
    NODE_CONFIGURATION_CONTRACTS_V1
        .iter()
        .find(|contract| contract.node_type == node_type)
        .expect("catalog node type")
}

/// The keys one node type accepts, required and optional together.
fn accepted_configuration_keys(node_type: &str) -> BTreeSet<&str> {
    let contract = node_contract(node_type);
    contract
        .required
        .iter()
        .chain(contract.optional)
        .copied()
        .collect()
}

/// The keys one node type requires.
fn required_configuration_keys(node_type: &str) -> BTreeSet<&str> {
    node_contract(node_type).required.iter().copied().collect()
}

/// Whether a node type accepts no configuration at all.
fn accepts_no_configuration(node_type: &str) -> bool {
    let contract = node_contract(node_type);
    contract.required.is_empty() && contract.optional.is_empty()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LegacySettingsDocumentV1 {
    pub schema_version: u64,
    pub appearance: String,
    pub portable_history_enabled: bool,
    pub project_roots: Vec<String>,
    pub provider: ProviderDocument,
}

pub(crate) type SettingsDocument = SettingsConfigurationV2;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ProviderDocument {
    pub base_url: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_endpoint: Option<String>,
    #[serde(default)]
    pub credential_fields: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_revision: Option<u64>,
}

#[derive(Clone)]
pub(crate) struct CanonicalDocuments {
    repository: RepositoryRoot,
    /// The stored Settings document version, advanced by every write: a caller's
    /// edit and a host-owned change such as the remembered Chat defaults or the
    /// window placement. Every optimistic fence compares against this one value,
    /// and an editor that lost the race rebases its draft on the newer document.
    settings_version: u64,
    settings: SettingsDocument,
    library_version: u64,
    default_workflow_id: String,
    workflows: BTreeMap<String, StoredWorkflowState>,
}

#[derive(Clone, Debug)]
struct StoredWorkflowState {
    version: u64,
    document: Value,
    editable: bool,
}

/// Build-time workflow assets. The runtime treats these exactly like imported
/// JSON documents; neither identity, graph shape, nor default selection is
/// duplicated in Rust.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BundledWorkflowLibrary {
    schema_version: u64,
    default_workflow_id: String,
    creation_default_template_id: String,
    workflows: Vec<BundledWorkflowTemplate>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BundledWorkflowTemplate {
    template_id: String,
    seed_on_fresh_profile: bool,
    document: Value,
}

impl CanonicalDocuments {
    pub(crate) fn open(data_root: &Path) -> Result<Self, String> {
        let repository = RepositoryRoot::open(data_root.join("documents"))
            .map_err(|error| format!("cannot open desktop document store: {error}"))?;
        let bundled = bundled_workflow_library()?;
        let (settings_version, settings) = load_or_create_settings(&repository)?;
        let (workflows, fresh_profile) = load_or_create_workflows(&repository, &bundled)?;
        let (library_version, default_workflow_id) =
            load_or_create_workflow_library(&repository, &workflows, &bundled, fresh_profile)?;
        let default_workflow_id = if workflows.contains_key(default_workflow_id.as_str()) {
            default_workflow_id
        } else {
            workflows
                .keys()
                .next()
                .ok_or_else(|| "workflow library contains no workflow documents".to_owned())?
                .clone()
        };
        Ok(Self {
            repository,
            settings_version,
            settings,
            library_version,
            default_workflow_id,
            workflows,
        })
    }

    pub(crate) fn settings(&self) -> &SettingsDocument {
        &self.settings
    }

    /// Version fence for Settings writes without building a UI snapshot.
    pub(crate) fn settings_version(&self) -> u64 {
        self.settings_version
    }

    /// Absolute runtime data root that owns this document repository.
    pub(crate) fn data_root(&self) -> &Path {
        self.repository
            .path()
            .parent()
            .unwrap_or_else(|| self.repository.path())
    }

    pub(crate) fn settings_snapshot(&self, health: &ProviderHealth) -> SettingsSnapshot {
        let provider = legacy_provider(&self.settings);
        SettingsSnapshot {
            version: self.settings_version,
            appearance: appearance_name(self.settings.appearance.mode).into(),
            portable_history_enabled: self.settings.data.portable_history_enabled,
            project_roots: self
                .settings
                .projects
                .iter()
                .map(|project| project.workspace.location.clone())
                .collect(),
            provider: ProviderSettingsSnapshot {
                base_url: provider.base_url,
                model: provider.model,
                credential_configured: provider.credential_ref.is_some(),
                state: health.state.clone(),
                detail: health.detail.clone(),
            },
        }
    }

    /// Persists one Settings change under an optimistic lock on the stored
    /// document version.
    ///
    /// The caller of a Settings edit passes the document version it read; a
    /// host-owned change such as the remembered Chat defaults or the window
    /// placement passes the version the host already holds.
    pub(crate) fn save_settings(
        &mut self,
        expected_version: u64,
        mut settings: SettingsDocument,
    ) -> Result<u64, String> {
        if expected_version != self.settings_version {
            return Err(format!(
                "settings version conflict: expected {expected_version}, actual {}",
                self.settings_version
            ));
        }
        settings.validate()?;
        let document = json_document(&settings)?;
        let saved = self
            .repository
            .save(
                DocumentKind::Configuration,
                SETTINGS_ID,
                Some(expected_version),
                &document,
            )
            .map_err(|error| format!("cannot commit settings: {error}"))?;
        self.settings_version = saved.version;
        self.settings = settings;
        Ok(saved.version)
    }

    /// Records the Chat selections a new Chat should start from.
    ///
    /// This is a host-owned convenience cache, not a Settings edit: it runs with
    /// the version the host already holds, is never submitted by the Settings
    /// editor, and a failure leaves the previous defaults in place rather than
    /// failing the turn that recorded them.
    pub(crate) fn remember_chat_defaults(
        &mut self,
        defaults: ChatDefaultsConfigurationV2,
    ) -> Result<(), String> {
        if self.settings.chat_defaults == defaults {
            return Ok(());
        }
        let mut settings = self.settings.clone();
        settings.chat_defaults = defaults;
        // A host-owned write still advances the document version, because the
        // Settings editor and the credential reconciliation both fence on it.
        // Remembering a selection happens once per changed selection, so this is
        // not a hot path, and the editor simply reads the new version on its next
        // snapshot.
        self.save_settings(self.settings_version, settings)
            .map(|_| ())
    }

    /// The persisted desktop window placement and panel separators.
    pub(crate) fn layout(&self) -> LayoutConfigurationV2 {
        self.settings.layout.clone()
    }

    /// Persists the desktop window placement and panel separators.
    ///
    /// This is a host-owned write: it advances the stored document without
    /// requiring a Settings edit, and an unusable placement is discarded rather
    /// than written, so a bad measurement can never make the app unopenable.
    pub(crate) fn update_layout(&mut self, layout: LayoutConfigurationV2) -> Result<(), String> {
        let mut settings = self.settings.clone();
        settings.layout = layout;
        if settings.layout.validate().is_err() {
            return Err("desktop layout is outside its persisted bounds".into());
        }
        self.save_settings(self.settings_version, settings)
            .map(|_| ())
    }

    /// The stored delegated-subagent tab presentation preference.
    pub(crate) fn subagent_view(&self) -> SubagentViewPreferenceV1 {
        self.settings.subagents
    }

    /// Persists the delegated-subagent tab presentation preference under the
    /// caller's expected document version, so a stale write is rejected rather
    /// than silently overwriting a newer Settings edit.
    pub(crate) fn update_subagent_view(
        &mut self,
        subagents: SubagentViewPreferenceV1,
        expected_version: u64,
    ) -> Result<(), String> {
        let mut settings = self.settings.clone();
        settings.subagents = subagents;
        self.save_settings(expected_version, settings).map(|_| ())
    }

    pub(crate) fn workflow_snapshot_for(&self, workflow_id: &str) -> WorkflowSnapshot {
        match self.workflows.get(workflow_id) {
            Some(state) => WorkflowSnapshot {
                version: state.version,
                document: state.document.clone(),
                editable: state.editable,
                // The execution verdict needs Settings and the capability view,
                // so the service layer fills it where it is asked for.
                execution_verdict: None,
            },
            None => WorkflowSnapshot {
                version: 0,
                document: Value::Null,
                editable: false,
                execution_verdict: None,
            },
        }
    }

    pub(crate) fn workflow_library(&self) -> WorkflowLibrarySnapshot {
        WorkflowLibrarySnapshot {
            version: self.library_version,
            default_workflow_id: self.default_workflow_id.clone(),
            entries: self
                .workflows
                .iter()
                .map(|(id, state)| WorkflowEntryDto {
                    id: id.clone(),
                    name: workflow_display_name(&state.document, id),
                    version: state.version,
                    editable: state.editable,
                    is_default: *id == self.default_workflow_id,
                })
                .collect(),
        }
    }

    pub(crate) fn save_workflow(
        &mut self,
        expected_version: u64,
        workflow: Value,
    ) -> Result<u64, String> {
        let workflow_id = self.default_workflow_id.clone();
        self.save_workflow_document(&workflow_id, expected_version, workflow)
    }

    pub(crate) fn save_workflow_document(
        &mut self,
        workflow_id: &str,
        expected_version: u64,
        workflow: Value,
    ) -> Result<u64, String> {
        let workflow = super::workflow_capabilities::portable_document(&workflow, self.settings());
        let state = self.workflows.get(workflow_id).ok_or_else(|| {
            format!("workflow '{workflow_id}' does not exist in the workflow library")
        })?;
        if expected_version != state.version {
            return Err(format!(
                "workflow version conflict: expected {expected_version}, actual {}",
                state.version
            ));
        }
        if !state.editable {
            return Err(
                "stored workflow uses an inspectable read-only schema and cannot be overwritten"
                    .into(),
            );
        }
        validate_editable_workflow_graph(&workflow)?;
        if workflow.get("id").and_then(Value::as_str) != Some(workflow_id) {
            return Err(format!(
                "workflow document id must remain '{workflow_id}' when saving this library entry"
            ));
        }
        // The workflow's own Name property is what every dropdown shows, so a
        // save may rename its entry but may not make two entries share a name.
        if let Some(name) = workflow.get("name").and_then(Value::as_str) {
            self.require_unused_workflow_name(name, Some(workflow_id))?;
        }
        if validate_v1_executable_catalog(&workflow).is_ok()
            && serde_json::to_vec(&workflow)
                .map_err(|error| format!("cannot encode workflow: {error}"))?
                .len()
                > MAXIMUM_WORKFLOW_SNAPSHOT_BYTES
        {
            return Err("workflow exceeds the executable 128 KiB persistence bound".into());
        }
        let document = json_document(&workflow)?;
        let saved = self
            .repository
            .save(
                DocumentKind::Workflow,
                workflow_id,
                Some(expected_version),
                &document,
            )
            .map_err(|error| format!("cannot commit workflow: {error}"))?;
        self.workflows.insert(
            workflow_id.to_owned(),
            StoredWorkflowState {
                version: saved.version,
                document: workflow,
                editable: true,
            },
        );
        Ok(saved.version)
    }

    pub(crate) fn create_workflow(
        &mut self,
        name: &str,
        template: Option<&str>,
    ) -> Result<(String, u64), String> {
        validate_workflow_name(name)?;
        self.require_unused_workflow_name(name, None)?;
        let workflow_id = self.next_custom_workflow_id()?;
        let bundled = bundled_workflow_library()?;
        let template_id = template.unwrap_or(&bundled.creation_default_template_id);
        let mut document = bundled
            .workflows
            .iter()
            .find(|candidate| candidate.template_id == template_id)
            .map(|candidate| candidate.document.clone())
            .ok_or_else(|| format!("unknown bundled workflow template '{template_id}'"))?;
        document["id"] = Value::String(workflow_id.clone());
        document["name"] = Value::String(name.to_owned());
        let saved = self
            .repository
            .save(
                DocumentKind::Workflow,
                &workflow_id,
                None,
                &json_document(&document)?,
            )
            .map_err(|error| format!("cannot create workflow: {error}"))?;
        self.workflows.insert(
            workflow_id.clone(),
            StoredWorkflowState {
                version: saved.version,
                document,
                editable: true,
            },
        );
        Ok((workflow_id, saved.version))
    }

    /// Stores one complete document as a new named workflow: Save As and Import.
    ///
    /// The document becomes a new JSON document in the Aworkit workflow folder
    /// under the entered name, so every workflow dropdown lists it and it can be
    /// opened, saved, exported and deleted like any other entry. A name another
    /// workflow already shows, a document that is not a JSON object, and a
    /// document this build cannot store are each refused before anything is
    /// written, so a refusal leaves the folder exactly as it was.
    pub(crate) fn save_workflow_as(
        &mut self,
        name: &str,
        document: Value,
    ) -> Result<(String, u64), String> {
        let document = super::workflow_capabilities::portable_document(&document, self.settings());
        validate_workflow_name(name)?;
        self.require_unused_workflow_name(name, None)?;
        if document.get("schemaVersion").and_then(Value::as_u64)
            != Some(SUPPORTED_WORKFLOW_SCHEMA_VERSION)
        {
            return Err(format!(
                "only schema version {SUPPORTED_WORKFLOW_SCHEMA_VERSION} workflow documents can be stored as a new workflow"
            ));
        }
        validate_editable_workflow_graph(&document)?;
        let Value::Object(mut stored) = document else {
            return Err("a workflow document must be a JSON object".into());
        };
        let workflow_id = self.next_custom_workflow_id()?;
        stored.insert("id".to_owned(), Value::String(workflow_id.clone()));
        stored.insert("name".to_owned(), Value::String(name.trim().to_owned()));
        let stored = Value::Object(stored);
        let saved = self
            .repository
            .save(
                DocumentKind::Workflow,
                &workflow_id,
                None,
                &json_document(&stored)?,
            )
            .map_err(|error| format!("cannot save workflow as '{}': {error}", name.trim()))?;
        self.workflows.insert(
            workflow_id.clone(),
            StoredWorkflowState {
                version: saved.version,
                document: stored,
                editable: true,
            },
        );
        Ok((workflow_id, saved.version))
    }

    pub(crate) fn rename_workflow(&mut self, workflow_id: &str, name: &str) -> Result<u64, String> {
        validate_workflow_name(name)?;
        self.require_unused_workflow_name(name, Some(workflow_id))?;
        let state = self.workflows.get(workflow_id).ok_or_else(|| {
            format!("workflow '{workflow_id}' does not exist in the workflow library")
        })?;
        if !state.editable {
            return Err("stored workflow is inspectable and read-only".into());
        }
        let mut document = state.document.clone();
        document["name"] = Value::String(name.to_owned());
        let saved = self
            .repository
            .save(
                DocumentKind::Workflow,
                workflow_id,
                Some(state.version),
                &json_document(&document)?,
            )
            .map_err(|error| format!("cannot rename workflow: {error}"))?;
        self.workflows.insert(
            workflow_id.to_owned(),
            StoredWorkflowState {
                version: saved.version,
                document,
                editable: true,
            },
        );
        Ok(saved.version)
    }

    pub(crate) fn duplicate_workflow(
        &mut self,
        workflow_id: &str,
        name: &str,
    ) -> Result<(String, u64), String> {
        validate_workflow_name(name)?;
        self.require_unused_workflow_name(name, None)?;
        let state = self.workflows.get(workflow_id).ok_or_else(|| {
            format!("workflow '{workflow_id}' does not exist in the workflow library")
        })?;
        if !state.editable {
            return Err("stored workflow is inspectable and cannot be duplicated".into());
        }
        let new_id = self.next_custom_workflow_id()?;
        let mut document = state.document.clone();
        document["id"] = Value::String(new_id.clone());
        document["name"] = Value::String(name.to_owned());
        let saved = self
            .repository
            .save(
                DocumentKind::Workflow,
                &new_id,
                None,
                &json_document(&document)?,
            )
            .map_err(|error| format!("cannot duplicate workflow: {error}"))?;
        self.workflows.insert(
            new_id.clone(),
            StoredWorkflowState {
                version: saved.version,
                document,
                editable: true,
            },
        );
        Ok((new_id, saved.version))
    }

    pub(crate) fn delete_workflow(&mut self, workflow_id: &str) -> Result<(), String> {
        if workflow_id == self.default_workflow_id {
            return Err("the default workflow cannot be deleted".into());
        }
        if self.workflows.len() <= 1 {
            return Err("at least one workflow must remain in the workflow library".into());
        }
        let state = self.workflows.get(workflow_id).ok_or_else(|| {
            format!("workflow '{workflow_id}' does not exist in the workflow library")
        })?;
        self.repository
            .delete(DocumentKind::Workflow, workflow_id, Some(state.version))
            .map_err(|error| format!("cannot delete workflow: {error}"))?;
        self.workflows.remove(workflow_id);
        Ok(())
    }

    pub(crate) fn set_default_workflow(&mut self, workflow_id: &str) -> Result<u64, String> {
        if !self.workflows.contains_key(workflow_id) {
            return Err(format!(
                "workflow '{workflow_id}' does not exist in the workflow library"
            ));
        }
        if self.default_workflow_id == workflow_id {
            return Ok(self.library_version);
        }
        self.persist_default_workflow(workflow_id)
    }

    /// Refuses a name another stored workflow already shows.
    ///
    /// A workflow name is what every dropdown shows, so two entries with the
    /// same name would be indistinguishable; the comparison ignores case and
    /// surrounding whitespace. `except` names the entry that may keep the name.
    fn require_unused_workflow_name(&self, name: &str, except: Option<&str>) -> Result<(), String> {
        let wanted = name.trim().to_lowercase();
        let taken = self.workflows.iter().any(|(id, state)| {
            except != Some(id.as_str())
                && workflow_display_name(&state.document, id)
                    .trim()
                    .to_lowercase()
                    == wanted
        });
        if taken {
            return Err(format!(
                "a workflow named '{}' already exists in the workflow library",
                name.trim()
            ));
        }
        Ok(())
    }

    fn persist_default_workflow(&mut self, workflow_id: &str) -> Result<u64, String> {
        let library = json!({
            "schemaVersion": WORKFLOW_LIBRARY_SCHEMA_VERSION,
            "defaultWorkflowId": workflow_id,
        });
        let saved = self
            .repository
            .save(
                DocumentKind::Configuration,
                WORKFLOW_LIBRARY_ID,
                (self.library_version > 0).then_some(self.library_version),
                &json_document(&library)?,
            )
            .map_err(|error| format!("cannot commit workflow library default: {error}"))?;
        self.library_version = saved.version;
        self.default_workflow_id = workflow_id.to_owned();
        Ok(saved.version)
    }

    fn next_custom_workflow_id(&self) -> Result<String, String> {
        for index in 1..=10_000_u32 {
            let candidate = format!("workflow.custom.{index}");
            if !self.workflows.contains_key(&candidate)
                && StableId::parse(candidate.clone()).is_ok()
            {
                return Ok(candidate);
            }
        }
        Err("workflow library id space is exhausted".into())
    }

    pub(crate) fn require_executable_workflow(&self, workflow_id: &str) -> Result<(), String> {
        let workflow = self
            .workflows
            .get(workflow_id)
            .map(|state| state.document.clone())
            .unwrap_or(Value::Null);
        validate_executable_snapshot(&workflow)
    }

    pub(crate) fn legacy_provider(&self) -> ProviderDocument {
        legacy_provider(&self.settings)
    }
}

fn load_or_create_settings(repository: &RepositoryRoot) -> Result<(u64, SettingsDocument), String> {
    match repository
        .load(DocumentKind::Configuration, SETTINGS_ID)
        .map_err(|error| format!("cannot load settings: {error}"))?
    {
        Some(stored) => load_or_migrate_settings(repository, stored),
        None => {
            let settings = SettingsDocument::default();
            let saved = repository
                .save(
                    DocumentKind::Configuration,
                    SETTINGS_ID,
                    None,
                    &json_document(&settings)?,
                )
                .map_err(|error| format!("cannot create settings: {error}"))?;
            Ok((saved.version, settings))
        }
    }
}

fn load_or_migrate_settings(
    repository: &RepositoryRoot,
    stored: StoredDocument,
) -> Result<(u64, SettingsDocument), String> {
    let value = stored_value_ref(&stored, "settings")?;
    let schema_version = value
        .get("schemaVersion")
        .and_then(Value::as_u64)
        .ok_or_else(|| "stored settings document has no numeric schemaVersion".to_owned())?;
    match schema_version {
        1 => {
            let legacy: LegacySettingsDocumentV1 = decode_ref(&stored, "settings")?;
            let mut settings = migrate_v1(legacy)?;
            settings.disable_inactive_runtime_controls();
            settings.validate()?;
            let saved = repository
                .save(
                    DocumentKind::Configuration,
                    SETTINGS_ID,
                    Some(stored.version),
                    &json_document(&settings)?,
                )
                .map_err(|error| format!("cannot commit Settings v1 to v2 migration: {error}"))?;
            Ok((saved.version, settings))
        }
        version if version == u64::from(SETTINGS_SCHEMA_VERSION_V2) => {
            // Human-edited Settings keeps typo detection even though the shared
            // tool-configuration type now drops unknown keys for frozen records.
            super::settings_v2::reject_unknown_tool_fields(&value)
                .map_err(|error| format!("stored settings document is invalid: {error}"))?;
            let mut settings: SettingsDocument = decode_ref(&stored, "settings")?;
            let repaired = settings.disable_inactive_runtime_controls()
                | settings.normalize_legacy_project_tool_limits()
                | settings.normalize_legacy_agent_turn_limits()
                | settings.normalize_legacy_web_search_configuration()
                | settings.normalize_legacy_image_tool()
                | settings.normalize_legacy_file_tools()
                | settings.enable_bundled_tools_once()
                | settings.reconcile_builtin_tools();
            settings.validate()?;
            if repaired {
                let saved = repository
                    .save(
                        DocumentKind::Configuration,
                        SETTINGS_ID,
                        Some(stored.version),
                        &json_document(&settings)?,
                    )
                    .map_err(|error| {
                        format!("cannot disable unsupported persisted Settings controls: {error}")
                    })?;
                Ok((saved.version, settings))
            } else {
                Ok((stored.version, settings))
            }
        }
        version => Err(format!(
            "stored settings schemaVersion {version} is unsupported; this build supports v1 migration and v{SETTINGS_SCHEMA_VERSION_V2}"
        )),
    }
}

fn migrate_v1(legacy: LegacySettingsDocumentV1) -> Result<SettingsDocument, String> {
    if legacy.schema_version != 1 {
        return Err("Settings v1 migration received a non-v1 document".into());
    }
    let mut settings = SettingsDocument {
        appearance: AppearanceConfigurationV2 {
            mode: parse_legacy_appearance(&legacy.appearance)?,
            font_scale: 1.0,
        },
        data: super::settings_v2::DataConfigurationV2 {
            portable_history_enabled: false,
            ..super::settings_v2::DataConfigurationV2::default()
        },
        projects: legacy
            .project_roots
            .into_iter()
            .enumerate()
            .map(|(index, location)| ProjectConfigurationV2 {
                id: format!("project.migrated.{}", index + 1),
                name: format!("Migrated project {}", index + 1),
                workspace: WorkspaceConfigurationV2 {
                    kind: WorkspaceKindV2::LocalDirectory,
                    location,
                },
                default_workflow_id: None,
                portable_history_enabled: false,
            })
            .collect(),
        ..SettingsDocument::default()
    };
    let provider = legacy.provider;
    let has_provider = !provider.base_url.is_empty() || !provider.model.is_empty();
    if !has_provider {
        if provider.credential_ref.is_some() {
            return Err("Settings v1 contains a credential without a configured provider".into());
        }
        return Ok(settings);
    }
    if provider.base_url.is_empty() || provider.model.is_empty() {
        return Err(
            "Settings v1 provider endpoint and model must either both be set or both be empty"
                .into(),
        );
    }
    if let Some(reference) = provider.credential_ref.as_deref() {
        let revision = provider.credential_revision.ok_or_else(|| {
            "Settings v1 credential reference has no metadata revision".to_owned()
        })?;
        let endpoint = provider
            .credential_endpoint
            .clone()
            .ok_or_else(|| "Settings v1 credential reference has no endpoint binding".to_owned())?;
        if provider.credential_fields.is_empty() {
            return Err("Settings v1 credential reference has no field metadata".into());
        }
        settings
            .credentials
            .push(CredentialMetadataConfigurationV2 {
                credential_ref: reference.into(),
                label: "Migrated provider credential".into(),
                kind: "api_key".into(),
                field_names: provider.credential_fields.clone(),
                revision,
                bound_provider_id: Some("provider.primary".into()),
                bound_endpoint: Some(endpoint),
            });
    }
    settings.providers.push(ProviderConfigurationV2 {
        id: "provider.primary".into(),
        name: "Primary provider".into(),
        kind: "openai_compatible".into(),
        base_url: provider.base_url,
        enabled: true,
        credential_ref: provider.credential_ref,
        models: vec![ModelConfigurationV2 {
            id: "model.primary".into(),
            name: provider.model.clone(),
            remote_id: provider.model,
            enabled: true,
            context_window: None,
            max_output_tokens: None,
            compaction: None,
            input_usd_per_million: None,
            output_usd_per_million: None,
            capabilities: vec!["text".into(), "tools".into()],
            parameters: BTreeMap::new(),
        }],
        configuration: BTreeMap::new(),
    });
    let target = ModelTargetV2 {
        provider_id: "provider.primary".into(),
        model_id: "model.primary".into(),
    };
    for tier in &mut settings.model_tiers {
        tier.resolution = ModelTierResolutionV2::Exact {
            target: target.clone(),
        };
    }
    Ok(settings)
}

fn legacy_provider(settings: &SettingsDocument) -> ProviderDocument {
    let provider = settings
        .providers
        .iter()
        .find(|provider| provider.id == "provider.primary" && provider.enabled)
        .or_else(|| settings.providers.iter().find(|provider| provider.enabled));
    let Some(provider) = provider else {
        return ProviderDocument::default();
    };
    let model = provider
        .models
        .iter()
        .find(|model| model.id == "model.primary")
        .or_else(|| provider.models.iter().find(|model| model.enabled));
    let credential = provider
        .credential_ref
        .as_deref()
        .and_then(|reference| settings.credential(reference));
    ProviderDocument {
        base_url: provider.base_url.clone(),
        model: model.map_or_else(String::new, |model| model.remote_id.clone()),
        credential_ref: provider.credential_ref.clone(),
        credential_endpoint: credential.and_then(|credential| credential.bound_endpoint.clone()),
        credential_fields: credential
            .map_or_else(Vec::new, |credential| credential.field_names.clone()),
        credential_revision: credential.map(|credential| credential.revision),
    }
}

fn appearance_name(mode: AppearanceModeV2) -> &'static str {
    match mode {
        AppearanceModeV2::System => "system",
        AppearanceModeV2::Light => "light",
        AppearanceModeV2::Dark => "dark",
    }
}

fn parse_legacy_appearance(value: &str) -> Result<AppearanceModeV2, String> {
    match value {
        "system" => Ok(AppearanceModeV2::System),
        "light" => Ok(AppearanceModeV2::Light),
        "dark" => Ok(AppearanceModeV2::Dark),
        _ => Err(format!(
            "Settings v1 appearance '{value}' is invalid; expected system, light, or dark"
        )),
    }
}

fn load_or_create_workflows(
    repository: &RepositoryRoot,
    bundled: &BundledWorkflowLibrary,
) -> Result<(BTreeMap<String, StoredWorkflowState>, bool), String> {
    let mut workflows = BTreeMap::new();
    for (id, version, _schema) in repository
        .list(DocumentKind::Workflow)
        .map_err(|error| format!("cannot list workflow library: {error}"))?
    {
        let Some(stored) = repository
            .load(DocumentKind::Workflow, &id)
            .map_err(|error| format!("cannot load workflow '{id}': {error}"))?
        else {
            continue;
        };
        let editable = stored.access == DocumentAccessMode::Editable;
        let mut document = stored_value(stored, "workflow")?;
        let migrated = if editable {
            let rescue_migrated = migrate_rescue_model_node(&mut document);
            let plan_migrated = migrate_standard_agent_plan_contract(&mut document);
            let persona_migrated = super::tool_registry::migrate_persona(&mut document);
            let triage_migrated = migrate_triage_router_classifier(&mut document);
            let aggregate_limits_migrated =
                migrate_agent_aggregate_limits(&mut document) || persona_migrated;
            rescue_migrated || plan_migrated || aggregate_limits_migrated || triage_migrated
        } else {
            false
        };
        if migrated {
            let saved = repository
                .save(
                    DocumentKind::Workflow,
                    &id,
                    Some(version),
                    &json_document(&document)?,
                )
                .map_err(|error| format!("cannot migrate built-in workflow contract: {error}"))?;
            workflows.insert(
                id,
                StoredWorkflowState {
                    version: saved.version,
                    document,
                    editable: true,
                },
            );
        } else {
            workflows.insert(
                id,
                StoredWorkflowState {
                    version,
                    document,
                    editable,
                },
            );
        }
    }
    let fresh_profile = workflows.is_empty();
    if fresh_profile {
        for template in bundled
            .workflows
            .iter()
            .filter(|template| template.seed_on_fresh_profile)
        {
            let document = template.document.clone();
            let workflow_id = document
                .get("id")
                .and_then(Value::as_str)
                .expect("validated bundled workflow id");
            let workflow_name = workflow_display_name(&document, workflow_id);
            let saved = repository
                .save(
                    DocumentKind::Workflow,
                    workflow_id,
                    None,
                    &json_document(&document)?,
                )
                .map_err(|error| {
                    format!("cannot create bundled workflow '{workflow_name}': {error}")
                })?;
            workflows.insert(
                workflow_id.to_owned(),
                StoredWorkflowState {
                    version: saved.version,
                    document,
                    editable: true,
                },
            );
        }
    }
    Ok((workflows, fresh_profile))
}

/// Loads or creates the small secret-free workflow-library configuration
/// document holding the per-profile default workflow selection. A fresh
/// profile takes its initial selection from the checked-in JSON bundle; an
/// existing profile without a library document keeps its first stored entry.
fn load_or_create_workflow_library(
    repository: &RepositoryRoot,
    workflows: &BTreeMap<String, StoredWorkflowState>,
    bundled: &BundledWorkflowLibrary,
    fresh_profile: bool,
) -> Result<(u64, String), String> {
    match repository
        .load(DocumentKind::Configuration, WORKFLOW_LIBRARY_ID)
        .map_err(|error| format!("cannot load workflow library: {error}"))?
    {
        Some(stored) => {
            let value = stored_value(stored, "workflow library")?;
            let default_workflow_id = value
                .get("defaultWorkflowId")
                .and_then(Value::as_str)
                .filter(|id| StableId::parse((*id).to_owned()).is_ok())
                .ok_or_else(|| {
                    "stored workflow library has no valid defaultWorkflowId".to_owned()
                })?;
            Ok((1, default_workflow_id.to_owned()))
        }
        None => {
            let default_workflow_id = if fresh_profile
                && workflows.contains_key(&bundled.default_workflow_id)
            {
                bundled.default_workflow_id.clone()
            } else {
                workflows
                    .keys()
                    .next()
                    .ok_or_else(|| "workflow library contains no workflow documents".to_owned())?
                    .clone()
            };
            let library = json!({
                "schemaVersion": WORKFLOW_LIBRARY_SCHEMA_VERSION,
                "defaultWorkflowId": &default_workflow_id,
            });
            let saved = repository
                .save(
                    DocumentKind::Configuration,
                    WORKFLOW_LIBRARY_ID,
                    None,
                    &json_document(&library)?,
                )
                .map_err(|error| format!("cannot create workflow library: {error}"))?;
            Ok((saved.version, default_workflow_id))
        }
    }
}

fn bundled_workflow_library() -> Result<BundledWorkflowLibrary, String> {
    let bundled: BundledWorkflowLibrary = serde_json::from_str(BUNDLED_WORKFLOW_LIBRARY_JSON)
        .map_err(|error| format!("bundled workflow JSON is invalid: {error}"))?;
    if bundled.schema_version != WORKFLOW_LIBRARY_SCHEMA_VERSION {
        return Err(format!(
            "bundled workflow library schema {} is unsupported",
            bundled.schema_version
        ));
    }
    let mut template_ids = BTreeSet::new();
    let mut workflow_ids = BTreeSet::new();
    for template in &bundled.workflows {
        if StableId::parse(template.template_id.clone()).is_err()
            || !template_ids.insert(template.template_id.clone())
        {
            return Err("bundled workflow template IDs must be unique StableIds".into());
        }
        validate_editable_workflow_graph(&template.document)
            .map_err(|error| format!("bundled workflow '{}': {error}", template.template_id))?;
        let workflow_id = template
            .document
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                format!(
                    "bundled workflow '{}' has no document id",
                    template.template_id
                )
            })?;
        if !workflow_ids.insert(workflow_id.to_owned()) {
            return Err(format!(
                "bundled workflow document id '{workflow_id}' is duplicated"
            ));
        }
        if template.seed_on_fresh_profile {
            validate_v1_executable_catalog(&template.document)
                .map_err(|error| format!("bundled workflow '{}': {error}", template.template_id))?;
        }
    }
    if !bundled.workflows.iter().any(|template| {
        template.seed_on_fresh_profile
            && template.document.get("id").and_then(Value::as_str)
                == Some(bundled.default_workflow_id.as_str())
    }) {
        return Err("bundled defaultWorkflowId must reference a seeded workflow document".into());
    }
    if !bundled
        .workflows
        .iter()
        .any(|template| template.template_id == bundled.creation_default_template_id)
    {
        return Err("bundled creationDefaultTemplateId must reference a workflow template".into());
    }
    Ok(bundled)
}

#[cfg(test)]
pub(crate) fn bundled_workflow_template(template_id: &str) -> Result<Value, String> {
    bundled_workflow_library()?
        .workflows
        .into_iter()
        .find(|template| template.template_id == template_id)
        .map(|template| template.document)
        .ok_or_else(|| format!("unknown bundled workflow template '{template_id}'"))
}

fn validate_workflow_name(name: &str) -> Result<(), String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("workflow name is required".into());
    }
    if trimmed.len() > MAXIMUM_WORKFLOW_NAME_BYTES || trimmed.contains('\0') {
        return Err(format!(
            "workflow name must be at most {MAXIMUM_WORKFLOW_NAME_BYTES} bytes without NUL"
        ));
    }
    Ok(())
}

fn workflow_display_name(document: &Value, fallback_id: &str) -> String {
    document
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| fallback_id.to_owned())
}

fn decode_ref<T: for<'de> Deserialize<'de>>(
    stored: &StoredDocument,
    label: &str,
) -> Result<T, String> {
    serde_json::from_slice(stored.document.raw_json())
        .map_err(|error| format!("stored {label} document is invalid: {error}"))
}

fn stored_value_ref(stored: &StoredDocument, label: &str) -> Result<Value, String> {
    stored
        .document
        .value()
        .map_err(|error| format!("stored {label} document is invalid: {error}"))
}

fn stored_value(stored: StoredDocument, label: &str) -> Result<Value, String> {
    stored
        .document
        .value()
        .map_err(|error| format!("stored {label} document is invalid: {error}"))
}

fn json_document(value: &impl Serialize) -> Result<JsonDocument, String> {
    let bytes = serde_json::to_vec(value)
        .map_err(|error| format!("cannot serialize canonical document: {error}"))?;
    JsonDocument::parse(bytes)
        .map_err(|error| format!("cannot validate canonical document: {error}"))
}

pub(crate) fn validate_workflow_document(document: &Value) -> Result<(), String> {
    let object = document
        .as_object()
        .ok_or_else(|| "workflow document must be an object".to_owned())?;
    if object
        .get("schemaVersion")
        .and_then(Value::as_u64)
        .filter(|version| *version > 0)
        .is_none()
        || !object.get("nodes").is_some_and(Value::is_array)
        || !object.get("edges").is_some_and(Value::is_array)
    {
        return Err(
            "workflow document requires a positive schemaVersion plus nodes and edges arrays"
                .into(),
        );
    }
    Ok(())
}

fn validate_editable_workflow_graph(document: &Value) -> Result<(), String> {
    validate_workflow_document(document)?;
    let schema_version = document["schemaVersion"]
        .as_u64()
        .expect("validated workflow schemaVersion");
    if schema_version != SUPPORTED_WORKFLOW_SCHEMA_VERSION {
        return Err(format!(
            "workflow schemaVersion {schema_version} is inspectable but not editable; this build supports v{SUPPORTED_WORKFLOW_SCHEMA_VERSION}"
        ));
    }

    let nodes = document["nodes"]
        .as_array()
        .expect("validated workflow nodes");
    let mut node_ids = BTreeSet::new();
    for (index, node) in nodes.iter().enumerate() {
        let object = node
            .as_object()
            .ok_or_else(|| format!("workflow node {index} must be an object"))?;
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| format!("workflow node {index} requires a non-empty string id"))?;
        object
            .get("type")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| format!("workflow node '{id}' requires a non-empty string type"))?;
        if !node_ids.insert(id.to_owned()) {
            return Err(format!("workflow contains duplicate node id '{id}'"));
        }
        if object
            .get("configuration")
            .is_some_and(|configuration| !configuration.is_object())
        {
            return Err(format!(
                "workflow node '{id}' configuration must be a JSON object"
            ));
        }
    }

    let edges = document["edges"]
        .as_array()
        .expect("validated workflow edges");
    let mut edge_ids = BTreeSet::new();
    for (index, edge) in edges.iter().enumerate() {
        let object = edge
            .as_object()
            .ok_or_else(|| format!("workflow transition {index} must be an object"))?;
        if let Some(id) = object.get("id") {
            let id = id
                .as_str()
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| {
                    format!("workflow transition {index} id must be a non-empty string")
                })?;
            if !edge_ids.insert(id.to_owned()) {
                return Err(format!("workflow contains duplicate transition id '{id}'"));
            }
        }
        let source = object
            .get("source")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| format!("workflow transition {index} requires a source node id"))?;
        let target = object
            .get("target")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| format!("workflow transition {index} requires a target node id"))?;
        if !node_ids.contains(source) {
            return Err(format!(
                "workflow transition {index} source '{source}' does not exist"
            ));
        }
        if !node_ids.contains(target) {
            return Err(format!(
                "workflow transition {index} target '{target}' does not exist"
            ));
        }
    }
    Ok(())
}

fn exact_legacy_rescue_graph(document: &Value, middle_id: &str, middle_type: &str) -> bool {
    let nodes = document["nodes"]
        .as_array()
        .expect("validated workflow nodes");
    let edges = document["edges"]
        .as_array()
        .expect("validated workflow edges");
    let required_nodes = [
        ("input.1", "input"),
        (middle_id, middle_type),
        ("output.1", "output"),
        ("wait.1", "wait"),
    ];
    let nodes_match = nodes.len() == required_nodes.len()
        && required_nodes.iter().all(|(id, kind)| {
            nodes
                .iter()
                .filter(|node| {
                    node.get("id").and_then(Value::as_str) == Some(*id)
                        && node.get("type").and_then(Value::as_str) == Some(*kind)
                })
                .count()
                == 1
        });
    let required_edges = [
        ("input.1", middle_id),
        (middle_id, "output.1"),
        ("output.1", "wait.1"),
    ];
    let edges_match = edges.len() == required_edges.len()
        && required_edges.iter().all(|(source, target)| {
            edges
                .iter()
                .filter(|edge| {
                    edge.get("source").and_then(Value::as_str) == Some(*source)
                        && edge.get("target").and_then(Value::as_str) == Some(*target)
                })
                .count()
                == 1
        });
    nodes_match && edges_match
}

fn migrate_rescue_model_node(document: &mut Value) -> bool {
    if validate_workflow_document(document).is_err()
        || !exact_legacy_rescue_graph(document, "model.1", "model")
    {
        return false;
    }
    let nodes = document["nodes"]
        .as_array_mut()
        .expect("validated workflow nodes");
    if let Some(model) = nodes
        .iter_mut()
        .find(|node| node.get("id").and_then(Value::as_str) == Some("model.1"))
        .and_then(Value::as_object_mut)
    {
        model.insert("id".into(), Value::String("agent.1".into()));
        model.insert("type".into(), Value::String("agent".into()));
        model.insert("label".into(), Value::String("Agent".into()));
        model.insert(
            "configuration".into(),
            json!({
                "modelTierId": "tier:balanced",
                "toolIds": []
            }),
        );
    }
    for edge in document["edges"]
        .as_array_mut()
        .expect("validated workflow edges")
    {
        let Some(edge) = edge.as_object_mut() else {
            continue;
        };
        for field in ["source", "target"] {
            if edge.get(field).and_then(Value::as_str) == Some("model.1") {
                edge.insert(field.into(), Value::String("agent.1".into()));
            }
        }
    }
    if let Some(object) = document.as_object_mut() {
        object.insert(
            "comments".into(),
            Value::String("Migrated legacy Chat graph.".into()),
        );
    }
    true
}

const LEGACY_STANDARD_PLAN_INSTRUCTIONS: &str = "Analyze the user request and produce a concise plan before acting. Note open questions, needed evidence, and the intended tool order.";
const STRUCTURED_STANDARD_PLAN_INSTRUCTIONS: &str = "Analyze the user request without answering it. Return only one JSON object with exactly these fields: goal (string), openQuestions (string array), evidenceNeeded (string array), and toolOrder (non-empty string array).";

/// Migrates only the exact legacy bundled Plan prompt. Any user-edited Plan
/// instructions remain untouched and can opt into the contract explicitly.
fn migrate_standard_agent_plan_contract(document: &mut Value) -> bool {
    if document.get("id").and_then(Value::as_str) != Some("workflow.standard-agent") {
        return false;
    }
    let Some(configuration) = document
        .get_mut("nodes")
        .and_then(Value::as_array_mut)
        .and_then(|nodes| {
            nodes.iter_mut().find(|node| {
                node.get("id").and_then(Value::as_str) == Some("plan.1")
                    && node.get("type").and_then(Value::as_str) == Some("model_call")
            })
        })
        .and_then(|node| node.get_mut("configuration"))
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    if configuration.get("instructions").and_then(Value::as_str)
        != Some(LEGACY_STANDARD_PLAN_INSTRUCTIONS)
    {
        return false;
    }
    configuration.insert(
        "instructions".into(),
        Value::String(STRUCTURED_STANDARD_PLAN_INSTRUCTIONS.into()),
    );
    configuration.insert("outputContract".into(), Value::String("plan".into()));
    true
}

/// The Triage Router classifier originally said "the user's request" without
/// scoping it to a single message. A model-call prompt also carries the chat
/// transcript, so once a tool-needing turn (for example a weather question) was
/// in the chat, later general-knowledge turns were judged in that context and
/// classified COMPLEX. Scope the classifier to the final user message. Only the
/// exact shipped prompt is migrated; a user-edited one is preserved.
const LEGACY_TRIAGE_CLASSIFIER_INSTRUCTIONS: &str = "Classify the user's request. Reply with exactly one word and nothing else: SIMPLE when it can be answered from general knowledge in a single short reply, or COMPLEX when it needs tools, current information, or project evidence.";
const TRIAGE_CLASSIFIER_INSTRUCTIONS: &str = "Classify ONLY the final user message. Earlier turns are background context and must not change the result.\nReply with exactly one word and nothing else.\nSIMPLE: the final message can be answered correctly from stable general knowledge with no tools and no live data — a capital city, the calories in a food, a definition, a calculation, or an explanation.\nCOMPLEX: the final message itself needs current or external information (weather, news, prices, scores, schedules, recent events), project files, or an action.\nDefault to SIMPLE. Answer SIMPLE even when earlier turns needed tools.";

fn migrate_triage_router_classifier(document: &mut Value) -> bool {
    let Some(nodes) = document.get_mut("nodes").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut changed = false;
    for node in nodes {
        if node.get("type").and_then(Value::as_str) != Some("model_call") {
            continue;
        }
        let Some(configuration) = node.get_mut("configuration").and_then(Value::as_object_mut)
        else {
            continue;
        };
        if configuration.get("instructions").and_then(Value::as_str)
            == Some(LEGACY_TRIAGE_CLASSIFIER_INSTRUCTIONS)
        {
            configuration.insert(
                "instructions".into(),
                Value::String(TRIAGE_CLASSIFIER_INSTRUCTIONS.into()),
            );
            changed = true;
        }
    }
    changed
}

/// Removes obsolete Agent aggregate-limit settings. Agent loops now continue
/// until the model answers, the user cancels, or a real runtime limit (such as
/// context capacity) is reached. Agent runs have no aggregate elapsed-time
/// deadline; provider and individual tool calls remain independently bounded.
fn migrate_agent_aggregate_limits(document: &mut Value) -> bool {
    let Some(nodes) = document.get_mut("nodes").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut changed = false;
    for node in nodes {
        if node.get("type").and_then(Value::as_str) != Some("agent") {
            continue;
        }
        if let Some(configuration) = node.get_mut("configuration").and_then(Value::as_object_mut) {
            changed |= configuration.remove("maxTurns").is_some();
            changed |= configuration.remove("timeoutSeconds").is_some();
        }
    }
    changed
}

/// Validates one complete executable workflow document — a saved library entry
/// or a Chat's frozen snapshot — against the catalog and size a Run requires.
///
/// A deleted library entry does not end the Chat that froze it, so the frozen
/// snapshot is validated through this same rule instead of the live entry.
pub(crate) fn validate_executable_snapshot(document: &Value) -> Result<(), String> {
    validate_v1_executable_catalog(document)?;
    if serde_json::to_vec(document)
        .map_err(|error| format!("cannot encode workflow: {error}"))?
        .len()
        > MAXIMUM_WORKFLOW_SNAPSHOT_BYTES
    {
        return Err("workflow exceeds the executable 128 KiB persistence bound".into());
    }
    Ok(())
}

/// The closed v1 executable catalog: known node types, per-type configuration
/// contracts, acyclic structure, reachability, and condition-route labels.
/// Unknown node types and inert configuration are preserved by the editor but
/// block execution. Tool bindings are checked against the built-in id set;
/// Settings enablement is enforced separately at freeze time.
pub(crate) fn validate_v1_executable_catalog(document: &Value) -> Result<(), String> {
    validate_editable_workflow_graph(document)?;
    let nodes = document["nodes"]
        .as_array()
        .expect("validated workflow nodes");
    let edges = document["edges"]
        .as_array()
        .expect("validated workflow edges");
    let mut node_ids = BTreeSet::new();
    let mut loop_iterations: BTreeMap<String, Option<u32>> = BTreeMap::new();
    for node in nodes {
        let object = node.as_object().expect("validated workflow node object");
        let node_id = object
            .get("id")
            .and_then(Value::as_str)
            .expect("validated workflow node id");
        let node_type = object
            .get("type")
            .and_then(Value::as_str)
            .expect("validated workflow node type");
        node_ids.insert(node_id.to_owned());
        if !KNOWN_NODE_TYPES.contains(&node_type) {
            return Err(format!(
                "workflow node '{node_id}' has node type '{node_type}' with no installed executor in this build"
            ));
        }
        let configuration = object.get("configuration").cloned().unwrap_or(json!({}));
        let config = configuration
            .as_object()
            .expect("validated workflow configuration object");
        match node_type {
            "input" | "output" | "wait" | "completion" | "parallel" => {
                debug_assert!(accepts_no_configuration(node_type));
                if !config.is_empty() {
                    return Err(format!(
                        "workflow node '{node_id}' of type {node_type} accepts no configuration"
                    ));
                }
            }
            "agent" => validate_agent_configuration(node_id, config)?,
            "model_call" => validate_model_call_configuration(node_id, config)?,
            "tool" => validate_tool_configuration(node_id, config)?,
            "external_agent" => validate_external_agent_node_configuration(node_id, config)?,
            "condition" => validate_condition_configuration(node_id, config)?,
            "loop" => validate_loop_configuration(node_id, config)?,
            "approval" => validate_approval_configuration(node_id, config)?,
            _ => unreachable!("catalog node type"),
        }
        if node_type == "loop" {
            loop_iterations.insert(
                node_id.to_owned(),
                config
                    .get("maximumIterations")
                    .filter(|value| !value.is_null())
                    .and_then(Value::as_u64)
                    .map(|value| value as u32),
            );
        }
        validate_declared_ports(node_id, object)?;
    }

    // Structural execution contract: exactly one input entry, at least one
    // terminal (wait or completion), no cycles, and every node on a path from
    // the input to a terminal.
    let input_ids: Vec<&str> = nodes
        .iter()
        .filter(|node| node.get("type").and_then(Value::as_str) == Some("input"))
        .filter_map(|node| node.get("id").and_then(Value::as_str))
        .collect();
    if input_ids.len() != 1 {
        return Err("an executable v1 workflow requires exactly one input node".into());
    }
    let terminal_ids: BTreeSet<&str> = nodes
        .iter()
        .filter(|node| {
            matches!(
                node.get("type").and_then(Value::as_str),
                Some("wait" | "completion")
            )
        })
        .filter_map(|node| node.get("id").and_then(Value::as_str))
        .collect();
    if terminal_ids.is_empty() {
        return Err("an executable v1 workflow requires a wait or completion node".into());
    }
    // A declared loop may close exactly one cycle through its feedback edge.
    // Every other back edge remains a hard error, so the region stays a
    // single-entry, single-exit block the scheduler can repeat.
    let node_types: BTreeMap<String, String> = nodes
        .iter()
        .map(|node| {
            (
                node.get("id")
                    .and_then(Value::as_str)
                    .expect("node id")
                    .to_owned(),
                node.get("type")
                    .and_then(Value::as_str)
                    .expect("node type")
                    .to_owned(),
            )
        })
        .collect();
    let edge_records: Vec<(String, String, Option<String>)> = edges
        .iter()
        .map(|edge| {
            (
                edge.get("source")
                    .and_then(Value::as_str)
                    .expect("validated edge source")
                    .to_owned(),
                edge.get("target")
                    .and_then(Value::as_str)
                    .expect("validated edge target")
                    .to_owned(),
                declared_edge_route(edge).map(str::to_owned),
            )
        })
        .collect();
    let loops = analyze_loop_regions(&node_types, &loop_iterations, &edge_records)?;
    let feedback: BTreeSet<usize> = loops.values().map(|region| region.feedback_edge).collect();
    let mut successors: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut unlooped: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for node in nodes {
        let id = node.get("id").and_then(Value::as_str).expect("node id");
        successors.entry(id).or_default();
        unlooped.entry(id).or_default();
    }
    for (index, edge) in edges.iter().enumerate() {
        let source = edge
            .get("source")
            .and_then(Value::as_str)
            .expect("validated edge source");
        let target = edge
            .get("target")
            .and_then(Value::as_str)
            .expect("validated edge target");
        successors.entry(source).or_default().push(target);
        if !feedback.contains(&index) {
            unlooped.entry(source).or_default().push(target);
        }
    }
    if has_cycle(&unlooped) {
        return Err(
            "an executable v1 workflow graph must be acyclic; only a declared feedback edge may close a cycle"
                .into(),
        );
    }
    let entry = input_ids[0];
    let mut reachable = BTreeSet::from([entry]);
    let mut frontier = vec![entry];
    while let Some(id) = frontier.pop() {
        for next in successors.get(id).into_iter().flatten() {
            if reachable.insert(next) {
                frontier.push(next);
            }
        }
    }
    if reachable.len() != node_ids.len() {
        return Err(
            "an executable v1 workflow requires every node to be reachable from the input node"
                .into(),
        );
    }

    // Condition nodes must declare exactly one true and one false (or
    // fallback) outgoing route.
    for node in nodes {
        if node.get("type").and_then(Value::as_str) != Some("condition") {
            continue;
        }
        let id = node.get("id").and_then(Value::as_str).expect("node id");
        let mut routes = BTreeSet::new();
        for edge in edges {
            if edge.get("source").and_then(Value::as_str) == Some(id) {
                let route = declared_edge_route(edge).ok_or_else(|| {
                    format!(
                        "transition leaving condition node '{id}' requires a route of true, false, or fallback"
                    )
                })?;
                if !matches!(route, "true" | "false" | "fallback") {
                    return Err(format!(
                        "transition leaving condition node '{id}' has unsupported route '{route}'"
                    ));
                }
                routes.insert(route);
            }
        }
        if !routes.contains("true") || !routes.contains("false") {
            return Err(format!(
                "condition node '{id}' requires one true route and one false or fallback route"
            ));
        }
    }
    Ok(())
}

/// The tool binding ids this build can execute. MCP tools match the mcp:
/// prefix and are resolved to an enabled, core-attested server at freeze.
pub(crate) fn builtin_tool_binding_ids() -> BTreeSet<String> {
    super::tool_registry::native_plugin()
        .tools
        .iter()
        .map(|tool| tool.id.clone())
        .collect()
}

/// Whether a tool binding id names a binding this build can freeze.
///
/// Built-in tools, MCP functions and ComfyUI capabilities are all resolved from
/// their prefix here and decided against Settings at freeze: whether one
/// Settings-derived ComfyUI workflow tool is enabled, and therefore available,
/// is not a property of the document. Refusing the prefix would make a workflow
/// the tool selector itself produced unrunnable.
fn is_tool_binding_id(value: &str) -> bool {
    value.starts_with("tool.")
        || value.starts_with("mcp:")
        || value.starts_with(super::comfyui::COMFYUI_CAPABILITY_PREFIX)
}

fn validate_declared_ports(
    node_id: &str,
    object: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    for port_key in ["inputPorts", "outputPorts"] {
        let Some(ports) = object.get(port_key) else {
            continue;
        };
        let ports = ports
            .as_array()
            .ok_or_else(|| format!("workflow node '{node_id}' {port_key} must be an array"))?;
        for (index, port) in ports.iter().enumerate() {
            let port = port.as_object().ok_or_else(|| {
                format!("workflow node '{node_id}' {port_key}[{index}] must be an object")
            })?;
            port.get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.trim().is_empty())
                .ok_or_else(|| {
                    format!(
                        "workflow node '{node_id}' {port_key}[{index}] requires a non-empty name"
                    )
                })?;
        }
    }
    Ok(())
}

fn configuration_keys(config: &serde_json::Map<String, Value>) -> BTreeSet<&str> {
    config.keys().map(String::as_str).collect()
}

fn validate_agent_configuration(
    node_id: &str,
    config: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    let keys = configuration_keys(config);
    let required = required_configuration_keys("agent");
    let allowed = accepted_configuration_keys("agent");
    if !required.is_subset(&keys) || !keys.is_subset(&allowed) {
        return Err(format!(
            "workflow node '{node_id}' agent configuration accepts exactly modelTierId, toolIds, instructions, reasoningEffort, enableThinking, freshContext, optional compaction, optional outputContract, and the ignored legacy timeoutSeconds field"
        ));
    }
    validate_fresh_context(node_id, config)?;
    if let Some(contract) = config.get("outputContract") {
        super::output_contract::validate_agent_contract(contract).map_err(|error| {
            format!("workflow node '{node_id}' agent outputContract is invalid: {error}")
        })?;
    }
    if let Some(compaction) = config.get("compaction").filter(|value| !value.is_null()) {
        validate_agent_compaction(node_id, compaction)?;
    }
    if config
        .get("modelTierId")
        .and_then(Value::as_str)
        .filter(|value| value.starts_with("tier:"))
        .is_none()
    {
        return Err(format!(
            "workflow node '{node_id}' agent modelTierId must reference a tier:<name> model tier"
        ));
    }
    let tool_ids = config
        .get("toolIds")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("workflow node '{node_id}' agent toolIds must be an array"))?;
    let mut seen = BTreeSet::new();
    for tool_id in tool_ids {
        let tool_id = tool_id
            .as_str()
            .filter(|value| is_tool_binding_id(value))
            .ok_or_else(|| {
                format!(
                    "workflow node '{node_id}' agent toolIds must reference tool.<name>, comfyui.<tool id> or mcp:<server> bindings"
                )
            })?;
        if !seen.insert(tool_id) {
            return Err(format!(
                "workflow node '{node_id}' agent toolIds must be unique"
            ));
        }
    }
    if let Some(timeout_seconds) = config.get("timeoutSeconds") {
        let timeout_seconds = timeout_seconds.as_u64().ok_or_else(|| {
            format!("workflow node '{node_id}' legacy timeoutSeconds must be an integer")
        })?;
        if !(30..=3_600).contains(&timeout_seconds) {
            return Err(format!(
                "workflow node '{node_id}' legacy timeoutSeconds must be 30..=3600 when present"
            ));
        }
    }
    validate_model_reasoning_overrides(node_id, config)?;
    validate_optional_instructions(node_id, config.get("instructions"))?;
    Ok(())
}

fn validate_model_call_configuration(
    node_id: &str,
    config: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    let keys = configuration_keys(config);
    let required = required_configuration_keys("model_call");
    let allowed = accepted_configuration_keys("model_call");
    if !required.is_subset(&keys) || !keys.is_subset(&allowed) {
        return Err(format!(
            "workflow node '{node_id}' model_call configuration accepts exactly modelTierId plus optional instructions, maximumTokens, outputContract, reasoningEffort, enableThinking, and freshContext"
        ));
    }
    validate_fresh_context(node_id, config)?;
    validate_model_reasoning_overrides(node_id, config)?;
    if config
        .get("modelTierId")
        .and_then(Value::as_str)
        .filter(|value| value.starts_with("tier:"))
        .is_none()
    {
        return Err(format!(
            "workflow node '{node_id}' model_call modelTierId must reference a tier:<name> model tier"
        ));
    }
    if let Some(contract) = config.get("outputContract") {
        super::output_contract::validate_model_call_contract(contract).map_err(|error| {
            format!("workflow node '{node_id}' model_call outputContract is invalid: {error}")
        })?;
    }
    if let Some(tokens) = config.get("maximumTokens") {
        let tokens = tokens
            .as_u64()
            .ok_or_else(|| format!("workflow node '{node_id}' maximumTokens must be an integer"))?;
        if tokens == 0 || tokens > MAXIMUM_MODEL_CALL_TOKENS {
            return Err(format!(
                "workflow node '{node_id}' maximumTokens must be 1..={MAXIMUM_MODEL_CALL_TOKENS}"
            ));
        }
    }
    validate_optional_instructions(node_id, config.get("instructions"))?;
    Ok(())
}

/// One Agent node's compaction overlay on the frozen Chat policy.
///
/// Only the knobs a single node can answer for are accepted, with the same
/// bounds the model-level Settings panel uses. The summarization route,
/// retention budget and retry counts stay Chat-wide by design.
fn validate_agent_compaction(node_id: &str, compaction: &Value) -> Result<(), String> {
    let object = compaction
        .as_object()
        .ok_or_else(|| format!("workflow node '{node_id}' agent compaction must be an object"))?;
    let allowed = BTreeSet::from([
        "auto",
        "headChars",
        "pruneToolResults",
        "tailChars",
        "thresholdChars",
    ]);
    if object.keys().any(|key| !allowed.contains(key.as_str())) {
        return Err(format!(
            "workflow node '{node_id}' agent compaction accepts exactly auto, pruneToolResults, thresholdChars, headChars, and tailChars"
        ));
    }
    for key in ["auto", "pruneToolResults"] {
        if object.get(key).is_some_and(|value| !value.is_boolean()) {
            return Err(format!(
                "workflow node '{node_id}' agent compaction {key} must be a boolean"
            ));
        }
    }
    for (key, minimum, maximum) in [
        ("thresholdChars", 1, MAXIMUM_COMPACTION_PRUNE_CHARS),
        ("headChars", 0, MAXIMUM_COMPACTION_KEEP_CHARS),
        ("tailChars", 0, MAXIMUM_COMPACTION_KEEP_CHARS),
    ] {
        if let Some(value) = object.get(key) {
            let accepted = value
                .as_u64()
                .is_some_and(|value| (minimum..=maximum).contains(&value));
            if !accepted {
                return Err(format!(
                    "workflow node '{node_id}' agent compaction {key} must be {minimum}..={maximum}"
                ));
            }
        }
    }
    Ok(())
}

/// Largest accepted tool-result prune threshold, matching the Settings panel.
const MAXIMUM_COMPACTION_PRUNE_CHARS: u64 = 4 * 1_024 * 1_024;
/// Largest accepted preserved head or tail length, matching the Settings panel.
const MAXIMUM_COMPACTION_KEEP_CHARS: u64 = 1_024 * 1_024;

/// `freshContext` is an optional strict boolean; absent means false.
fn validate_fresh_context(
    node_id: &str,
    config: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    if let Some(fresh) = config.get("freshContext")
        && !fresh.is_boolean()
    {
        return Err(format!(
            "workflow node '{node_id}' freshContext must be a boolean when present"
        ));
    }
    Ok(())
}

fn validate_model_reasoning_overrides(
    node_id: &str,
    config: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    if let Some(effort) = config.get("reasoningEffort")
        && !effort.is_null()
        && !effort.as_str().is_some_and(|effort| {
            matches!(
                effort,
                "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
            )
        })
    {
        return Err(format!(
            "workflow node '{node_id}' reasoningEffort must be none, minimal, low, medium, high, xhigh, max, or null to inherit"
        ));
    }
    if let Some(enabled) = config.get("enableThinking")
        && !enabled.is_null()
        && !enabled.is_boolean()
    {
        return Err(format!(
            "workflow node '{node_id}' enableThinking must be a boolean or null to inherit"
        ));
    }
    Ok(())
}

/// One external-agent node runs exactly one unattended delegation.
///
/// The node names the installed delegation tool it runs, and may narrow that
/// target's model and reasoning effort for this node only. The target itself
/// stays a Settings concern, resolved when the Chat freezes.
fn validate_external_agent_node_configuration(
    node_id: &str,
    config: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    let keys = configuration_keys(config);
    let required = required_configuration_keys("external_agent");
    let allowed = accepted_configuration_keys("external_agent");
    if !required.is_subset(&keys) || !keys.is_subset(&allowed) {
        return Err(format!(
            "workflow node '{node_id}' external agent configuration accepts exactly toolId plus optional instructions, model, and reasoningEffort"
        ));
    }
    let tool_id = config
        .get("toolId")
        .and_then(Value::as_str)
        .filter(|value| super::tool_loop::is_external_agent_tool(value))
        .ok_or_else(|| {
            format!(
                "workflow node '{node_id}' external agent toolId must reference an installed external delegation tool"
            )
        })?;
    if !builtin_tool_binding_ids().contains(tool_id) {
        return Err(format!(
            "workflow node '{node_id}' external agent tool '{tool_id}' is not installed"
        ));
    }
    if config.contains_key("instructions") {
        validate_optional_instructions(node_id, config.get("instructions"))?;
    }
    if let Some(model) = config.get("model").filter(|value| !value.is_null()) {
        let model = model.as_str().ok_or_else(|| {
            format!("workflow node '{node_id}' external agent model must be text")
        })?;
        if model.trim().is_empty() || model.len() > 256 {
            return Err(format!(
                "workflow node '{node_id}' external agent model must be a non-empty name of at most 256 characters"
            ));
        }
    }
    if let Some(effort) = config
        .get("reasoningEffort")
        .filter(|value| !value.is_null())
    {
        let effort = effort.as_str().ok_or_else(|| {
            format!("workflow node '{node_id}' external agent reasoning effort must be text")
        })?;
        if !super::settings_v2::EXTERNAL_AGENT_REASONING_EFFORTS.contains(&effort) {
            return Err(format!(
                "workflow node '{node_id}' external agent reasoning effort must be one of {}",
                super::settings_v2::EXTERNAL_AGENT_REASONING_EFFORTS.join(", ")
            ));
        }
    }
    Ok(())
}

fn validate_tool_configuration(
    node_id: &str,
    config: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    let keys = configuration_keys(config);
    let required = required_configuration_keys("tool");
    let allowed = accepted_configuration_keys("tool");
    if !required.is_subset(&keys) || !keys.is_subset(&allowed) {
        return Err(format!(
            "workflow node '{node_id}' tool configuration accepts exactly toolId plus optional parameters"
        ));
    }
    config
        .get("toolId")
        .and_then(Value::as_str)
        .filter(|value| is_tool_binding_id(value))
        .ok_or_else(|| {
            format!(
                "workflow node '{node_id}' tool toolId must reference a tool.<name>, comfyui.<tool id> or mcp:<server> binding"
            )
        })?;
    let tool_id = config
        .get("toolId")
        .and_then(Value::as_str)
        .expect("validated toolId");
    if !super::tool_registry::is_callable(tool_id) {
        return Err(format!(
            "workflow node '{node_id}': automatic context plugins belong on Agent nodes; select Workspace Instructions in the Agent tool selector"
        ));
    }
    if config
        .get("parameters")
        .is_some_and(|parameters| !parameters.is_object())
    {
        return Err(format!(
            "workflow node '{node_id}' tool parameters must be a JSON object"
        ));
    }
    Ok(())
}

fn validate_condition_configuration(
    node_id: &str,
    config: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    let keys = configuration_keys(config);
    let allowed = accepted_configuration_keys("condition");
    if !keys.is_subset(&allowed) || !required_configuration_keys("condition").is_subset(&keys) {
        return Err(format!(
            "workflow node '{node_id}' condition configuration accepts exactly a predicate object"
        ));
    }
    validate_predicate(
        node_id,
        config.get("predicate").expect("predicate present"),
        0,
    )
}

fn validate_predicate(node_id: &str, value: &Value, depth: u32) -> Result<(), String> {
    if depth > 4 {
        return Err(format!(
            "workflow node '{node_id}' predicate nesting exceeds 4 levels"
        ));
    }
    let object = value
        .as_object()
        .ok_or_else(|| format!("workflow node '{node_id}' predicate must be an object"))?;
    let kind = object
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("workflow node '{node_id}' predicate requires a kind"))?;
    if !matches!(
        kind,
        "always"
            | "exists"
            | "eq"
            | "neq"
            | "ne"
            | "gt"
            | "gte"
            | "lt"
            | "lte"
            | "length_eq"
            | "length_gte"
            | "length_lte"
            | "and"
            | "all"
            | "or"
            | "any"
            | "not"
    ) {
        return Err(format!(
            "workflow node '{node_id}' predicate kind '{kind}' is unsupported"
        ));
    }
    if matches!(kind, "eq" | "neq" | "ne") && !object.contains_key("value") {
        return Err(format!(
            "workflow node '{node_id}' predicate kind {kind} requires a comparison value"
        ));
    }
    if matches!(kind, "exists") && !object.contains_key("path") {
        return Err(format!(
            "workflow node '{node_id}' predicate kind exists requires a path"
        ));
    }
    if matches!(kind, "gt" | "gte" | "lt" | "lte") {
        if !object.get("path").is_some_and(Value::is_string) {
            return Err(format!(
                "workflow node '{node_id}' predicate kind {kind} requires a path string"
            ));
        }
        if !object.get("value").is_some_and(Value::is_number) {
            return Err(format!(
                "workflow node '{node_id}' predicate kind {kind} requires a numeric comparison value"
            ));
        }
    }
    if matches!(kind, "length_eq" | "length_gte" | "length_lte") {
        if !object.get("path").is_some_and(Value::is_string) {
            return Err(format!(
                "workflow node '{node_id}' predicate kind {kind} requires a path string"
            ));
        }
        if object.get("value").and_then(Value::as_u64).is_none() {
            return Err(format!(
                "workflow node '{node_id}' predicate kind {kind} requires a non-negative integer comparison value"
            ));
        }
    }
    if matches!(kind, "and" | "all" | "or" | "any") {
        let operands = object
            .get("operands")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                format!("workflow node '{node_id}' predicate kind {kind} requires operands")
            })?;
        if operands.is_empty() || operands.len() > 8 {
            return Err(format!(
                "workflow node '{node_id}' predicate operands must contain 1..=8 items"
            ));
        }
        for operand in operands {
            validate_predicate(node_id, operand, depth + 1)?;
        }
    }
    if kind == "not" {
        let operand = object.get("operand").ok_or_else(|| {
            format!("workflow node '{node_id}' predicate kind not requires operand")
        })?;
        validate_predicate(node_id, operand, depth + 1)?;
    }
    Ok(())
}

fn validate_approval_configuration(
    node_id: &str,
    config: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    let keys = configuration_keys(config);
    let allowed = accepted_configuration_keys("approval");
    if !keys.is_subset(&allowed) {
        return Err(format!(
            "workflow node '{node_id}' approval configuration accepts only title and message"
        ));
    }
    for (key, maximum) in [("title", 4 * 1024_usize), ("message", 16 * 1024_usize)] {
        if let Some(value) = config.get(key) {
            let text = value.as_str().ok_or_else(|| {
                format!("workflow node '{node_id}' approval {key} must be a string")
            })?;
            if text.len() > maximum || text.contains('\0') {
                return Err(format!(
                    "workflow node '{node_id}' approval {key} exceeds its bound"
                ));
            }
        }
    }
    Ok(())
}

fn validate_optional_instructions(
    node_id: &str,
    instructions: Option<&Value>,
) -> Result<(), String> {
    let Some(instructions) = instructions else {
        return Ok(());
    };
    let instructions = instructions
        .as_str()
        .filter(|value| {
            !value.trim().is_empty()
                && value.len() <= MAXIMUM_MODEL_CALL_INSTRUCTIONS_BYTES
                && !value.contains('\0')
        })
        .ok_or_else(|| {
            format!(
                "workflow node '{node_id}' instructions must be a non-empty string of at most {} KiB",
                MAXIMUM_MODEL_CALL_INSTRUCTIONS_BYTES / 1024
            )
        })?;
    debug_assert!(!instructions.is_empty());
    Ok(())
}

/// Largest nesting depth of declared loops in one executable graph.
const MAXIMUM_LOOP_NESTING: usize = 4;

/// Largest iteration bound one loop node may declare. A loop without a bound
/// repeats until its exit condition holds; when an author does declare one, it
/// is the author's number rather than a platform ceiling.
const MAXIMUM_DECLARED_LOOP_ITERATIONS: u64 = u32::MAX as u64;

/// One declared bounded loop: its header, the three frozen routes, the single
/// feedback edge that closes its region, and the enclosed nodes.
#[derive(Clone, Debug)]
pub(crate) struct LoopRegionV1 {
    pub body_edge: usize,
    pub exit_edge: usize,
    pub fallback_edge: usize,
    pub feedback_edge: usize,
    /// Enclosed node ids, sorted for deterministic execution.
    pub region: Vec<String>,
    /// The author's declared iteration cap, or `None` for a loop that repeats
    /// until its frozen exit condition holds.
    pub maximum_iterations: Option<u32>,
}

/// A bounded loop's own configuration: the frozen exit condition and the
/// iteration bound the limits controller charges.
fn validate_loop_configuration(
    node_id: &str,
    config: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    let keys = configuration_keys(config);
    let allowed = accepted_configuration_keys("loop");
    if !keys.is_subset(&allowed) || !required_configuration_keys("loop").is_subset(&keys) {
        return Err(format!(
            "workflow node '{node_id}' loop configuration accepts exactly an exitCondition predicate and an optional maximumIterations integer"
        ));
    }
    validate_predicate(
        node_id,
        config.get("exitCondition").expect("exit condition present"),
        0,
    )?;
    // An absent bound is a loop that repeats until its exit condition holds.
    // A declared bound is the author's own number, validated as a positive
    // integer rather than silently clamped to a platform ceiling.
    if let Some(declared) = config
        .get("maximumIterations")
        .filter(|value| !value.is_null())
    {
        declared
            .as_u64()
            .filter(|value| (1..=MAXIMUM_DECLARED_LOOP_ITERATIONS).contains(value))
            .ok_or_else(|| {
                format!(
                    "workflow node '{node_id}' maximumIterations must be a positive integer when declared; omit it for a loop that runs until its exit condition holds"
                )
            })?;
    }
    Ok(())
}

/// The route one transition declares.
///
/// The editor writes the route as a typed source handle, imported documents and
/// saved JSON carry it as `configuration.route`, and both must mean the same
/// thing to the executable catalog.
pub(crate) fn declared_edge_route(edge: &Value) -> Option<&str> {
    fn route(value: &Value) -> Option<&str> {
        value.as_str().filter(|route| {
            matches!(
                *route,
                "true" | "false" | "body" | "exit" | "fallback" | "feedback"
            )
        })
    }
    edge.get("configuration")
        .and_then(|configuration| configuration.get("route"))
        .and_then(route)
        .or_else(|| edge.get("route").and_then(route))
        .or_else(|| edge.get("sourcePort").and_then(route))
}

/// Analyzes every declared loop region.
///
/// A loop is a single-entry, single-exit region: entering it is only possible
/// through the header's `body` route, leaving it only through the single
/// declared `feedback` edge, and the `exit` and `fallback` routes lead out of
/// the region entirely. Only a declared feedback edge may close a cycle, so the
/// graph stays finite and compiler-verifiable while the region repeats under a
/// frozen exit condition.
pub(crate) fn analyze_loop_regions(
    node_types: &BTreeMap<String, String>,
    loop_iterations: &BTreeMap<String, Option<u32>>,
    edges: &[(String, String, Option<String>)],
) -> Result<BTreeMap<String, LoopRegionV1>, String> {
    let headers: BTreeSet<&str> = node_types
        .iter()
        .filter(|(_, node_type)| node_type.as_str() == "loop")
        .map(|(id, _)| id.as_str())
        .collect();
    let mut routes: BTreeMap<&str, BTreeMap<&str, usize>> = BTreeMap::new();
    let mut feedback: BTreeMap<&str, usize> = BTreeMap::new();
    for (index, (source, target, route)) in edges.iter().enumerate() {
        if headers.contains(source.as_str()) {
            let route = route.as_deref().ok_or_else(|| {
                format!(
                    "transition leaving loop node '{source}' requires configuration.route of body, exit, or fallback"
                )
            })?;
            if !matches!(route, "body" | "exit" | "fallback") {
                return Err(format!(
                    "transition leaving loop node '{source}' has unsupported route '{route}'"
                ));
            }
            if routes
                .entry(source.as_str())
                .or_default()
                .insert(route, index)
                .is_some()
            {
                return Err(format!(
                    "loop node '{source}' declares more than one {route} route"
                ));
            }
        }
        if route.as_deref() == Some("feedback") {
            if !headers.contains(target.as_str()) {
                return Err(format!(
                    "transition from '{source}' has route feedback but does not target a loop node"
                ));
            }
            if source == target {
                return Err(format!(
                    "loop node '{target}' cannot feed itself: a feedback edge must leave its region"
                ));
            }
            if feedback.insert(target.as_str(), index).is_some() {
                return Err(format!(
                    "loop node '{target}' declares more than one feedback edge"
                ));
            }
        }
    }
    let mut regions: BTreeMap<String, LoopRegionV1> = BTreeMap::new();
    for header in &headers {
        let declared = routes.get(header).cloned().unwrap_or_default();
        for route in ["body", "exit", "fallback"] {
            if !declared.contains_key(route) {
                return Err(format!(
                    "loop node '{header}' requires exactly one body, exit and fallback route"
                ));
            }
        }
        let body_edge = declared["body"];
        let feedback_edge = *feedback.get(header).ok_or_else(|| {
            format!("loop node '{header}' requires exactly one declared feedback edge targeting it")
        })?;
        // The enclosed region: everything reachable from the body route without
        // crossing the header again.
        let mut region: BTreeSet<String> = BTreeSet::new();
        let mut frontier = vec![edges[body_edge].1.clone()];
        region.insert(edges[body_edge].1.clone());
        while let Some(id) = frontier.pop() {
            for (source, target, route) in edges {
                if source != &id || source == header || target == header {
                    continue;
                }
                if route.as_deref() == Some("feedback") {
                    continue;
                }
                if region.insert(target.clone()) {
                    frontier.push(target.clone());
                }
            }
        }
        if region.contains(*header) {
            return Err(format!(
                "loop node '{header}' body route must enter its region, not the header itself"
            ));
        }
        for (id, node_type) in node_types {
            if region.contains(id) && matches!(node_type.as_str(), "wait" | "completion") {
                return Err(format!(
                    "loop node '{header}' region cannot contain node '{id}' of type {node_type}: a loop never crosses a Wait boundary or a Chat terminal state"
                ));
            }
        }
        for (index, (source, target, _)) in edges.iter().enumerate() {
            if region.contains(target) && !region.contains(source) && source != header {
                return Err(format!(
                    "loop node '{header}' region must have a single entry: transition from '{source}' enters it without the body route"
                ));
            }
            if region.contains(source) && !region.contains(target) && index != feedback_edge {
                return Err(format!(
                    "loop node '{header}' region must have a single exit: transition from '{source}' leaves it without the feedback route"
                ));
            }
        }
        if !region.contains(&edges[feedback_edge].0) {
            return Err(format!(
                "loop node '{header}' feedback edge must leave its own region"
            ));
        }
        let maximum_iterations = loop_iterations.get(*header).copied().flatten();
        regions.insert(
            header.to_string(),
            LoopRegionV1 {
                body_edge,
                exit_edge: declared["exit"],
                fallback_edge: declared["fallback"],
                feedback_edge,
                region: region.into_iter().collect(),
                maximum_iterations,
            },
        );
    }
    for header in &headers {
        let depth = regions
            .values()
            .filter(|region| region.region.iter().any(|id| id == header))
            .count();
        if depth > MAXIMUM_LOOP_NESTING {
            return Err(format!(
                "loop node '{header}' nests {depth} loops deep, exceeding the v1 bound of {MAXIMUM_LOOP_NESTING}"
            ));
        }
    }
    Ok(regions)
}

fn has_cycle(successors: &BTreeMap<&str, Vec<&str>>) -> bool {
    #[derive(Clone, Copy, Eq, PartialEq)]
    enum Visit {
        Unseen,
        Visiting,
        Done,
    }
    fn visit(
        id: &str,
        successors: &BTreeMap<&str, Vec<&str>>,
        states: &mut BTreeMap<String, Visit>,
    ) -> bool {
        match states.get(id).copied().unwrap_or(Visit::Unseen) {
            Visit::Done => false,
            Visit::Visiting => true,
            Visit::Unseen => {
                states.insert(id.to_owned(), Visit::Visiting);
                for next in successors.get(id).into_iter().flatten() {
                    if visit(next, successors, states) {
                        return true;
                    }
                }
                states.insert(id.to_owned(), Visit::Done);
                false
            }
        }
    }
    let mut states = BTreeMap::new();
    successors
        .keys()
        .any(|id| visit(id, successors, &mut states))
}

#[cfg(test)]
mod tests {
    use crate::runtime::settings_v2::{IntegrationTransportV2, McpServerConfigurationV2};
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn every_bundled_json_workflow_is_executable() {
        // Every bundled template must satisfy the executable catalog, whether
        // or not it is seeded on a fresh profile. A non-seeded template (one
        // with a real Settings prerequisite, such as an external agent target)
        // is imported and run deliberately, so it must still be valid. The
        // blank creation canvas is the one exception: it is intentionally an
        // empty, editable document rather than a runnable workflow.
        //
        // The catalog alone is not enough: the Run start path resolves one
        // provider/model binding from the graph's model-consuming nodes and
        // refuses a graph that has none, so a bundled workflow without an
        // agent or model_call node is importable but can never start.
        let bundled = bundled_workflow_library().unwrap();
        for template in &bundled.workflows {
            let empty = template.document["nodes"]
                .as_array()
                .is_some_and(Vec::is_empty);
            if empty {
                continue;
            }
            let model_consuming = template.document["nodes"]
                .as_array()
                .expect("bundled workflow nodes")
                .iter()
                .any(|node| {
                    matches!(
                        node.get("type").and_then(Value::as_str),
                        Some("agent" | "model_call")
                    )
                });
            assert!(
                model_consuming,
                "bundled workflow '{}' has no model-consuming node, so the runtime refuses to start it",
                template.template_id
            );
            validate_v1_executable_catalog(&template.document).unwrap_or_else(|error| {
                panic!("bundled workflow '{}': {error}", template.template_id)
            });
        }
    }

    #[test]
    fn oversized_workflow_is_preserved_as_a_draft_but_never_saved_as_executable() {
        let root = TempDir::new().unwrap();
        let mut documents = CanonicalDocuments::open(root.path()).unwrap();
        let mut oversized = documents
            .workflow_snapshot_for(&documents.default_workflow_id)
            .document;
        oversized["preservedMetadata"] = Value::String("x".repeat(MAXIMUM_WORKFLOW_SNAPSHOT_BYTES));

        let error = documents.save_workflow(1, oversized).unwrap_err();
        assert!(error.contains("executable 128 KiB persistence bound"));
        assert_eq!(
            documents
                .workflow_snapshot_for(&documents.default_workflow_id)
                .version,
            1
        );
        let default_id = documents.workflow_library().default_workflow_id;
        assert!(documents.require_executable_workflow(&default_id).is_ok());
    }

    #[test]
    fn rescue_model_graph_is_losslessly_migrated_to_the_spec_agent_graph() {
        let root = TempDir::new().unwrap();
        let repository = RepositoryRoot::open(root.path().join("documents")).unwrap();
        let legacy = json!({
            "schemaVersion": 1,
            "id": "workflow.simple-chat",
            "name": "Simple Chat",
            "customMetadata": {"preserve": true},
            "nodes": [
                {"id":"input.1","label":"Input","type":"input","position":{"x":36,"y":205}},
                {"id":"model.1","label":"Custom label","type":"model","position":{"x":245,"y":205},"unknown":{"kept":true}},
                {"id":"output.1","label":"Output","type":"output","position":{"x":470,"y":205}},
                {"id":"wait.1","label":"Wait for input","type":"wait","position":{"x":695,"y":205}}
            ],
            "edges": [
                {"id":"input-model","source":"input.1","target":"model.1","unknown":1},
                {"id":"model-output","source":"model.1","target":"output.1"},
                {"id":"output-wait","source":"output.1","target":"wait.1"}
            ]
        });
        repository
            .save(
                DocumentKind::Workflow,
                legacy["id"].as_str().unwrap(),
                None,
                &json_document(&legacy).unwrap(),
            )
            .unwrap();
        let documents = CanonicalDocuments::open(root.path()).unwrap();
        let workflow = documents.workflow_snapshot_for(&documents.default_workflow_id);
        assert_eq!(workflow.version, 2);
        assert_eq!(workflow.document["customMetadata"]["preserve"], true);
        assert!(
            workflow.document["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|node| {
                    node["id"] == "agent.1"
                        && node["type"] == "agent"
                        && node["configuration"]["modelTierId"] == "tier:balanced"
                        && node["unknown"]["kept"] == true
                })
        );
        assert!(
            workflow.document["edges"]
                .as_array()
                .unwrap()
                .iter()
                .all(|edge| { edge["source"] != "model.1" && edge["target"] != "model.1" })
        );
        validate_v1_executable_catalog(&workflow.document).unwrap();
    }

    #[test]
    fn a_settings_document_from_the_python_bridge_build_still_opens() {
        // A Settings document this build cannot decode fails
        // `CanonicalDocuments::open`, and every projection query with it: the
        // window then reports "Chat projection unavailable" for a profile that
        // is otherwise intact. A section that keeps the retired bridge
        // reference must therefore keep loading.
        let root = TempDir::new().unwrap();
        let repository = RepositoryRoot::open(root.path().join("documents")).unwrap();
        let mut settings = serde_json::to_value(SettingsDocument::default()).unwrap();
        settings["comfyui"] = json!({
            "endpoint": "http://127.0.0.1:8188",
            "installPath": null,
            "launchArguments": ["main.py", "--listen", "127.0.0.1"],
            "autoStart": false,
            "workflowFolder": null,
            "workflowTools": [{
                "id": "krea",
                "name": "Krea",
                "description": "Generates an image",
                "workflowPath": "D:/workflows/krea.json",
                "enabled": true,
                "parameters": [{
                    "name": "prompt",
                    "description": "What to draw",
                    "valueKind": "string",
                    "required": true,
                    "defaultValue": null,
                    "nodeId": "30:19",
                    "inputName": "value",
                    "choices": []
                }]
            }],
            "bridgeServerId": "comfyui.bridge"
        });
        repository
            .save(
                DocumentKind::Configuration,
                SETTINGS_ID,
                None,
                &json_document(&settings).unwrap(),
            )
            .unwrap();

        let documents = CanonicalDocuments::open(root.path())
            .expect("a profile written with the Python bridge must still open");
        let comfyui = &documents.settings().comfyui;
        assert_eq!(comfyui.endpoint, "http://127.0.0.1:8188/");
        assert_eq!(comfyui.workflow_tools.len(), 1);
        assert_eq!(
            comfyui.bridge_server_id.as_deref(),
            Some("comfyui.bridge"),
            "the retired reference is read so the document loads"
        );
    }

    #[test]
    fn v1_settings_are_atomically_migrated_to_v2_once() {
        let root = TempDir::new().unwrap();
        let repository = RepositoryRoot::open(root.path().join("documents")).unwrap();
        let legacy = json!({
            "schemaVersion": 1,
            "appearance": "dark",
            "portableHistoryEnabled": true,
            "projectRoots": ["/workspace/atlas"],
            "provider": {
                "baseUrl": "https://provider.example/v1",
                "model": "fixture-model",
                "credentialRef": "credential.fixture",
                "credentialEndpoint": "https://provider.example/v1",
                "credentialFields": ["api_key"],
                "credentialRevision": 3
            }
        });
        repository
            .save(
                DocumentKind::Configuration,
                SETTINGS_ID,
                None,
                &json_document(&legacy).unwrap(),
            )
            .unwrap();

        let migrated = CanonicalDocuments::open(root.path()).unwrap();
        assert_eq!(migrated.settings_version, 2);
        assert_eq!(migrated.settings.schema_version, 2);
        assert_eq!(migrated.settings.appearance.mode, AppearanceModeV2::Dark);
        assert!(!migrated.settings.data.portable_history_enabled);
        assert!(!migrated.settings.projects[0].portable_history_enabled);
        assert_eq!(migrated.settings.providers.len(), 1);
        assert_eq!(
            migrated.settings.providers[0].models[0].remote_id,
            "fixture-model"
        );
        assert_eq!(
            migrated.settings.providers[0].models[0].capabilities,
            vec!["text", "tools"]
        );
        assert_eq!(migrated.settings.credentials[0].revision, 3);
        assert_eq!(
            migrated.settings.projects[0].workspace.location,
            "/workspace/atlas"
        );
        assert_eq!(
            migrated.settings.tools.len(),
            super::super::tool_registry::native_plugin().tools.len()
        );
        assert!(migrated.settings.tools.iter().all(|tool| tool.enabled));
        assert!(migrated.settings.tools_defaulted_enabled);
        let canonical = repository
            .export_lossless(DocumentKind::Configuration, SETTINGS_ID)
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&canonical).unwrap()["schemaVersion"],
            json!(2)
        );
        drop(migrated);

        let reopened = CanonicalDocuments::open(root.path()).unwrap();
        assert_eq!(reopened.settings_version, 2);
        assert_eq!(reopened.settings.schema_version, 2);
    }

    #[test]
    fn persisted_v2_inactive_controls_are_disabled_and_rewritten_once() {
        let root = TempDir::new().unwrap();
        let repository = RepositoryRoot::open(root.path().join("documents")).unwrap();
        let mut settings = SettingsConfigurationV2::default();
        settings.mcp_servers.push(McpServerConfigurationV2 {
            plugin: None,
            tools: Vec::new(),
            id: "mcp.legacy".into(),
            name: "Legacy MCP".into(),
            enabled: true,
            auto_connect: true,
            transport: IntegrationTransportV2::Stdio {
                command: "legacy-mcp".into(),
                args: Vec::new(),
                cwd: None,
                env: Vec::new(),

                environment: Default::default(),
            },
        });
        settings.data.portable_history_enabled = true;
        settings.data.detailed_capture_enabled = true;
        settings.data.detailed_capture_retention_days = Some(7);
        settings.data.local_history_retention_days = Some(30);
        settings.projects.push(ProjectConfigurationV2 {
            id: "project.legacy".into(),
            name: "Legacy project".into(),
            workspace: WorkspaceConfigurationV2 {
                kind: WorkspaceKindV2::LocalDirectory,
                location: "/workspace/legacy".into(),
            },
            default_workflow_id: None,
            portable_history_enabled: true,
        });
        repository
            .save(
                DocumentKind::Configuration,
                SETTINGS_ID,
                None,
                &json_document(&settings).unwrap(),
            )
            .unwrap();

        let repaired = CanonicalDocuments::open(root.path()).unwrap();
        assert_eq!(repaired.settings_version, 2);
        assert!(!repaired.settings.mcp_servers[0].auto_connect);
        assert!(!repaired.settings.data.portable_history_enabled);
        assert!(!repaired.settings.data.detailed_capture_enabled);
        assert_eq!(repaired.settings.data.detailed_capture_retention_days, None);
        assert_eq!(repaired.settings.data.local_history_retention_days, None);
        assert!(!repaired.settings.projects[0].portable_history_enabled);
        drop(repaired);

        let reopened = CanonicalDocuments::open(root.path()).unwrap();
        assert_eq!(reopened.settings_version, 2);
        assert!(!reopened.settings.mcp_servers[0].auto_connect);
        assert!(!reopened.settings.projects[0].portable_history_enabled);
    }

    #[test]
    fn persisted_v2_settings_gain_new_builtin_tools_available_on_open() {
        let root = TempDir::new().unwrap();
        let repository = RepositoryRoot::open(root.path().join("documents")).unwrap();
        let mut settings = SettingsConfigurationV2::default();
        // Simulate a document written before tool.skill existed: drop that
        // built-in entry while preserving one user-enabled entry.
        settings.tools.retain(|tool| tool.id != "tool.skill");
        assert_eq!(
            settings.tools.len(),
            super::super::tool_registry::native_plugin().tools.len() - 1
        );
        // The default was already applied to this document, so the repair must
        // not re-enable anything the user turned off.
        settings.tools_defaulted_enabled = true;
        settings.tools[3].enabled = false;
        repository
            .save(
                DocumentKind::Configuration,
                SETTINGS_ID,
                None,
                &json_document(&settings).unwrap(),
            )
            .unwrap();

        let repaired = CanonicalDocuments::open(root.path()).unwrap();
        assert_eq!(repaired.settings_version, 2);
        assert_eq!(
            repaired.settings.tools.len(),
            super::super::tool_registry::native_plugin().tools.len()
        );
        assert!(
            repaired
                .settings
                .tools
                .iter()
                .any(|tool| tool.id == "tool.skill" && tool.enabled),
            "a newly bundled tool is available, like every other default"
        );
        assert!(
            repaired.settings.tools.iter().any(|tool| !tool.enabled),
            "a tool the user turned off is never turned back on"
        );
        drop(repaired);

        let reopened = CanonicalDocuments::open(root.path()).unwrap();
        assert_eq!(
            reopened.settings.tools.len(),
            super::super::tool_registry::native_plugin().tools.len()
        );
    }

    #[test]
    fn bundled_tools_are_enabled_by_default_exactly_once() {
        let root = TempDir::new().unwrap();
        let repository = RepositoryRoot::open(root.path().join("documents")).unwrap();
        // A document written while bundled tools started disabled has no marker
        // and every tool off.
        let mut settings = SettingsConfigurationV2::default();
        settings.tools_defaulted_enabled = false;
        for tool in &mut settings.tools {
            tool.enabled = false;
        }
        repository
            .save(
                DocumentKind::Configuration,
                SETTINGS_ID,
                None,
                &json_document(&settings).unwrap(),
            )
            .unwrap();

        let repaired = CanonicalDocuments::open(root.path()).unwrap();
        assert!(repaired.settings.tools_defaulted_enabled);
        assert!(
            repaired.settings.tools.iter().all(|tool| tool.enabled),
            "the first load after the upgrade makes every bundled tool available"
        );
        let version = repaired.settings_version;
        drop(repaired);

        // A tool the user turns off afterwards is never turned back on.
        let mut edited = CanonicalDocuments::open(root.path()).unwrap();
        edited.settings.tools[3].enabled = false;
        repository
            .save(
                DocumentKind::Configuration,
                SETTINGS_ID,
                Some(version),
                &json_document(&edited.settings).unwrap(),
            )
            .unwrap();
        drop(edited);
        let reopened = CanonicalDocuments::open(root.path()).unwrap();
        assert!(!reopened.settings.tools[3].enabled);
        assert!(reopened.settings.tools_defaulted_enabled);
    }

    #[test]
    fn persisted_project_only_image_reader_is_upgraded_once_on_open() {
        let root = TempDir::new().unwrap();
        let repository = RepositoryRoot::open(root.path().join("documents")).unwrap();
        let mut settings = SettingsConfigurationV2::default();
        let image = settings
            .tools
            .iter_mut()
            .find(|t| t.id == "tool.image.read")
            .unwrap();
        image.enabled = true;
        image.requires_project = true;
        image
            .configuration
            .insert("authorityMode".into(), Value::from("project_files"));
        repository
            .save(
                DocumentKind::Configuration,
                SETTINGS_ID,
                None,
                &json_document(&settings).unwrap(),
            )
            .unwrap();

        let repaired = CanonicalDocuments::open(root.path()).unwrap();
        assert_eq!(repaired.settings_version, 2);
        let image = repaired
            .settings
            .tools
            .iter()
            .find(|t| t.id == "tool.image.read")
            .unwrap();
        assert!(image.enabled);
        assert!(!image.requires_project);
        assert_eq!(image.configuration["authorityMode"], "local_images");
        drop(repaired);
        assert_eq!(
            CanonicalDocuments::open(root.path())
                .unwrap()
                .settings_version,
            2
        );
    }

    #[test]
    fn persisted_legacy_project_tool_limits_are_narrowed_once_before_validation() {
        let root = TempDir::new().unwrap();
        let repository = RepositoryRoot::open(root.path().join("documents")).unwrap();
        let mut settings = SettingsConfigurationV2::default();
        settings.tools[0]
            .configuration
            .insert("maximumBytes".into(), Value::from(1_048_576_u64));
        settings.tools[1]
            .configuration
            .insert("maximumResults".into(), Value::from(1_024_u64));
        repository
            .save(
                DocumentKind::Configuration,
                SETTINGS_ID,
                None,
                &json_document(&settings).unwrap(),
            )
            .unwrap();

        let repaired = CanonicalDocuments::open(root.path()).unwrap();
        assert_eq!(repaired.settings_version, 2);
        assert_eq!(
            repaired.settings.tools[0].configuration["maximumBytes"],
            Value::from(crate::runtime::PROJECT_FILE_READ_MAXIMUM_BYTES_V1)
        );
        assert_eq!(
            repaired.settings.tools[1].configuration["maximumResults"],
            Value::from(crate::runtime::PROJECT_FILE_SEARCH_MAXIMUM_RESULTS_V1)
        );
        drop(repaired);

        let reopened = CanonicalDocuments::open(root.path()).unwrap();
        assert_eq!(reopened.settings_version, 2);
    }

    #[test]
    fn unsupported_future_settings_remain_lossless_and_are_not_opened_as_editable() {
        let root = TempDir::new().unwrap();
        let repository = RepositoryRoot::open(root.path().join("documents")).unwrap();
        let raw = br#"{"schemaVersion":3,"futureSection":{"value":42}}"#;
        repository
            .import_inert(
                DocumentKind::Configuration,
                SETTINGS_ID,
                None,
                &JsonDocument::parse(raw.to_vec()).unwrap(),
            )
            .unwrap();

        let error = CanonicalDocuments::open(root.path())
            .err()
            .expect("future settings must fail closed");
        assert!(error.contains("schemaVersion 3 is unsupported"));
        assert_eq!(
            repository
                .export_lossless(DocumentKind::Configuration, SETTINGS_ID)
                .unwrap()
                .unwrap(),
            raw
        );
    }

    #[test]
    fn unsupported_future_workflow_remains_lossless_and_read_only() {
        let root = TempDir::new().unwrap();
        let repository = RepositoryRoot::open(root.path().join("documents")).unwrap();
        let workflow_id = "workflow.future";
        let raw = br#"{
            "schemaVersion": 2,
            "id": "workflow.future",
            "name": "Future workflow",
            "nodes": [{"id":"future.1","type":"future@2","configuration":{"new":true}}],
            "edges": [],
            "futureRoot": {"retained": true}
        }"#;
        repository
            .import_inert(
                DocumentKind::Workflow,
                workflow_id,
                None,
                &JsonDocument::parse(raw.to_vec()).unwrap(),
            )
            .unwrap();

        let mut documents = CanonicalDocuments::open(root.path()).unwrap();
        let snapshot = documents.workflow_snapshot_for(workflow_id);
        assert_eq!(snapshot.version, 1);
        assert!(!snapshot.editable);
        assert_eq!(snapshot.document["futureRoot"]["retained"], json!(true));
        assert!(documents.require_executable_workflow(workflow_id).is_err());
        let error = documents
            .save_workflow_document(workflow_id, snapshot.version, snapshot.document)
            .unwrap_err();
        assert!(error.contains("inspectable read-only"));
        drop(documents);

        assert_eq!(
            repository
                .export_lossless(DocumentKind::Workflow, workflow_id)
                .unwrap()
                .unwrap(),
            raw
        );
    }

    #[test]
    fn arbitrary_structurally_valid_v1_workflow_saves_reloads_and_stays_non_runnable() {
        let root = TempDir::new().unwrap();
        let mut documents = CanonicalDocuments::open(root.path()).unwrap();
        let workflow_id = documents.workflow_library().default_workflow_id;
        let mut arbitrary = documents.workflow_snapshot_for(&workflow_id).document;
        arbitrary["name"] = json!("Advanced future harness");
        arbitrary["nodes"] = json!([
            {
                "id": "future.1",
                "type": "plugin.future@2",
                "position": {"x": 17, "y": 29, "futureLayout": [1, 2]},
                "configuration": {"futureOption": {"retained": true}},
                "capabilityStatus": "missing",
                "futureNode": {"retained": true}
            },
            {"id": "output.custom", "type": "output"}
        ]);
        arbitrary["edges"] = json!([{
            "id": "future-edge",
            "source": "future.1",
            "target": "output.custom",
            "sourcePort": "future.out",
            "targetPort": "future.in",
            "futureEdge": {"retained": true}
        }]);
        arbitrary["futureRoot"] = json!({"retained": true});
        assert_eq!(documents.save_workflow(1, arbitrary.clone()).unwrap(), 2);
        assert_eq!(
            documents.workflow_snapshot_for(&workflow_id).document,
            arbitrary
        );
        assert!(documents.workflow_snapshot_for(&workflow_id).editable);
        assert!(documents.require_executable_workflow(&workflow_id).is_err());

        drop(documents);
        let reopened = CanonicalDocuments::open(root.path()).unwrap();
        assert_eq!(reopened.workflow_snapshot_for(&workflow_id).version, 2);
        assert_eq!(
            reopened.workflow_snapshot_for(&workflow_id).document,
            arbitrary
        );
        assert!(reopened.workflow_snapshot_for(&workflow_id).editable);
        assert!(reopened.require_executable_workflow(&workflow_id).is_err());
    }

    #[test]
    fn workflow_save_rejects_broken_references_without_replacing_the_document() {
        let root = TempDir::new().unwrap();
        let mut documents = CanonicalDocuments::open(root.path()).unwrap();
        let workflow_id = documents.workflow_library().default_workflow_id;
        let mut broken = documents.workflow_snapshot_for(&workflow_id).document;
        broken["nodes"] = json!([{"id": "input", "type": "input"}]);
        broken["edges"] = json!([{"id": "broken", "source": "input", "target": "missing"}]);
        let error = documents.save_workflow(1, broken).unwrap_err();
        assert!(error.contains("target 'missing' does not exist"));
        assert_eq!(
            documents
                .workflow_snapshot_for(&documents.default_workflow_id)
                .version,
            1
        );
        assert!(documents.require_executable_workflow(&workflow_id).is_ok());
    }

    #[test]
    fn duplicate_nodes_are_rejected_for_every_workflow_shape() {
        let mut duplicate = bundled_workflow_template("simple-chat").unwrap();
        duplicate["nodes"] = json!([
            {"id":"input.1","type":"input"},
            {"id":"input.1","type":"input"},
            {"id":"output.1","type":"output"},
            {"id":"wait.1","type":"wait"}
        ]);
        assert!(validate_editable_workflow_graph(&duplicate).is_err());
    }

    #[test]
    fn duplicate_edges_are_rejected_for_every_workflow_shape() {
        let mut duplicate = bundled_workflow_template("simple-chat").unwrap();
        duplicate["edges"] = json!([
            {"id":"duplicate","source":"input.1","target":"agent.1"},
            {"id":"duplicate","source":"input.1","target":"agent.1"},
            {"source":"output.1","target":"wait.1"}
        ]);
        assert!(validate_editable_workflow_graph(&duplicate).is_err());
    }

    #[test]
    fn library_seeds_exactly_the_json_bundle_with_its_declared_default() {
        let root = TempDir::new().unwrap();
        let documents = CanonicalDocuments::open(root.path()).unwrap();
        let bundled = bundled_workflow_library().unwrap();
        let seeded = bundled
            .workflows
            .iter()
            .filter(|template| template.seed_on_fresh_profile)
            .collect::<Vec<_>>();
        let library = documents.workflow_library();
        assert_eq!(library.entries.len(), seeded.len());
        assert_eq!(library.default_workflow_id, bundled.default_workflow_id);
        for template in seeded {
            let id = template.document["id"].as_str().unwrap();
            assert!(library.entries.iter().any(|entry| entry.id == id));
            assert_eq!(
                documents.workflow_snapshot_for(id).document,
                template.document
            );
            assert!(documents.require_executable_workflow(id).is_ok());
        }

        drop(documents);
        let reopened = CanonicalDocuments::open(root.path()).unwrap();
        assert_eq!(
            reopened.workflow_library().entries.len(),
            library.entries.len()
        );
        assert_eq!(
            reopened.workflow_library().default_workflow_id,
            library.default_workflow_id
        );
    }

    #[test]
    fn exact_legacy_standard_agent_plan_is_migrated_to_the_structured_contract() {
        // A stored Standard workflow from before the structured plan contract.
        // (The shipped Standard no longer plans, so this is built explicitly.)
        let mut workflow = json!({
            "schemaVersion": 1,
            "id": "workflow.standard-agent",
            "name": "Standard",
            "nodes": [
                {"id":"input.1","type":"input"},
                {"id":"plan.1","type":"model_call","configuration":{
                    "modelTierId":"tier:balanced",
                    "instructions": LEGACY_STANDARD_PLAN_INSTRUCTIONS
                }},
                {"id":"agent.1","type":"agent","configuration":{"modelTierId":"tier:balanced","toolIds":[]}},
                {"id":"output.1","type":"output"},
                {"id":"wait.1","type":"wait"}
            ],
            "edges": []
        });

        assert!(migrate_standard_agent_plan_contract(&mut workflow));
        let configuration = workflow["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["id"] == "plan.1")
            .unwrap()["configuration"]
            .as_object()
            .unwrap();
        assert_eq!(
            configuration.get("instructions").and_then(Value::as_str),
            Some(STRUCTURED_STANDARD_PLAN_INSTRUCTIONS)
        );
        assert_eq!(
            configuration.get("outputContract").and_then(Value::as_str),
            Some("plan")
        );
        assert!(!migrate_standard_agent_plan_contract(&mut workflow));
    }

    #[test]
    fn the_shipped_triage_classifier_is_scoped_once_and_edits_are_preserved() {
        let mut workflow = bundled_workflow_template("triage-router").unwrap();
        workflow["nodes"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|node| node["id"] == "classify.1")
            .unwrap()["configuration"]["instructions"] =
            Value::String(LEGACY_TRIAGE_CLASSIFIER_INSTRUCTIONS.into());

        assert!(migrate_triage_router_classifier(&mut workflow));
        assert_eq!(
            workflow["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|node| node["id"] == "classify.1")
                .unwrap()["configuration"]["instructions"],
            Value::String(TRIAGE_CLASSIFIER_INSTRUCTIONS.into())
        );
        // The migration is idempotent.
        assert!(!migrate_triage_router_classifier(&mut workflow));

        // A user-edited classifier prompt is preserved verbatim.
        let mut edited = bundled_workflow_template("triage-router").unwrap();
        edited["nodes"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|node| node["id"] == "classify.1")
            .unwrap()["configuration"]["instructions"] = Value::String("Classify my way.".into());
        assert!(!migrate_triage_router_classifier(&mut edited));
        assert_eq!(
            edited["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|node| node["id"] == "classify.1")
                .unwrap()["configuration"]["instructions"],
            Value::String("Classify my way.".into())
        );
    }

    #[test]
    fn an_existing_profile_is_not_backfilled_with_bundled_workflows() {
        let root = TempDir::new().unwrap();
        let repository = RepositoryRoot::open(root.path().join("documents")).unwrap();
        let workflow_id = "workflow.existing";
        let mut existing = bundled_workflow_template("blank").unwrap();
        existing["id"] = json!(workflow_id);
        existing["name"] = json!("Existing workflow");
        repository
            .save(
                DocumentKind::Workflow,
                workflow_id,
                None,
                &json_document(&existing).unwrap(),
            )
            .unwrap();
        let documents = CanonicalDocuments::open(root.path()).unwrap();
        let library = documents.workflow_library();
        assert_eq!(library.default_workflow_id, workflow_id);
        assert_eq!(library.entries.len(), 1);
        assert_eq!(library.entries[0].id, workflow_id);
    }

    #[test]
    fn library_crud_create_rename_duplicate_delete_and_set_default() {
        let root = TempDir::new().unwrap();
        let mut documents = CanonicalDocuments::open(root.path()).unwrap();
        // The bundle seeds several workflows; the CRUD assertions below are
        // relative to whatever it ships rather than a fixed library size.
        let seeded = documents.workflow_library().entries.len();

        let (created_id, created_version) = documents
            .create_workflow("Research loop", Some("standard-agent"))
            .unwrap();
        assert_eq!(created_id, "workflow.custom.1");
        assert_eq!(created_version, 1);
        let snapshot = documents.workflow_snapshot_for(&created_id);
        assert_eq!(snapshot.document["name"], "Research loop");
        assert_eq!(
            snapshot.document["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|node| node.get("type").and_then(Value::as_str) == Some("agent"))
                .count(),
            1
        );

        assert_eq!(
            documents
                .rename_workflow(&created_id, "Research v2")
                .unwrap(),
            2
        );
        assert_eq!(
            documents.workflow_snapshot_for(&created_id).document["name"],
            "Research v2"
        );

        let (duplicate_id, duplicate_version) = documents
            .duplicate_workflow(&created_id, "Research copy")
            .unwrap();
        assert_eq!(duplicate_id, "workflow.custom.2");
        assert_eq!(duplicate_version, 1);
        assert_eq!(
            documents.workflow_snapshot_for(&duplicate_id).document["name"],
            "Research copy"
        );

        let library_version = documents.set_default_workflow(&duplicate_id).unwrap();
        assert_eq!(
            documents.workflow_library().default_workflow_id,
            duplicate_id
        );

        // A name the library already shows is refused: the name is what every
        // dropdown displays, so two entries may never share one.
        assert!(
            documents
                .create_workflow("Research v2", Some("blank"))
                .unwrap_err()
                .contains("already exists")
        );
        assert!(
            documents
                .duplicate_workflow(&created_id, "research v2")
                .unwrap_err()
                .contains("already exists")
        );

        // The default workflow is refused, so another entry is deleted instead.
        assert!(
            documents
                .delete_workflow(&duplicate_id)
                .unwrap_err()
                .contains("default workflow cannot be deleted")
        );
        documents.delete_workflow(&created_id).unwrap();
        assert!(
            !documents
                .workflow_library()
                .entries
                .iter()
                .any(|entry| entry.id == created_id)
        );
        assert_eq!(
            documents.workflow_library().default_workflow_id,
            duplicate_id
        );
        // Deleting another workflow never rewrites the default marker.
        assert_eq!(documents.workflow_library().version, library_version);

        drop(documents);
        let reopened = CanonicalDocuments::open(root.path()).unwrap();
        assert_eq!(reopened.workflow_library().entries.len(), seeded + 1);
        assert!(
            !reopened
                .workflow_library()
                .entries
                .iter()
                .any(|entry| entry.id == created_id)
        );
    }

    #[test]
    fn save_as_stores_a_new_named_workflow_or_refuses_without_a_trace() {
        let root = TempDir::new().unwrap();
        let mut documents = CanonicalDocuments::open(root.path()).unwrap();
        let mut document = documents
            .workflow_snapshot_for(&documents.default_workflow_id)
            .document;
        document["id"] = Value::String("workflow.foreign".into());
        document["name"] = Value::String("Imported Harness".into());

        let (saved_id, version) = documents
            .save_workflow_as("Imported Harness", document.clone())
            .unwrap();
        assert_eq!(saved_id, "workflow.custom.1");
        assert_eq!(version, 1);
        let stored = documents.workflow_snapshot_for(&saved_id).document;
        // The stored document carries its new library identity and the entered
        // name, and every other field of the saved document survives verbatim.
        assert_eq!(stored["id"], "workflow.custom.1");
        assert_eq!(stored["name"], "Imported Harness");
        assert_eq!(stored["nodes"], document["nodes"]);
        assert!(
            documents
                .workflow_library()
                .entries
                .iter()
                .any(|entry| entry.id == saved_id && entry.name == "Imported Harness")
        );

        // A name the folder already shows is refused before anything is written.
        let before = documents.workflow_library();
        assert!(
            documents
                .save_workflow_as("imported harness", document.clone())
                .unwrap_err()
                .contains("already exists")
        );
        // A document this build cannot store is refused the same way.
        let mut future = document.clone();
        future["schemaVersion"] = Value::from(2);
        assert!(
            documents
                .save_workflow_as("Future Harness", future)
                .unwrap_err()
                .contains("schema version 1")
        );
        assert!(
            documents
                .save_workflow_as("Not An Object", Value::Array(Vec::new()))
                .is_err()
        );
        let after = documents.workflow_library();
        assert_eq!(after.entries.len(), before.entries.len());
        assert_eq!(after.version, before.version);
    }

    #[test]
    fn library_refuses_deleting_the_default_workflow_and_unknown_targets() {
        let root = TempDir::new().unwrap();
        let mut documents = CanonicalDocuments::open(root.path()).unwrap();
        // Keep the bundled default workflow and remove every other entry, so
        // the library holds one workflow and it is the default one.
        let default_id = documents.workflow_library().default_workflow_id.clone();
        let others: Vec<String> = documents
            .workflow_library()
            .entries
            .iter()
            .map(|entry| entry.id.clone())
            .filter(|id| *id != default_id)
            .collect();
        for id in &others {
            documents.delete_workflow(id).unwrap();
        }
        assert_eq!(documents.workflow_library().entries.len(), 1);
        assert!(
            documents
                .delete_workflow(&default_id)
                .unwrap_err()
                .contains("default workflow cannot be deleted")
        );
        assert!(
            documents
                .create_workflow("nope", Some("missing-template"))
                .is_err()
        );
        assert!(
            documents
                .set_default_workflow("workflow.missing")
                .unwrap_err()
                .contains("does not exist")
        );
        assert!(documents.rename_workflow("workflow.missing", "x").is_err());
        assert!(
            documents
                .duplicate_workflow("workflow.missing", "x")
                .is_err()
        );
    }

    /// One bounded loop: input -> loop header -> agent region -> back edge, with
    /// the exit and exhaustion routes leaving the region for the terminal node.
    fn loop_graph() -> Value {
        json!({
            "schemaVersion": 1,
            "nodes": [
                {"id":"input.1","type":"input"},
                {"id":"loop.1","type":"loop","configuration":{
                    "exitCondition":{"kind":"exists","path":"done"},
                    "maximumIterations":4
                }},
                {"id":"agent.1","type":"agent","configuration":{"modelTierId":"tier:balanced","toolIds":[]}},
                {"id":"wait.1","type":"wait"}
            ],
            "edges": [
                {"id":"e1","source":"input.1","target":"loop.1"},
                {"id":"e2","source":"loop.1","target":"agent.1","configuration":{"route":"body"}},
                {"id":"e3","source":"loop.1","target":"wait.1","configuration":{"route":"exit"}},
                {"id":"e4","source":"loop.1","target":"wait.1","configuration":{"route":"fallback"}},
                {"id":"e5","source":"agent.1","target":"loop.1","configuration":{"route":"feedback"}}
            ]
        })
    }

    #[test]
    fn catalog_accepts_a_declared_bounded_loop_and_its_region() {
        let document = loop_graph();
        assert_eq!(validate_v1_executable_catalog(&document), Ok(()));
        let types = BTreeMap::from([
            ("input.1".to_owned(), "input".to_owned()),
            ("loop.1".to_owned(), "loop".to_owned()),
            ("agent.1".to_owned(), "agent".to_owned()),
            ("wait.1".to_owned(), "wait".to_owned()),
        ]);
        let iterations = BTreeMap::from([("loop.1".to_owned(), Some(4_u32))]);
        let edges = vec![
            ("input.1".to_owned(), "loop.1".to_owned(), None),
            (
                "loop.1".to_owned(),
                "agent.1".to_owned(),
                Some("body".to_owned()),
            ),
            (
                "loop.1".to_owned(),
                "wait.1".to_owned(),
                Some("exit".to_owned()),
            ),
            (
                "loop.1".to_owned(),
                "wait.1".to_owned(),
                Some("fallback".to_owned()),
            ),
            (
                "agent.1".to_owned(),
                "loop.1".to_owned(),
                Some("feedback".to_owned()),
            ),
        ];
        let regions = analyze_loop_regions(&types, &iterations, &edges).expect("region analysis");
        let region = regions.get("loop.1").expect("declared region");
        assert_eq!(region.region, vec!["agent.1".to_owned()]);
        assert_eq!(region.body_edge, 1);
        assert_eq!(region.exit_edge, 2);
        assert_eq!(region.fallback_edge, 3);
        assert_eq!(region.feedback_edge, 4);
        assert_eq!(region.maximum_iterations, Some(4));
    }

    #[test]
    fn catalog_rejects_undeclared_cycles_and_malformed_loops() {
        // The declared feedback edge is the only legal back edge: any other
        // cycle is still refused.
        let mut undeclared = loop_graph();
        undeclared["edges"]
            .as_array_mut()
            .expect("edges")
            .push(json!({"id":"e6","source":"wait.1","target":"input.1"}));
        assert!(
            validate_v1_executable_catalog(&undeclared)
                .unwrap_err()
                .contains("acyclic")
        );

        // A loop without its declared feedback edge is not a loop at all.
        let mut unclosed = loop_graph();
        unclosed["edges"]
            .as_array_mut()
            .expect("edges")
            .retain(|edge| edge["configuration"]["route"] != json!("feedback"));
        assert!(
            validate_v1_executable_catalog(&unclosed)
                .unwrap_err()
                .contains("requires exactly one declared feedback edge")
        );

        // A feedback edge must close a loop, not just point at anything.
        let mut misplaced = loop_graph();
        misplaced["edges"][4]["target"] = json!("wait.1");
        assert!(
            validate_v1_executable_catalog(&misplaced)
                .unwrap_err()
                .contains("does not target a loop node")
        );

        // Every loop declares exactly one body, exit and fallback route.
        for route in ["body", "exit", "fallback"] {
            let mut missing = loop_graph();
            missing["edges"]
                .as_array_mut()
                .expect("edges")
                .retain(|edge| edge["configuration"]["route"] != json!(route));
            assert!(
                validate_v1_executable_catalog(&missing)
                    .unwrap_err()
                    .contains("requires exactly one body, exit and fallback route"),
                "missing {route} route must fail"
            );
        }

        // One feedback edge per loop.
        let mut doubled = loop_graph();
        doubled["edges"]
            .as_array_mut()
            .expect("edges")
            .push(json!({"id":"e6","source":"agent.1","target":"loop.1","configuration":{"route":"feedback"}}));
        assert!(
            validate_v1_executable_catalog(&doubled)
                .unwrap_err()
                .contains("more than one feedback edge")
        );

        // The region is single-entry: no second transition may enter it.
        let mut second_entry = loop_graph();
        second_entry["edges"]
            .as_array_mut()
            .expect("edges")
            .push(json!({"id":"e6","source":"input.1","target":"agent.1"}));
        assert!(
            validate_v1_executable_catalog(&second_entry)
                .unwrap_err()
                .contains("single entry")
        );

        // The region is single-exit: only the declared feedback edge may leave
        // it, so a second undirected back edge to the header is refused.
        let mut second_exit = loop_graph();
        second_exit["edges"]
            .as_array_mut()
            .expect("edges")
            .push(json!({"id":"e6","source":"agent.1","target":"loop.1"}));
        assert!(
            validate_v1_executable_catalog(&second_exit)
                .unwrap_err()
                .contains("single exit"),
            "{:?}",
            validate_v1_executable_catalog(&second_exit)
        );

        // A loop never crosses a Wait boundary or a Chat terminal state.
        let mut encloses_terminal = loop_graph();
        encloses_terminal["nodes"]
            .as_array_mut()
            .expect("nodes")
            .push(json!({"id":"wait.2","type":"wait"}));
        encloses_terminal["edges"]
            .as_array_mut()
            .expect("edges")
            .push(json!({"id":"e6","source":"agent.1","target":"wait.2"}));
        encloses_terminal["edges"][4]["source"] = json!("wait.2");
        assert!(
            validate_v1_executable_catalog(&encloses_terminal)
                .unwrap_err()
                .contains("never crosses a Wait boundary")
        );

        // An omitted bound is a loop that repeats until its exit condition
        // holds; the exit condition itself is the one required contract.
        let mut unbounded = loop_graph();
        unbounded["nodes"][1]["configuration"] = json!({"exitCondition":{"kind":"always"}});
        assert_eq!(
            validate_v1_executable_catalog(&unbounded),
            Ok(()),
            "a loop without a declared bound repeats until its condition holds"
        );
        let mut no_condition = loop_graph();
        no_condition["nodes"][1]["configuration"] = json!({"maximumIterations":4});
        assert!(
            validate_v1_executable_catalog(&no_condition)
                .unwrap_err()
                .contains("exitCondition predicate")
        );
        // A declared bound is the author's positive integer, not a platform
        // ceiling: 65 is fine, zero and non-integers are not.
        for bound in [json!(0), json!(1.5), json!(-3), json!(4_294_967_296_u64)] {
            let mut bad_bound = loop_graph();
            bad_bound["nodes"][1]["configuration"]["maximumIterations"] = bound.clone();
            assert!(
                validate_v1_executable_catalog(&bad_bound)
                    .unwrap_err()
                    .contains("must be a positive integer when declared"),
                "bound {bound} must be refused"
            );
        }
        let mut large_bound = loop_graph();
        large_bound["nodes"][1]["configuration"]["maximumIterations"] = json!(65);
        assert_eq!(validate_v1_executable_catalog(&large_bound), Ok(()));
        let mut bad_predicate = loop_graph();
        bad_predicate["nodes"][1]["configuration"]["exitCondition"] = json!({"kind":"unsupported"});
        assert!(
            validate_v1_executable_catalog(&bad_predicate)
                .unwrap_err()
                .contains("predicate kind 'unsupported' is unsupported")
        );
    }

    #[test]
    fn a_loop_declared_through_typed_source_handles_is_accepted() {
        // The editor writes the route as a typed source handle; imported and
        // saved documents carry configuration.route. Both declare the same loop.
        let mut document = loop_graph();
        for edge in document["edges"].as_array_mut().expect("edges") {
            if let Some(route) = edge["configuration"]["route"].as_str() {
                let route = route.to_owned();
                edge["sourcePort"] = json!(route);
                edge["configuration"] = json!({});
            }
        }
        assert_eq!(
            validate_v1_executable_catalog(&document),
            Ok(()),
            "{:?}",
            validate_v1_executable_catalog(&document)
        );
    }

    #[test]
    fn catalog_bounds_loop_nesting() {
        // Each level is a loop whose region holds the next loop plus the node
        // that closes it; only the outermost routes may leave for the terminal.
        let nested = |depth: usize| {
            let mut nodes = vec![
                json!({"id":"input.1","type":"input"}),
                json!({"id":"wait.1","type":"wait"}),
            ];
            let mut edges = vec![json!({"id":"entry","source":"input.1","target":"loop.0"})];
            for level in 0..depth {
                let header = format!("loop.{level}");
                nodes.push(json!({"id":header,"type":"loop","configuration":{
                    "exitCondition":{"kind":"always"},"maximumIterations":2
                }}));
                let leaves = if level == 0 {
                    "wait.1".to_owned()
                } else {
                    format!("join.{}", level - 1)
                };
                edges.push(json!({"id":format!("x{level}"),"source":header,"target":leaves,"configuration":{"route":"exit"}}));
                edges.push(json!({"id":format!("f{level}"),"source":header,"target":leaves,"configuration":{"route":"fallback"}}));
                if level + 1 == depth {
                    nodes.push(json!({"id":format!("step.{level}"),"type":"agent","configuration":{"modelTierId":"tier:balanced","toolIds":[]}}));
                    edges.push(json!({"id":format!("b{level}"),"source":header,"target":format!("step.{level}"),"configuration":{"route":"body"}}));
                    edges.push(json!({"id":format!("back{level}"),"source":format!("step.{level}"),"target":header,"configuration":{"route":"feedback"}}));
                } else {
                    edges.push(json!({"id":format!("b{level}"),"source":header,"target":format!("loop.{}", level + 1),"configuration":{"route":"body"}}));
                    nodes.push(json!({"id":format!("join.{level}"),"type":"agent","configuration":{"modelTierId":"tier:balanced","toolIds":[]}}));
                    edges.push(json!({"id":format!("back{level}"),"source":format!("join.{level}"),"target":header,"configuration":{"route":"feedback"}}));
                }
            }
            json!({"schemaVersion":1,"nodes":nodes,"edges":edges})
        };
        // Five nested loops put the innermost header inside four regions.
        assert_eq!(
            validate_v1_executable_catalog(&nested(5)),
            Ok(()),
            "{:?}",
            validate_v1_executable_catalog(&nested(5))
        );
        assert!(
            validate_v1_executable_catalog(&nested(6))
                .unwrap_err()
                .contains("exceeding the v1 bound of 4")
        );
    }

    #[test]
    fn catalog_rejects_unknown_nodes_cycles_bad_conditions_and_bad_configs() {
        let unknown = json!({
            "schemaVersion": 1,
            "nodes": [
                {"id":"input.1","type":"input"},
                {"id":"plugin.1","type":"plugin.future@2"},
                {"id":"wait.1","type":"wait"}
            ],
            "edges": [
                {"id":"e1","source":"input.1","target":"plugin.1"},
                {"id":"e2","source":"plugin.1","target":"wait.1"}
            ]
        });
        assert!(
            validate_v1_executable_catalog(&unknown)
                .unwrap_err()
                .contains("no installed executor")
        );

        let cycle = json!({
            "schemaVersion": 1,
            "nodes": [
                {"id":"input.1","type":"input"},
                {"id":"agent.1","type":"agent","configuration":{"modelTierId":"tier:balanced","toolIds":[]}},
                {"id":"wait.1","type":"wait"}
            ],
            "edges": [
                {"id":"e1","source":"input.1","target":"agent.1"},
                {"id":"e2","source":"agent.1","target":"input.1"},
                {"id":"e3","source":"agent.1","target":"wait.1"}
            ]
        });
        assert!(
            validate_v1_executable_catalog(&cycle)
                .unwrap_err()
                .contains("acyclic")
        );

        let unrouted_condition = json!({
            "schemaVersion": 1,
            "nodes": [
                {"id":"input.1","type":"input"},
                {"id":"check.1","type":"condition","configuration":{"predicate":{"kind":"always"}}},
                {"id":"agent.1","type":"agent","configuration":{"modelTierId":"tier:balanced","toolIds":[]}},
                {"id":"wait.1","type":"wait"}
            ],
            "edges": [
                {"id":"e1","source":"input.1","target":"check.1"},
                {"id":"e2","source":"check.1","target":"agent.1"},
                {"id":"e3","source":"agent.1","target":"wait.1"}
            ]
        });
        assert!(
            validate_v1_executable_catalog(&unrouted_condition)
                .unwrap_err()
                .contains("requires a route")
        );

        // Control nodes carry the incoming value, so an approval gate and a
        // routed condition may both feed a model node in the same pass.
        let value_carrying_control = json!({
            "schemaVersion": 1,
            "nodes": [
                {"id":"input.1","type":"input"},
                {"id":"plan.1","type":"model_call","configuration":{"modelTierId":"tier:balanced","outputContract":"plan"}},
                {"id":"approve.1","type":"approval","configuration":{"title":"Approve plan"}},
                {"id":"check.1","type":"condition","configuration":{"predicate":{"kind":"always"}}},
                {"id":"agent.1","type":"agent","configuration":{"modelTierId":"tier:balanced","toolIds":[]}},
                {"id":"output.1","type":"output"},
                {"id":"wait.1","type":"wait"}
            ],
            "edges": [
                {"id":"e1","source":"input.1","target":"plan.1"},
                {"id":"e2","source":"plan.1","target":"approve.1"},
                {"id":"e3","source":"approve.1","target":"check.1"},
                {"id":"e4","source":"check.1","target":"agent.1","configuration":{"route":"true"}},
                {"id":"e5","source":"check.1","target":"output.1","configuration":{"route":"false"}},
                {"id":"e6","source":"agent.1","target":"output.1"},
                {"id":"e7","source":"output.1","target":"wait.1"}
            ]
        });
        validate_v1_executable_catalog(&value_carrying_control)
            .expect("an approval gate and a routed condition may feed model nodes");

        let bad_agent = json!({
            "schemaVersion": 1,
            "nodes": [
                {"id":"input.1","type":"input"},
                {"id":"agent.1","type":"agent","configuration":{"modelTierId":"tier:balanced","toolIds":[],"unexpected":99}},
                {"id":"wait.1","type":"wait"}
            ],
            "edges": [
                {"id":"e1","source":"input.1","target":"agent.1"},
                {"id":"e2","source":"agent.1","target":"wait.1"}
            ]
        });
        assert!(
            validate_v1_executable_catalog(&bad_agent)
                .unwrap_err()
                .contains("accepts exactly")
        );

        let unreachable = json!({
            "schemaVersion": 1,
            "nodes": [
                {"id":"input.1","type":"input"},
                {"id":"agent.1","type":"agent","configuration":{"modelTierId":"tier:balanced","toolIds":[]}},
                {"id":"orphan.1","type":"output"},
                {"id":"wait.1","type":"wait"}
            ],
            "edges": [
                {"id":"e1","source":"input.1","target":"agent.1"},
                {"id":"e2","source":"agent.1","target":"wait.1"}
            ]
        });
        assert!(
            validate_v1_executable_catalog(&unreachable)
                .unwrap_err()
                .contains("reachable")
        );
    }

    #[test]
    fn agent_compaction_overlay_is_admitted_only_in_its_declared_shape() {
        let document = |compaction: Value| {
            json!({
                "schemaVersion": 1,
                "nodes": [
                    {"id":"input.1","type":"input"},
                    {
                        "id":"agent.1",
                        "type":"agent",
                        "configuration": {
                            "modelTierId":"tier:balanced",
                            "toolIds":["tool.todo"],
                            "compaction": compaction,
                        },
                    },
                    {"id":"output.1","type":"output"},
                    {"id":"wait.1","type":"wait"},
                ],
                "edges": [
                    {"id":"e.1","source":"input.1","target":"agent.1"},
                    {"id":"e.2","source":"agent.1","target":"output.1"},
                    {"id":"e.3","source":"output.1","target":"wait.1"},
                ],
            })
        };
        validate_v1_executable_catalog(&document(json!({
            "auto": false,
            "pruneToolResults": true,
            "thresholdChars": 2048,
            "headChars": 1024,
            "tailChars": 256,
        })))
        .expect("a declared overlay is admitted");
        // A node may also declare a subset, inheriting the rest.
        validate_v1_executable_catalog(&document(json!({"auto": false})))
            .expect("a partial overlay is admitted");

        for (compaction, expected) in [
            (json!({"thresholdRatio": 0.5}), "accepts exactly"),
            (json!({"auto": "no"}), "auto must be a boolean"),
            (
                json!({"pruneToolResults": 1}),
                "pruneToolResults must be a boolean",
            ),
            (json!({"thresholdChars": 0}), "thresholdChars must be 1..="),
            (json!({"headChars": 2_000_000}), "headChars must be 0..="),
            (json!({"summarizationModel": "x"}), "accepts exactly"),
            (json!([]), "must be an object"),
        ] {
            let error = validate_v1_executable_catalog(&document(compaction.clone()))
                .expect_err(&format!("{compaction} must be rejected"));
            assert!(
                error.contains(expected),
                "{compaction}: expected '{expected}' in {error}"
            );
        }
    }

    #[test]
    fn catalog_accepts_settings_derived_comfyui_tool_bindings() {
        // A workflow saved from the tool selector binds ComfyUI capabilities by
        // id: one Settings-derived workflow tool plus the two authoring helpers.
        // Whether a workflow tool is enabled is answered at freeze, so the
        // document must stay executable and must not stop the Run from starting.
        let document = json!({
            "schemaVersion": 1,
            "nodes": [
                {"id":"input.1","type":"input"},
                {"id":"agent.1","type":"agent","configuration":{
                    "modelTierId":"tier:balanced",
                    "toolIds":[
                        "tool.todo",
                        "mcp:FFmpeg media tools",
                        "comfyui.krea-2-turbo-text-to-image-upscaled",
                        "comfyui.get_workflow",
                        "comfyui.list_node_types",
                        "comfyui.free_memory"
                    ]
                }},
                {"id":"output.1","type":"output"},
                {"id":"wait.1","type":"wait"}
            ],
            "edges": [
                {"id":"e.1","source":"input.1","target":"agent.1"},
                {"id":"e.2","source":"agent.1","target":"output.1"},
                {"id":"e.3","source":"output.1","target":"wait.1"}
            ]
        });
        validate_v1_executable_catalog(&document)
            .expect("a workflow the tool selector produced must stay executable");

        // The single-tool node binding rule shares the predicate, so every id
        // the selector offers must pass it too.
        for binding in [
            "tool.todo",
            "mcp:FFmpeg media tools",
            "comfyui.krea-2-turbo-text-to-image-upscaled",
            "comfyui.get_workflow",
            "comfyui.list_node_types",
            "comfyui.free_memory",
        ] {
            assert!(
                is_tool_binding_id(binding),
                "{binding} must be an executable tool binding"
            );
        }
        // A near miss stays refused, so the rule still catches a wrong prefix.
        for foreign in [
            "comfyui",
            "comfyui_workflow",
            "comfyuiX.list",
            "tool",
            "mcp",
        ] {
            assert!(
                !is_tool_binding_id(foreign),
                "{foreign} must not pass as a tool binding"
            );
        }
    }

    #[test]
    fn catalog_accepts_the_standard_agent_graph_with_conditions_and_parallelism() {
        validate_v1_executable_catalog(&bundled_workflow_template("standard-agent").unwrap())
            .unwrap();
        let branched = json!({
            "schemaVersion": 1,
            "nodes": [
                {"id":"input.1","type":"input"},
                {"id":"check.1","type":"condition","configuration":{"predicate":{"kind":"exists","path":"text"}}},
                {"id":"plan.1","type":"model_call","configuration":{"modelTierId":"tier:balanced","reasoningEffort":"high","enableThinking":true}},
                {"id":"agent.1","type":"agent","configuration":{"modelTierId":"tier:balanced","toolIds":["tool.todo"],"reasoningEffort":null,"enableThinking":false}},
                {"id":"output.1","type":"output"},
                {"id":"wait.1","type":"wait"}
            ],
            "edges": [
                {"id":"e1","source":"input.1","target":"check.1"},
                {"id":"e2","source":"check.1","target":"plan.1","configuration":{"route":"true"}},
                {"id":"e3","source":"check.1","target":"agent.1","configuration":{"route":"false"}},
                {"id":"e4","source":"plan.1","target":"agent.1"},
                {"id":"e5","source":"agent.1","target":"output.1"},
                {"id":"e6","source":"output.1","target":"wait.1"}
            ]
        });
        validate_v1_executable_catalog(&branched).unwrap();
        let mut invalid = branched;
        invalid["nodes"][2]["configuration"]["reasoningEffort"] = json!("unbounded");
        assert!(
            validate_v1_executable_catalog(&invalid)
                .unwrap_err()
                .contains("reasoningEffort")
        );
    }

    #[test]
    fn legacy_agent_aggregate_limits_are_removed_without_changing_other_configuration() {
        let mut workflow = json!({
            "schemaVersion": 1,
            "nodes": [{
                "id": "agent.1",
                "type": "agent",
                "configuration": {
                    "modelTierId": "tier:balanced",
                    "toolIds": ["tool.todo"],
                    "maxTurns": 8,
                    "timeoutSeconds": 30,
                    "instructions": "Keep working until done."
                }
            }],
            "edges": []
        });

        assert!(migrate_agent_aggregate_limits(&mut workflow));
        assert!(
            workflow["nodes"][0]["configuration"]
                .get("maxTurns")
                .is_none()
        );
        assert!(
            workflow["nodes"][0]["configuration"]
                .get("timeoutSeconds")
                .is_none()
        );
        assert_eq!(
            workflow["nodes"][0]["configuration"]["instructions"],
            "Keep working until done."
        );
        assert!(!migrate_agent_aggregate_limits(&mut workflow));
    }
    fn valid_contract() -> Value {
        json!({
            "kind": "json_schema",
            "name": "judge_verdict",
            "schema": {
                "type": "object",
                "properties": {
                    "overallScore": {"type": "number", "minimum": 0, "maximum": 100},
                    "hardVetoes": {"type": "array", "items": {"type": "string"}},
                    "verdict": {"type": "string", "enum": ["pass", "revise"]}
                },
                "required": ["overallScore", "hardVetoes"],
                "additionalProperties": false
            }
        })
    }

    fn config_map(value: Value) -> serde_json::Map<String, Value> {
        value.as_object().expect("configuration object").clone()
    }

    #[test]
    fn fresh_context_accepts_booleans_and_rejects_non_booleans() {
        for node_type in ["agent", "model_call"] {
            let mut config = if node_type == "agent" {
                json!({"modelTierId": "tier:balanced", "toolIds": []})
            } else {
                json!({"modelTierId": "tier:balanced"})
            };
            config["freshContext"] = json!(true);
            let config = config_map(config);
            if node_type == "agent" {
                validate_agent_configuration("n", &config).unwrap();
            } else {
                validate_model_call_configuration("n", &config).unwrap();
            }
            let mut false_config = config.clone();
            false_config.insert("freshContext".into(), json!(false));
            if node_type == "agent" {
                validate_agent_configuration("n", &false_config).unwrap();
            } else {
                validate_model_call_configuration("n", &false_config).unwrap();
            }
            for invalid in [json!("true"), json!(1), json!(null), json!({})] {
                let mut bad = config.clone();
                bad.insert("freshContext".into(), invalid);
                let error = if node_type == "agent" {
                    validate_agent_configuration("n", &bad).unwrap_err()
                } else {
                    validate_model_call_configuration("n", &bad).unwrap_err()
                };
                assert!(error.contains("freshContext"), "{error}");
            }
        }
    }

    #[test]
    fn output_contract_validation_accepts_valid_plan_and_json_schema_shapes() {
        let model_call = config_map(json!({
            "modelTierId": "tier:balanced",
            "outputContract": valid_contract()
        }));
        validate_model_call_configuration("n", &model_call).unwrap();
        let plan = config_map(json!({
            "modelTierId": "tier:balanced",
            "outputContract": "plan"
        }));
        validate_model_call_configuration("n", &plan).unwrap();
        let agent = config_map(json!({
            "modelTierId": "tier:balanced",
            "toolIds": [],
            "outputContract": valid_contract()
        }));
        validate_agent_configuration("n", &agent).unwrap();
        // Agent only accepts the json_schema object form, not the Plan contract.
        let agent_plan = config_map(json!({
            "modelTierId": "tier:balanced",
            "toolIds": [],
            "outputContract": "plan"
        }));
        let error = validate_agent_configuration("n", &agent_plan).unwrap_err();
        assert!(error.contains("json_schema contract object"), "{error}");
    }

    #[test]
    fn output_contract_validation_rejects_unknown_keywords_bounds_and_bad_shapes() {
        // Unknown contract keys, wrong kind and bounded name/schema.
        for contract in [
            json!({"kind": "other", "name": "x", "schema": {"type": "object"}}),
            json!({"kind": "json_schema", "name": "", "schema": {"type": "object"}}),
            json!({"kind": "json_schema", "name": "x".repeat(129), "schema": {"type": "object"}}),
            json!({"kind": "json_schema", "name": "x\ny", "schema": {"type": "object"}}),
            json!({"kind": "json_schema", "name": "x", "schema": []}),
            json!({"kind": "json_schema", "name": "x", "schema": {"type": "object"}, "extra": true}),
            json!({
                "kind": "json_schema",
                "name": "x",
                "schema": {"type": "object", "properties": {"a": {"$ref": "https://example.invalid/a"}}}
            }),
            json!({
                "kind": "json_schema",
                "name": "x",
                "schema": {"type": "object", "patternProperties": {"a": {"type": "string"}}}
            }),
            json!({
                "kind": "json_schema",
                "name": "x",
                "schema": {"type": "bogus"}
            }),
            json!({
                "kind": "json_schema",
                "name": "x",
                "schema": {"type": "array", "items": {"type": "string"}, "minItems": -1}
            }),
            json!({
                "kind": "json_schema",
                "name": "x",
                "schema": {"type": "number", "minimum": "0"}
            }),
            json!({
                "kind": "json_schema",
                "name": "x",
                "schema": {"type": "object", "enum": []}
            }),
        ] {
            let config = config_map(json!({
                "modelTierId": "tier:balanced",
                "outputContract": contract
            }));
            let error = validate_model_call_configuration("n", &config).unwrap_err();
            assert!(error.contains("outputContract"), "{error}");
        }
        // Oversized schema bytes are refused.
        let oversized = config_map(json!({
            "modelTierId": "tier:balanced",
            "outputContract": {
                "kind": "json_schema",
                "name": "big",
                "schema": {
                    "type": "object",
                    "properties": {"a": {"const": "x".repeat(16 * 1024)}}
                }
            }
        }));
        assert!(
            validate_model_call_configuration("n", &oversized)
                .unwrap_err()
                .contains("exceeds")
        );
        // A plain string other than "plan" is not an output contract.
        let bad_string = config_map(json!({
            "modelTierId": "tier:balanced",
            "outputContract": "json"
        }));
        assert!(
            validate_model_call_configuration("n", &bad_string)
                .unwrap_err()
                .contains("outputContract")
        );
    }

    #[test]
    fn predicate_validation_accepts_extended_operators_and_rejects_bad_operands() {
        for predicate in [
            json!({"kind": "ne", "path": "status", "value": "fail"}),
            json!({"kind": "gt", "path": "overallScore", "value": 88}),
            json!({"kind": "gte", "path": "overallScore", "value": 88}),
            json!({"kind": "lt", "path": "overallScore", "value": 88.5}),
            json!({"kind": "lte", "path": "overallScore", "value": 88}),
            json!({"kind": "length_eq", "path": "hardVetoes", "value": 0}),
            json!({"kind": "length_gte", "path": "hardVetoes", "value": 1}),
            json!({"kind": "length_lte", "path": "hardVetoes", "value": 2}),
            json!({"kind": "all", "operands": [
                {"kind": "gte", "path": "overallScore", "value": 88},
                {"kind": "length_eq", "path": "hardVetoes", "value": 0}
            ]}),
            json!({"kind": "any", "operands": [
                {"kind": "exists", "path": "done"},
                {"kind": "not", "operand": {"kind": "eq", "path": "x", "value": 1}}
            ]}),
        ] {
            validate_predicate("n", &predicate, 0).unwrap();
        }
        for predicate in [
            json!({"kind": "gt", "path": "score", "value": "88"}),
            json!({"kind": "gte", "value": 88}),
            json!({"kind": "length_eq", "path": "items", "value": -1}),
            json!({"kind": "length_eq", "path": "items", "value": 1.5}),
            json!({"kind": "length_eq", "path": "items", "value": "0"}),
            json!({"kind": "length_eq", "value": 0}),
            json!({"kind": "all", "operands": []}),
        ] {
            assert!(validate_predicate("n", &predicate, 0).is_err(), "{predicate}");
        }
        let too_many = json!({"kind": "any", "operands": [
            {"kind": "always"}, {"kind": "always"}, {"kind": "always"},
            {"kind": "always"}, {"kind": "always"}, {"kind": "always"},
            {"kind": "always"}, {"kind": "always"}, {"kind": "always"}
        ]});
        assert!(validate_predicate("n", &too_many, 0).is_err());
    }

}
