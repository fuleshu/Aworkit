//! Tauri host for the unprivileged Aworkit presentation client.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::{path::PathBuf, sync::Arc};

use aworkit_desktop::documents_extras::{DocumentsExtrasReport, DocumentsExtrasRoot};
use aworkit_desktop::management::{
    ManagementRepairCommandInput, ManagementRepairProjectionDto, ManagementRepairReceipt,
};
use aworkit_desktop::presentation::{
    NativeAppearanceV1, NativePresentationCapabilitiesV1, NativeWindowActionV1,
};
use aworkit_desktop::runtime::{
    ComfyUiAutocreateRequestV2, ComfyUiAutocreateResultV2, ComfyUiInspectRequestV2,
    ComfyUiInspectResultV2, ComfyUiProbeRequestV2, ComfyUiProbeResultV2, ComfyUiStartRequestV2,
    ComfyUiStartResultV2, CommittedChatEventPort, CoreEventEnvelope, CredentialDeleteInputV2,
    CredentialStoreInputV2, DesktopRuntime, ExtensionConfigurationV2, ExtensionRegisterInputV2,
    ExternalAgentProbeRequestV2, ExternalAgentProbeResultV2, McpProbeRequestV2, McpProbeResultV2,
    McpServerRuntimeStatusV2, ModelDiscoveryRequestV2, ModelDiscoveryResultV2, PathActionOutcomeV1, PathActionRequestV1,
    ProjectProbeRequestV2, ProjectProbeResultV2, ProviderProbeRequestV2, ProviderProbeResultV2,
    ProviderTestInput, ProviderTestResult, SettingsCommitInput, SettingsSnapshot,
    SettingsV2CommitInput, SettingsV2Snapshot, TelegramBotHealth, TelegramVerifyInput,
    ToolProbeRequestV2, ToolProbeResultV2, UiCommandInput, UiCommandReceipt,
    WorkflowCancellationController, WorkflowCommitInput, WorkflowCreateInput,
    WorkflowCreateReceipt, WorkflowDuplicateInput, WorkflowLibrarySnapshot, WorkflowRenameInput,
    WorkflowSaveAsInput, WorkflowSnapshot, WorkflowTargetInput,
};
use tauri::{Emitter, Manager};

mod desktop_bootstrap;
mod desktop_drop;
mod desktop_layout;
mod desktop_snapshot;
mod desktop_subagent_view;

type SharedRuntime = Arc<desktop_bootstrap::RuntimeHost>;

/// Runs every potentially contended runtime access away from Tauri's IPC/UI
/// dispatcher. Chat execution uses separate workers, so these coordinator
/// accesses never wait for a model or tool invocation to finish.
async fn runtime_worker<T, F>(
    runtime: SharedRuntime,
    operation: &'static str,
    access: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(&mut DesktopRuntime) -> Result<T, String> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(move || {
        let mut runtime = runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?;
        access(&mut runtime)
    })
    .await
    .map_err(|error| format!("{operation} worker failed: {error}"))?
}

struct TauriCommittedChatEvents {
    app: tauri::AppHandle,
}

impl CommittedChatEventPort for TauriCommittedChatEvents {
    fn publish(&self, event: CoreEventEnvelope) -> Result<(), String> {
        self.app
            .emit("aworkit:chat-event", event)
            .map_err(|error| format!("cannot publish committed Chat event: {error}"))
    }
}

#[tauri::command]
fn native_presentation_capabilities() -> NativePresentationCapabilitiesV1 {
    aworkit_desktop::presentation::capabilities()
}

#[tauri::command]
fn native_system_text_scale(
    scale: tauri::State<'_, aworkit_desktop::system_text_scale::SystemTextScale>,
) -> f64 {
    scale.current()
}

#[tauri::command]
fn native_set_menu_font(
    window: tauri::WebviewWindow,
    font_size: f64,
    dark: bool,
) -> Result<(), String> {
    aworkit_desktop::menu_typography::project(&window, font_size, dark)
}

#[cfg(all(debug_assertions, target_os = "windows"))]
#[tauri::command]
async fn native_menu_font_metrics(
    window: tauri::WebviewWindow,
) -> Result<serde_json::Value, String> {
    tauri::async_runtime::spawn_blocking(move || aworkit_desktop::menu_typography::metrics(&window))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
fn native_set_appearance(
    window: tauri::WebviewWindow,
    appearance: NativeAppearanceV1,
) -> Result<(), String> {
    aworkit_desktop::presentation::apply_appearance(&window, appearance)
}

#[tauri::command]
fn native_window_action(
    window: tauri::WebviewWindow,
    action: NativeWindowActionV1,
) -> Result<(), String> {
    aworkit_desktop::presentation::apply_window_action(&window, action)
}

#[tauri::command]
fn native_notify(app: tauri::AppHandle, title: String, body: String) -> Result<(), String> {
    aworkit_desktop::presentation::show_notification(&app, title, body)
}

#[tauri::command]
async fn native_confirm(
    app: tauri::AppHandle,
    title: String,
    body: String,
) -> Result<bool, String> {
    aworkit_desktop::presentation::confirm_message(&app, title, body)
}

#[tauri::command]
async fn native_message(app: tauri::AppHandle, title: String, body: String) -> Result<(), String> {
    aworkit_desktop::presentation::show_message(&app, title, body)
}

#[tauri::command]
async fn native_pick_file(
    app: tauri::AppHandle,
    extensions: Option<Vec<String>>,
) -> Option<tauri_plugin_dialog::FilePath> {
    let extensions = extensions.unwrap_or_default();
    if extensions.len() > aworkit_desktop::presentation::MAXIMUM_PICK_EXTENSIONS {
        return None;
    }
    aworkit_desktop::presentation::pick_file(&app, &extensions)
}

#[tauri::command]
async fn native_pick_folder(app: tauri::AppHandle) -> Option<tauri_plugin_dialog::FilePath> {
    aworkit_desktop::presentation::pick_folder(&app)
}

/// The Workflow designer's own file chooser: one workflow document to open.
#[tauri::command]
async fn native_workflow_open_path(app: tauri::AppHandle) -> Result<Option<String>, String> {
    aworkit_desktop::workflow_files::pick_open_path(&app)
}

/// The Workflow designer's save chooser. `suggestedName` only seeds the dialog.
#[tauri::command]
async fn native_workflow_save_path(
    app: tauri::AppHandle,
    suggested_name: Option<String>,
) -> Result<Option<String>, String> {
    aworkit_desktop::workflow_files::pick_save_path(&app, suggested_name.as_deref())
}

#[tauri::command]
async fn native_workflow_read_file(path: String) -> Result<String, String> {
    aworkit_desktop::workflow_files::read_document(&path)
}

/// Refuses an existing file unless the caller passes the `overwrite` it only
/// sets after the user confirmed replacing it.
#[tauri::command]
async fn native_workflow_write_file(
    path: String,
    contents: String,
    overwrite: bool,
) -> Result<aworkit_desktop::workflow_files::WorkflowFileWriteOutcomeV1, String> {
    aworkit_desktop::workflow_files::write_document(&path, &contents, overwrite)
}

/// Resolve the visible Chat's model capacity without changing its frozen context.
#[tauri::command]
async fn desktop_context_model(
    runtime: tauri::State<'_, SharedRuntime>,
    chat_id: String,
    workflow_id: Option<String>,
) -> Result<Option<aworkit_desktop::runtime::ContextModelDto>, String> {
    runtime_worker(
        Arc::clone(runtime.inner()),
        "context model",
        move |runtime| runtime.context_model(&chat_id, workflow_id.as_deref()),
    )
    .await
}

#[tauri::command]
async fn approval_project_grants(
    runtime: tauri::State<'_, SharedRuntime>,
) -> Result<Vec<aworkit_desktop::runtime::ProjectApprovalGrant>, String> {
    runtime_worker(
        Arc::clone(runtime.inner()),
        "project approvals",
        |runtime| runtime.project_approval_grants(),
    )
    .await
}

#[tauri::command]
async fn approval_filesystem_grants(
    runtime: tauri::State<'_, SharedRuntime>,
) -> Result<Vec<aworkit_desktop::runtime::FilesystemGrant>, String> {
    runtime_worker(
        Arc::clone(runtime.inner()),
        "filesystem permissions",
        |runtime| runtime.filesystem_approval_grants(),
    )
    .await
}

#[tauri::command]
async fn approval_revoke_filesystem_grant(
    runtime: tauri::State<'_, SharedRuntime>,
    id: String,
) -> Result<(), String> {
    runtime_worker(
        Arc::clone(runtime.inner()),
        "revoke filesystem permission",
        move |runtime| runtime.revoke_filesystem_approval(&id),
    )
    .await
}

#[tauri::command]
async fn approval_revoke_project_grant(
    runtime: tauri::State<'_, SharedRuntime>,
    id: String,
) -> Result<(), String> {
    runtime_worker(
        Arc::clone(runtime.inner()),
        "revoke project approval",
        move |runtime| runtime.revoke_project_approval(&id),
    )
    .await
}

/// Thumbnail I/O must not wait for an active model request's runtime mutex.
#[tauri::command]
async fn chat_image_import(
    store: tauri::State<'_, aworkit_desktop::runtime::ChatImageStore>,
    name: String,
    data: String,
) -> Result<aworkit_capability_host::model_images::ImageAttachmentV1, String> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || store.import(name, data))
        .await
        .map_err(|e| e.to_string())?
}

/// The Chat composer's own image chooser.
///
/// It goes through the operating system's dialog like every other browse, so it
/// opens in the folder this session last chose (a webview file input cannot be
/// steered) and filters to the formats the image store accepts.
#[tauri::command]
async fn native_pick_images(
    app: tauri::AppHandle,
    store: tauri::State<'_, aworkit_desktop::runtime::ChatImageStore>,
) -> Result<Vec<aworkit_capability_host::model_images::ImageAttachmentV1>, String> {
    let store = store.inner().clone();
    let extensions = ["png", "jpg", "jpeg", "webp"].map(str::to_owned).to_vec();
    tauri::async_runtime::spawn_blocking(move || {
        let paths = aworkit_desktop::presentation::pick_images(&app, &extensions)?;
        let mut attachments = Vec::with_capacity(paths.len());
        for path in paths {
            let path = path.into_path().map_err(|error| error.to_string())?;
            attachments.push(store.import_path(&path)?);
        }
        Ok(attachments)
    })
    .await
    .map_err(|error| format!("image picker worker failed: {error}"))?
}

#[tauri::command]
async fn chat_image_preview(
    store: tauri::State<'_, aworkit_desktop::runtime::ChatImageStore>,
    image: aworkit_capability_host::model_images::ImageAttachmentV1,
) -> Result<String, String> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || store.preview(&image))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn chat_image_thumbnail(
    store: tauri::State<'_, aworkit_desktop::runtime::ChatImageStore>,
    image: aworkit_capability_host::model_images::ImageAttachmentV1,
) -> Result<String, String> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || store.thumbnail(&image))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn desktop_command(
    runtime: tauri::State<'_, SharedRuntime>,
    cancellation: tauri::State<'_, WorkflowCancellationController>,
    command: UiCommandInput,
) -> Result<UiCommandReceipt, String> {
    // Resident stops take effect inside the command itself: the handler knows
    // the durable Resident state, so it signals only a pass that is running and
    // resolves any marker no pass claimed. Only the ordinary Chat cancel needs
    // an out-of-band signal before the command waits behind the pass.
    let stop_command_id = match command.action.as_str() {
        "cancel" => {
            let target = command
                .target_id
                .as_deref()
                .ok_or_else(|| "Stop requires the exact active Chat target".to_owned())?;
            cancellation.request_stop(target, &command.command_id)?;
            Some(command.command_id.clone())
        }
        "resident_stop_all" => {
            // Signal every Resident pass that is live — the durable row is
            // running, or the Chat command registry holds an active command for
            // a manual pass — through the same controller the ordinary Stop path
            // uses, before the command takes the runtime lock. Idle Residents
            // with no active command are only paused by the command, so no early
            // marker is created for them. The command then resolves any marker
            // whose pass settled in the meantime.
            let host = Arc::clone(runtime.inner());
            let live = tauri::async_runtime::spawn_blocking(move || {
                host.lock()?.stop_all_resident_chat_ids()
            })
            .await
            .map_err(|error| format!("resident stop-all worker failed: {error}"))??;
            for chat_id in live {
                cancellation.request_stop(&chat_id, &command.command_id)?;
            }
            None
        }
        _ => None,
    };
    let cancellation = cancellation.inner().clone();
    let runtime = Arc::clone(runtime.inner());
    let result = tauri::async_runtime::spawn_blocking(move || {
        aworkit_desktop::runtime::dispatch_chat_command(runtime.shared()?, command)
    })
    .await
    .map_err(|error| format!("desktop command worker failed: {error}"))
    .and_then(|result| result);
    if let Some(command_id) = stop_command_id {
        cancellation.discard_request(&command_id);
    }
    result
}

#[tauri::command]
async fn settings_snapshot(
    runtime: tauri::State<'_, SharedRuntime>,
) -> Result<SettingsSnapshot, String> {
    runtime_worker(
        Arc::clone(runtime.inner()),
        "settings snapshot",
        |runtime| Ok(runtime.settings_snapshot()),
    )
    .await
}

#[tauri::command]
async fn settings_commit(
    runtime: tauri::State<'_, SharedRuntime>,
    command: SettingsCommitInput,
) -> Result<UiCommandReceipt, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .settings_commit(command)
    })
    .await
    .map_err(|error| format!("settings command worker failed: {error}"))?
}

#[tauri::command]
async fn settings_test_provider(
    runtime: tauri::State<'_, SharedRuntime>,
    request: ProviderTestInput,
) -> Result<ProviderTestResult, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        Ok(runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .settings_test_provider(request))
    })
    .await
    .map_err(|error| format!("provider test worker failed: {error}"))?
}

#[tauri::command]
async fn settings_v2_snapshot(
    runtime: tauri::State<'_, SharedRuntime>,
) -> Result<SettingsV2Snapshot, String> {
    runtime_worker(
        Arc::clone(runtime.inner()),
        "settings-v2 snapshot",
        |runtime| Ok(runtime.settings_v2_snapshot()),
    )
    .await
}

#[tauri::command]
async fn settings_v2_commit(
    runtime: tauri::State<'_, SharedRuntime>,
    command: SettingsV2CommitInput,
) -> Result<UiCommandReceipt, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .settings_v2_commit(command)
    })
    .await
    .map_err(|error| format!("settings v2 command worker failed: {error}"))?
}

#[tauri::command]
async fn settings_v2_store_credential(
    runtime: tauri::State<'_, SharedRuntime>,
    command: CredentialStoreInputV2,
) -> Result<UiCommandReceipt, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .settings_v2_store_credential(command)
    })
    .await
    .map_err(|error| format!("credential-store worker failed: {error}"))?
}

#[tauri::command]
async fn settings_v2_delete_credential(
    runtime: tauri::State<'_, SharedRuntime>,
    command: CredentialDeleteInputV2,
) -> Result<UiCommandReceipt, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .settings_v2_delete_credential(command)
    })
    .await
    .map_err(|error| format!("credential-delete worker failed: {error}"))?
}

#[tauri::command]
async fn telegram_verify_bot(
    runtime: tauri::State<'_, SharedRuntime>,
    request: TelegramVerifyInput,
) -> Result<TelegramBotHealth, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        let mut core = runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?;
        aworkit_desktop::runtime::telegram::verify(&mut core, request)
    })
    .await
    .map_err(|error| format!("telegram verify worker failed: {error}"))?
}

#[tauri::command]
async fn telegram_send_test(
    runtime: tauri::State<'_, SharedRuntime>,
) -> Result<TelegramBotHealth, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        let mut core = runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?;
        aworkit_desktop::runtime::telegram::send_test_message(&mut core)
    })
    .await
    .map_err(|error| format!("telegram test worker failed: {error}"))?
}

#[tauri::command]
async fn telegram_start_pairing(
    runtime: tauri::State<'_, SharedRuntime>,
    request: aworkit_desktop::runtime::TelegramPairingRequest,
) -> Result<aworkit_desktop::runtime::TelegramPairingCode, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        let mut core = runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?;
        core.telegram_start_pairing(request)
    })
    .await
    .map_err(|error| format!("telegram pairing worker failed: {error}"))?
}

#[tauri::command]
async fn telegram_bot_status(
    runtime: tauri::State<'_, SharedRuntime>,
    bot_key: String,
) -> Result<aworkit_desktop::runtime::TelegramBotStatus, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        let core = runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?;
        core.telegram_bot_status(&bot_key)
    })
    .await
    .map_err(|error| format!("telegram status worker failed: {error}"))?
}

#[tauri::command]
async fn settings_v2_test_provider(
    runtime: tauri::State<'_, SharedRuntime>,
    request: ProviderProbeRequestV2,
) -> Result<ProviderProbeResultV2, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .settings_v2_test_provider(request)
    })
    .await
    .map_err(|error| format!("provider-probe worker failed: {error}"))?
}

#[tauri::command]
async fn settings_v2_discover_models(
    runtime: tauri::State<'_, SharedRuntime>,
    request: ModelDiscoveryRequestV2,
) -> Result<ModelDiscoveryResultV2, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .settings_v2_discover_models(request)
    })
    .await
    .map_err(|error| format!("model-discovery worker failed: {error}"))?
}

#[tauri::command]
async fn settings_v2_comfyui_probe(
    runtime: tauri::State<'_, SharedRuntime>,
    request: ComfyUiProbeRequestV2,
) -> Result<ComfyUiProbeResultV2, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        let mut runtime = runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?;
        Ok(runtime.settings_v2_comfyui_probe(request))
    })
    .await
    .map_err(|error| format!("ComfyUI-probe worker failed: {error}"))?
}

#[tauri::command]
async fn settings_v2_comfyui_start(
    runtime: tauri::State<'_, SharedRuntime>,
    request: ComfyUiStartRequestV2,
) -> Result<ComfyUiStartResultV2, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        let mut runtime = runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?;
        Ok(runtime.settings_v2_comfyui_start(request))
    })
    .await
    .map_err(|error| format!("ComfyUI-start worker failed: {error}"))?
}

#[tauri::command]
async fn settings_v2_comfyui_inspect(
    runtime: tauri::State<'_, SharedRuntime>,
    request: ComfyUiInspectRequestV2,
) -> Result<ComfyUiInspectResultV2, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        let mut runtime = runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?;
        Ok(runtime.settings_v2_comfyui_inspect(request))
    })
    .await
    .map_err(|error| format!("ComfyUI-inspect worker failed: {error}"))?
}

#[tauri::command]
async fn settings_v2_comfyui_autocreate(
    runtime: tauri::State<'_, SharedRuntime>,
    request: ComfyUiAutocreateRequestV2,
) -> Result<ComfyUiAutocreateResultV2, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .settings_v2_comfyui_autocreate(request)
    })
    .await
    .map_err(|error| format!("ComfyUI-authoring worker failed: {error}"))?
}

#[tauri::command]
async fn settings_v2_probe_mcp(
    runtime: tauri::State<'_, SharedRuntime>,
    request: McpProbeRequestV2,
) -> Result<McpProbeResultV2, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .settings_v2_probe_mcp(request)
    })
    .await
    .map_err(|error| format!("MCP-probe worker failed: {error}"))?
}

/// Live task state of every configured MCP server.
#[tauri::command]
async fn settings_v2_mcp_status(
    runtime: tauri::State<'_, SharedRuntime>,
) -> Result<Vec<McpServerRuntimeStatusV2>, String> {
    runtime_worker(
        Arc::clone(runtime.inner()),
        "MCP status",
        |runtime| Ok(runtime.mcp_runtime_statuses()),
    )
    .await
}

/// Restarts one MCP server from current Settings.
#[tauri::command]
async fn settings_v2_mcp_restart(
    runtime: tauri::State<'_, SharedRuntime>,
    server_id: String,
) -> Result<Vec<McpServerRuntimeStatusV2>, String> {
    runtime_worker(
        Arc::clone(runtime.inner()),
        "MCP restart",
        move |runtime| {
            runtime.mcp_server_restart(&server_id)?;
            Ok(runtime.mcp_runtime_statuses())
        },
    )
    .await
}

/// Ends one MCP server task.
#[tauri::command]
async fn settings_v2_mcp_stop(
    runtime: tauri::State<'_, SharedRuntime>,
    server_id: String,
) -> Result<Vec<McpServerRuntimeStatusV2>, String> {
    runtime_worker(
        Arc::clone(runtime.inner()),
        "MCP stop",
        move |runtime| {
            runtime.mcp_server_stop(&server_id)?;
            Ok(runtime.mcp_runtime_statuses())
        },
    )
    .await
}

/// Reloads the active Chat's MCP tools from current Settings and workflow.
#[tauri::command]
async fn chat_reload_tools(
    runtime: tauri::State<'_, SharedRuntime>,
    chat_id: String,
) -> Result<String, String> {
    runtime_worker(
        Arc::clone(runtime.inner()),
        "Chat tool reload",
        move |runtime| runtime.reload_chat_tools(&chat_id),
    )
    .await
}

/// Acts on one file path a conversation showed, after an explicit user choice.
#[tauri::command]
async fn chat_path_action(
    runtime: tauri::State<'_, SharedRuntime>,
    request: PathActionRequestV1,
) -> Result<PathActionOutcomeV1, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .path_action(request)
    })
    .await
    .map_err(|error| format!("path-action worker failed: {error}"))?
}

#[tauri::command]
async fn settings_v2_probe_external_agent(
    runtime: tauri::State<'_, SharedRuntime>,
    request: ExternalAgentProbeRequestV2,
) -> Result<ExternalAgentProbeResultV2, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .settings_v2_probe_external_agent(request)
    })
    .await
    .map_err(|error| format!("external-agent-probe worker failed: {error}"))?
}

#[tauri::command]
async fn settings_v2_probe_project(
    runtime: tauri::State<'_, SharedRuntime>,
    request: ProjectProbeRequestV2,
) -> Result<ProjectProbeResultV2, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        Ok(runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .settings_v2_probe_project(request))
    })
    .await
    .map_err(|error| format!("project-probe worker failed: {error}"))?
}

#[tauri::command]
async fn settings_v2_probe_tool(
    runtime: tauri::State<'_, SharedRuntime>,
    request: ToolProbeRequestV2,
) -> Result<ToolProbeResultV2, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        Ok(runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .settings_v2_probe_tool(request))
    })
    .await
    .map_err(|error| format!("tool-probe worker failed: {error}"))?
}

#[tauri::command]
async fn settings_v2_inspect_extension(
    runtime: tauri::State<'_, SharedRuntime>,
    path: String,
) -> Result<ExtensionConfigurationV2, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .settings_v2_inspect_extension(&PathBuf::from(path))
    })
    .await
    .map_err(|error| format!("extension-inspection worker failed: {error}"))?
}

#[tauri::command]
async fn settings_v2_register_extension(
    runtime: tauri::State<'_, SharedRuntime>,
    command: ExtensionRegisterInputV2,
) -> Result<UiCommandReceipt, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .settings_v2_register_extension(command)
    })
    .await
    .map_err(|error| format!("extension-registration worker failed: {error}"))?
}

/// Copies one user-chosen plugin package folder into the plugin folder.
#[tauri::command]
async fn settings_v2_install_tool_plugin(
    runtime: tauri::State<'_, SharedRuntime>,
    path: String,
) -> Result<SettingsV2Snapshot, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .settings_v2_install_tool_plugin(&PathBuf::from(path))
    })
    .await
    .map_err(|error| format!("tool-plugin install worker failed: {error}"))?
}

/// Removes one sourced plugin package and its saved server.
#[tauri::command]
async fn settings_v2_remove_tool_plugin(
    runtime: tauri::State<'_, SharedRuntime>,
    plugin_id: String,
) -> Result<SettingsV2Snapshot, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .settings_v2_remove_tool_plugin(&plugin_id)
    })
    .await
    .map_err(|error| format!("tool-plugin removal worker failed: {error}"))?
}

/// Reveals the plugin folder in the platform file manager.
#[tauri::command]
async fn settings_v2_open_tool_plugin_folder(
    runtime: tauri::State<'_, SharedRuntime>,
) -> Result<(), String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .open_tool_plugin_folder()
    })
    .await
    .map_err(|error| format!("tool-plugin folder worker failed: {error}"))?
}

#[tauri::command]
async fn documents_extras_status(
    app: tauri::AppHandle,
    root: tauri::State<'_, DocumentsExtrasRoot>,
) -> Result<DocumentsExtrasReport, String> {
    let app_data_root = root.0.clone();
    tauri::async_runtime::spawn_blocking(move || {
        aworkit_desktop::documents_extras::status(&app, &app_data_root)
    })
    .await
    .map_err(|error| format!("documents-extras worker failed: {error}"))?
}

/// Turns writing the example workflows and plugin into the documents folder on
/// or off. Turning it on writes the folder immediately.
#[tauri::command]
async fn documents_extras_set_enabled(
    app: tauri::AppHandle,
    root: tauri::State<'_, DocumentsExtrasRoot>,
    enabled: bool,
) -> Result<DocumentsExtrasReport, String> {
    let app_data_root = root.0.clone();
    tauri::async_runtime::spawn_blocking(move || {
        aworkit_desktop::documents_extras::set_enabled(&app, &app_data_root, enabled)
    })
    .await
    .map_err(|error| format!("documents-extras worker failed: {error}"))?
}

/// Writes any missing example files and the FFmpeg plugin, and turns writing on.
#[tauri::command]
async fn documents_extras_write_now(
    app: tauri::AppHandle,
    root: tauri::State<'_, DocumentsExtrasRoot>,
) -> Result<DocumentsExtrasReport, String> {
    let app_data_root = root.0.clone();
    tauri::async_runtime::spawn_blocking(move || {
        aworkit_desktop::documents_extras::write_now(&app, &app_data_root)
    })
    .await
    .map_err(|error| format!("documents-extras worker failed: {error}"))?
}

/// Reveals the Aworkit folder in the platform file manager.
#[tauri::command]
async fn documents_extras_open_folder(
    app: tauri::AppHandle,
    root: tauri::State<'_, DocumentsExtrasRoot>,
) -> Result<(), String> {
    let app_data_root = root.0.clone();
    tauri::async_runtime::spawn_blocking(move || {
        aworkit_desktop::documents_extras::open_folder(&app, &app_data_root)
    })
    .await
    .map_err(|error| format!("documents-extras worker failed: {error}"))?
}

#[tauri::command]
async fn workflow_snapshot(
    runtime: tauri::State<'_, SharedRuntime>,
    workflow_id: Option<String>,
) -> Result<WorkflowSnapshot, String> {
    runtime_worker(
        Arc::clone(runtime.inner()),
        "workflow snapshot",
        move |runtime| {
            Ok(match workflow_id {
                Some(workflow_id) => runtime.workflow_snapshot_for(workflow_id),
                None => runtime.workflow_snapshot(),
            })
        },
    )
    .await
}

#[tauri::command]
async fn workflow_library(
    runtime: tauri::State<'_, SharedRuntime>,
) -> Result<WorkflowLibrarySnapshot, String> {
    runtime_worker(
        Arc::clone(runtime.inner()),
        "workflow library snapshot",
        |runtime| Ok(runtime.workflow_library()),
    )
    .await
}

#[tauri::command]
async fn workflow_commit(
    runtime: tauri::State<'_, SharedRuntime>,
    command: WorkflowCommitInput,
) -> Result<UiCommandReceipt, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .workflow_commit(command)
    })
    .await
    .map_err(|error| format!("workflow command worker failed: {error}"))?
}

#[tauri::command]
async fn workflow_create(
    runtime: tauri::State<'_, SharedRuntime>,
    command: WorkflowCreateInput,
) -> Result<WorkflowCreateReceipt, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .workflow_create(command)
    })
    .await
    .map_err(|error| format!("workflow create worker failed: {error}"))?
}

#[tauri::command]
async fn workflow_save_as(
    runtime: tauri::State<'_, SharedRuntime>,
    command: WorkflowSaveAsInput,
) -> Result<WorkflowCreateReceipt, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .workflow_save_as(command)
    })
    .await
    .map_err(|error| format!("workflow save as worker failed: {error}"))?
}

#[tauri::command]
async fn workflow_duplicate(
    runtime: tauri::State<'_, SharedRuntime>,
    command: WorkflowDuplicateInput,
) -> Result<WorkflowCreateReceipt, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .workflow_duplicate(command)
    })
    .await
    .map_err(|error| format!("workflow duplicate worker failed: {error}"))?
}

#[tauri::command]
async fn workflow_delete(
    runtime: tauri::State<'_, SharedRuntime>,
    command: WorkflowTargetInput,
) -> Result<UiCommandReceipt, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .workflow_delete(command)
    })
    .await
    .map_err(|error| format!("workflow delete worker failed: {error}"))?
}

#[tauri::command]
async fn workflow_rename(
    runtime: tauri::State<'_, SharedRuntime>,
    command: WorkflowRenameInput,
) -> Result<UiCommandReceipt, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .workflow_rename(command)
    })
    .await
    .map_err(|error| format!("workflow rename worker failed: {error}"))?
}

#[tauri::command]
async fn workflow_set_default(
    runtime: tauri::State<'_, SharedRuntime>,
    command: WorkflowTargetInput,
) -> Result<UiCommandReceipt, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        runtime
            .lock()
            .map_err(|_| "desktop runtime lock is unavailable".to_owned())?
            .workflow_set_default(command)
    })
    .await
    .map_err(|error| format!("workflow default worker failed: {error}"))?
}

/// What the local history store holds, so Settings can state the retention
/// policy and its current cost instead of leaving the store invisible.
#[tauri::command]
async fn desktop_history_store_status(
    runtime: tauri::State<'_, SharedRuntime>,
) -> Result<aworkit_desktop::runtime::HistoryStoreStatusV1, String> {
    let runtime = Arc::clone(runtime.inner());
    tauri::async_runtime::spawn_blocking(move || {
        let reader = runtime.lock()?.history_store_reader();
        reader.measure()
    })
    .await
    .map_err(|error| format!("history store status worker failed: {error}"))?
}

/// The explicit reclaim: release superseded snapshots, remove already-deleted
/// Chats' events, and rewrite the file so the freed pages return to the OS.
///
/// It reports what it is doing the whole way, because a pass over a large store
/// is minutes of work and never runs on its own.
#[tauri::command]
async fn desktop_history_reclaim(
    app: tauri::AppHandle,
    runtime: tauri::State<'_, SharedRuntime>,
) -> Result<aworkit_desktop::runtime::ReclaimOutcomeV1, String> {
    runtime_worker(
        Arc::clone(runtime.inner()),
        "history reclaim",
        move |runtime| {
            let mut progress = |phase: &str, done: u64, total: u64| {
                let _ = app.emit(
                    "aworkit:history-reclaim",
                    aworkit_desktop::runtime::ReclaimProgressV1 {
                        phase: phase.to_owned(),
                        done,
                        total,
                    },
                );
            };
            runtime.reclaim_history_space(&mut progress)
        },
    )
    .await
}

#[tauri::command]
async fn management_repair_snapshot(
    runtime: tauri::State<'_, SharedRuntime>,
    after_sequence: u64,
) -> Result<ManagementRepairProjectionDto, String> {
    runtime_worker(
        Arc::clone(runtime.inner()),
        "management snapshot",
        move |runtime| runtime.management_repair_snapshot(after_sequence),
    )
    .await
}

#[tauri::command]
async fn management_repair_command(
    runtime: tauri::State<'_, SharedRuntime>,
    command: ManagementRepairCommandInput,
    expected_version: u64,
) -> Result<ManagementRepairReceipt, String> {
    runtime_worker(
        Arc::clone(runtime.inner()),
        "management command",
        move |runtime| runtime.management_repair_command(command, expected_version),
    )
    .await
}

#[cfg(target_os = "linux")]
fn prepare_graphical_backend() {
    if std::env::var("GDK_BACKEND")
        .is_ok_and(|backend| backend.split(',').any(|name| name == "broadway"))
    {
        use gtk::prelude::*;

        gtk::init().expect("the Broadway QA display must initialize GTK");
        if let Some(settings) = gtk::Settings::default()
            && settings.gtk_xft_dpi() <= 0
        {
            // Broadway has no physical monitor and reports an invalid DPI. A
            // deterministic 96 DPI keeps WebKit's viewport finite for native
            // headless rendering without affecting X11 or Wayland launches.
            settings.set_gtk_xft_dpi(96 * 1024);
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn prepare_graphical_backend() {}

fn main() {
    if let Some(result) = aworkit_desktop::live_qa::run_from_arguments(std::env::args().skip(1)) {
        if let Err(error) = result {
            eprintln!("Aworkit live-model QA failed: {error}");
            std::process::exit(1);
        }
        return;
    }
    prepare_graphical_backend();
    #[cfg(debug_assertions)]
    let qa_report = std::env::args()
        .skip_while(|arg| arg != "--web-extraction-qa")
        .nth(1)
        .map(PathBuf::from);
    let mut context = tauri::generate_context!();
    // Keep an isolated screenshot QA window unobscured without changing normal
    // app focus or adding renderer permission to control other windows.
    #[cfg(debug_assertions)]
    if std::env::var_os("AWORKIT_QA_PROFILE").is_some()
        && std::env::var("AWORKIT_QA_TOPMOST").as_deref() == Ok("1")
    {
        for window in &mut context.config_mut().app.windows {
            window.always_on_top = true;
        }
    }
    #[cfg(debug_assertions)]
    if qa_report.is_some() || std::env::var("AWORKIT_QA_HIDE_WINDOW").as_deref() == Ok("1") {
        for window in &mut context.config_mut().app.windows {
            window.visible = false;
        }
    }
    tauri::Builder::default()
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .setup(move |app| {
            #[cfg(debug_assertions)]
            if let Some(report) = qa_report {
                aworkit_desktop::web_renderer::qa::start(app.handle().clone(), report);
                return Ok(());
            }
            // Every startup step names itself: a failure here aborts the whole
            // application, so the report must say which part refused to start.
            aworkit_desktop::presentation::install_application_menu(app.handle())
                .map_err(|error| std::io::Error::other(format!("application menu: {error}")))?;
            if let Some(window) = app.get_webview_window("main") {
                aworkit_desktop::menu_typography::install(&window)
                    .map_err(|error| std::io::Error::other(format!("menu typography: {error}")))?;
            }
            app.manage(aworkit_desktop::system_text_scale::SystemTextScale::observe(app.handle()));
            let app_data_root = app
                .path()
                .app_data_dir()
                .map_err(|error| std::io::Error::other(format!("app data directory: {error}")))?;
            // Debug-only profile isolation for native WebView regression QA.
            #[cfg(debug_assertions)]
            let app_data_root = std::env::var_os("AWORKIT_QA_PROFILE")
                .map(PathBuf::from)
                .unwrap_or(app_data_root);
            // Bundled standard skills ship as application resources; a packaged
            // build reads them there, a development build falls back to the
            // source tree. Registration happens before any Chat can freeze.
            if let Ok(resources) = app.path().resource_dir() {
                aworkit_desktop::runtime::register_bundled_skills_root(resources);
            }
            // The bundled example workflows and reference plugin are copied
            // into the user's documents folder on first run. The app data root
            // resolved above is managed so the Settings commands and a debug QA
            // profile all read the same preference.
            app.manage(aworkit_desktop::documents_extras::DocumentsExtrasRoot(
                app_data_root.clone(),
            ));
            // A panic leaves a bounded diagnostic trail that survives the
            // restart, so an abrupt exit is explainable instead of silent.
            aworkit_desktop::runtime::crash_report::install(
                app_data_root.join("crash-report.json"),
            );
            aworkit_desktop::documents_extras::start(app.handle().clone(), app_data_root.clone());
            desktop_bootstrap::start(app.handle(), app_data_root);
            Ok(())
        })
        .invoke_handler(|invoke| {
            // Remote extraction pages must never invoke application commands, even
            // if future capability configuration accidentally includes their labels.
            if invoke.message.webview().label() != "main" {
                invoke
                    .resolver
                    .reject("Application commands are unavailable to extraction pages");
                return true;
            }
            let handler: fn(tauri::ipc::Invoke<tauri::Wry>) -> bool = tauri::generate_handler![
                chat_image_import,
                native_pick_images,
                chat_image_preview,
                chat_image_thumbnail,
                desktop_snapshot::desktop_snapshot,
                desktop_snapshot::desktop_chat_snapshot,
                desktop_snapshot::desktop_chat_events,
                desktop_snapshot::desktop_resident_snapshot,
                desktop_context_model,
                desktop_command,
                desktop_layout::desktop_layout,
                desktop_layout::desktop_layout_commit,
                desktop_subagent_view::desktop_subagent_view,
                desktop_subagent_view::desktop_subagent_view_commit,
                approval_project_grants,
                approval_filesystem_grants,
                approval_revoke_filesystem_grant,
                approval_revoke_project_grant,
                settings_snapshot,
                settings_commit,
                settings_test_provider,
                settings_v2_snapshot,
                settings_v2_commit,
                settings_v2_store_credential,
                settings_v2_delete_credential,
                settings_v2_test_provider,
                telegram_verify_bot,
                telegram_send_test,
                telegram_start_pairing,
                telegram_bot_status,
                settings_v2_discover_models,
                settings_v2_comfyui_probe,
                settings_v2_comfyui_start,
                settings_v2_comfyui_inspect,
                settings_v2_comfyui_autocreate,
                settings_v2_probe_mcp,
                settings_v2_mcp_status,
                settings_v2_mcp_restart,
                settings_v2_mcp_stop,
                chat_reload_tools,
                settings_v2_probe_external_agent,
                chat_path_action,
                settings_v2_probe_project,
                settings_v2_probe_tool,
                settings_v2_inspect_extension,
                settings_v2_register_extension,
                settings_v2_install_tool_plugin,
                settings_v2_remove_tool_plugin,
                settings_v2_open_tool_plugin_folder,
                documents_extras_status,
                documents_extras_set_enabled,
                documents_extras_write_now,
                documents_extras_open_folder,
                workflow_snapshot,
                workflow_library,
                workflow_commit,
                workflow_create,
                workflow_save_as,
                workflow_duplicate,
                workflow_delete,
                workflow_rename,
                workflow_set_default,
                management_repair_snapshot,
                management_repair_command,
                desktop_history_store_status,
                desktop_history_reclaim,
                native_presentation_capabilities,
                native_system_text_scale,
                native_set_menu_font,
                #[cfg(all(debug_assertions, target_os = "windows"))]
                native_menu_font_metrics,
                native_set_appearance,
                native_window_action,
                native_notify,
                native_confirm,
                native_message,
                native_pick_file,
                native_pick_folder,
                native_workflow_open_path,
                native_workflow_save_path,
                native_workflow_read_file,
                native_workflow_write_file
            ];
            handler(invoke)
        })
        .on_window_event(|window, event| {
            desktop_layout::on_window_event(window, event);
            desktop_drop::on_window_event(window, event);
        })
        .on_menu_event(aworkit_desktop::presentation::forward_menu_event)
        .plugin(tauri_plugin_opener::init())
        .run(context)
        .expect("error while running the Aworkit desktop shell");
}
