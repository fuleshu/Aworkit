use super::*;
use crate::runtime::{settings_v2::McpServerConfigurationV2, tool_registry::McpToolConfiguration};

fn fixture() -> (Value, SettingsConfigurationV2) {
    let workflow = json!({"nodes":[
        {"type":"agent","configuration":{"toolIds":["tool.todo","mcp:adashi","mcp://adashi/read"]}},
        {"type":"tool","configuration":{"toolId":"mcp://adashi/read"}}
    ]});
    let mut settings = SettingsConfigurationV2::default();
    settings.mcp_servers.push(McpServerConfigurationV2 {
        id: "adashi".into(),
        name: "Adashi".into(),
        enabled: true,
        auto_connect: false,
        plugin: None,
        transport: IntegrationTransportV2::Stdio {
            command: "unavailable-mcp".into(),
            args: vec![],
            cwd: None,
            env: vec![],

            environment: Default::default(),
        },
        tools: ["read", "write", "disabled"]
            .into_iter()
            .map(|name| McpToolConfiguration {
                annotations: None,
                name: name.into(),
                description: name.into(),
                input_schema: json!({"type":"object"}),
                enabled: name != "disabled",
                options: Default::default(),
            })
            .collect(),
    });
    (workflow, settings)
}

#[test]
fn server_selection_resolves_exact_enabled_functions_and_preserves_source() {
    let (workflow, settings) = fixture();
    let resolved = expand_server_selections(&workflow, &settings).unwrap();
    assert_eq!(
        resolved["nodes"][0]["configuration"]["toolIds"],
        json!(["tool.todo", "mcp://adashi/read", "mcp://adashi/write"])
    );
    assert_eq!(resolved["nodes"][1], workflow["nodes"][1]);
    assert_eq!(
        workflow["nodes"][0]["configuration"]["toolIds"][1],
        "mcp:adashi"
    );
    // Preview consumes the same expansion without starting the nonexistent server.
    let definitions = preview_mcp_definitions(&resolved, &settings).unwrap();
    assert_eq!(definitions.len(), 2);
}

/// The alias a model is asked to call leads with the server's configured display
/// name, and the discovery preview and the frozen snapshot agree on it, so the
/// name the model sees is the name dispatch resolves.
#[test]
fn frozen_mcp_aliases_are_readable_and_derived_from_the_configured_server_name() {
    let (_, settings) = fixture();
    // Freezing needs identified nodes; the shared fixture deliberately omits ids
    // because the selection tests only read node configuration.
    let workflow = json!({"nodes":[
        {"id":"agent.1","label":"Agent","type":"agent",
         "configuration":{"toolIds":["mcp://adashi/read"]}},
        {"id":"output.1","label":"Output","type":"output","configuration":{}}
    ]});
    let definitions = preview_mcp_definitions(&workflow, &settings).unwrap();
    assert_eq!(
        definitions["mcp://adashi/read"].definition.name,
        "adashi_read"
    );
    let frozen = freeze_graph_bindings(&workflow, &settings, &definitions, false).unwrap();
    let read = frozen
        .tools
        .iter()
        .find(|tool| tool.tool_id == "mcp://adashi/read")
        .expect("frozen read tool");
    assert_eq!(read.tool_snapshot.name, "adashi_read");
    assert_eq!(
        read.definition.as_ref().map(|d| d.name.as_str()),
        Some("adashi_read"),
        "the frozen definition must project the same alias"
    );
    // The alias never carries the opaque digest form or a repeated label.
    assert!(!read.tool_snapshot.name.starts_with("mcp__"));
    assert!(!read.tool_snapshot.name.contains("adashi_adashi"));
}

#[test]
fn later_catalog_changes_apply_only_to_new_resolutions() {
    let (workflow, mut settings) = fixture();
    let frozen = expand_server_selections(&workflow, &settings).unwrap();
    settings.mcp_servers[0].tools[2].enabled = true;
    let next = expand_server_selections(&workflow, &settings).unwrap();
    assert_eq!(
        frozen["nodes"][0]["configuration"]["toolIds"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        next["nodes"][0]["configuration"]["toolIds"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
}

#[test]
fn unavailable_selections_warn_and_preserve_other_tools() {
    let (workflow, mut settings) = fixture();
    for state in 0..4 {
        match state {
            0 => settings.mcp_servers[0].enabled = false,
            1 => {
                settings.mcp_servers[0].enabled = true;
                for tool in &mut settings.mcp_servers[0].tools {
                    tool.enabled = false;
                }
            }
            2 => settings.mcp_servers[0].tools.clear(),
            _ => settings.mcp_servers.clear(),
        }
        let resolved = expand_server_selections(&workflow, &settings).unwrap();
        assert_eq!(
            resolved["nodes"][0]["configuration"]["toolIds"],
            json!(["tool.todo"])
        );
        assert!(
            !resolved["capabilityWarnings"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(resolved["nodes"][1], workflow["nodes"][1]);
    }
}

#[test]
fn names_resolve_across_computers_and_exports_remove_source_ids() {
    let (workflow, mut linux) = fixture();
    linux.mcp_servers[0].id = "mcp.linux-guid".into();
    let mut original = workflow.clone();
    original["nodes"][0]["configuration"]["toolIds"] = json!([
        "tool.todo",
        "mcp:mcp.linux-guid",
        "mcp://mcp.linux-guid/read"
    ]);
    original["nodes"][1]["configuration"]["toolId"] = json!("mcp://mcp.linux-guid/read");
    original["extension"] = json!({"opaque":"mcp:mcp.linux-guid"});
    let portable = crate::runtime::workflow_capabilities::portable_document(&original, &linux);
    assert_eq!(
        portable["nodes"][0]["configuration"]["toolIds"],
        json!(["tool.todo", "mcp:Adashi", "mcp://Adashi/read"])
    );
    assert_eq!(portable["extension"], original["extension"]);
    let (_, mut windows) = fixture();
    windows.mcp_servers[0].id = "mcp.windows-guid".into();
    let resolved = expand_server_selections(&portable, &windows).unwrap();
    assert_eq!(
        resolved["nodes"][0]["configuration"]["toolIds"],
        json!([
            "tool.todo",
            "mcp://mcp.windows-guid/read",
            "mcp://mcp.windows-guid/write"
        ])
    );
    assert_eq!(
        resolved["nodes"][1]["configuration"]["toolId"],
        "mcp://mcp.windows-guid/read"
    );
    assert!(resolved.get("capabilityWarnings").is_none());
    for name in ["Adashi / α", "Adashi%20X", "Adashi (prod)!*'"] {
        windows.mcp_servers[0].name = name.into();
        let named = crate::runtime::workflow_capabilities::portable_document(&resolved, &windows);
        assert_eq!(
            expand_server_selections(&named, &windows).unwrap()["nodes"],
            resolved["nodes"]
        );
        let mut group = named.clone();
        group["nodes"][0]["configuration"]["toolIds"] = json!([format!("mcp:{name}")]);
        assert!(
            expand_server_selections(&group, &windows)
                .unwrap()
                .get("capabilityWarnings")
                .is_none()
        );
    }
}

#[test]
fn missing_tools_warn_without_substituting_other_servers() {
    let (mut workflow, settings) = fixture();
    workflow["nodes"][0]["configuration"]["toolIds"] = json!([
        "mcp://Adashi/read",
        "mcp://adashi.other/write",
        "mcp://Adashi/missing",
        "tool.todo"
    ]);
    let resolved = expand_server_selections(&workflow, &settings).unwrap();
    assert_eq!(
        resolved["nodes"][0]["configuration"]["toolIds"],
        json!(["mcp://adashi/read", "tool.todo"])
    );
    assert_eq!(resolved["capabilityWarnings"].as_array().unwrap().len(), 2);
}

#[test]
fn missing_builtin_and_live_mcp_definitions_do_not_abort_freeze() {
    let (_, settings) = fixture();
    let mut workflow = json!({"nodes":[{"id":"agent","type":"agent","configuration":{"instructions":"Continue the task.","toolIds":["tool.todo", "tool.uninstalled", "mcp://adashi/read"]}}]});
    let frozen = freeze_graph_bindings(&workflow, &settings, &BTreeMap::new(), false).unwrap();
    assert_eq!(frozen.tools.len(), 1);
    assert_eq!(frozen.warnings.len(), 2);
    for warning in frozen.warnings {
        crate::runtime::workflow_capabilities::warn(&mut workflow, warning);
    }
    crate::runtime::workflow_capabilities::retain_available(
        &mut workflow,
        &frozen
            .tools
            .iter()
            .map(|t| t.tool_id.clone())
            .collect::<Vec<_>>(),
    );
    assert_eq!(
        workflow["nodes"][0]["configuration"]["toolIds"],
        json!(["tool.todo"])
    );
    assert_eq!(
        workflow["nodes"][0]["configuration"]["instructions"],
        "Continue the task."
    );
}

#[test]
fn mcp_approval_choices_and_live_hints_are_frozen_with_the_tool_hash() {
    let (_, mut settings) = fixture();
    let workflow = json!({"nodes":[{"id":"agent","type":"agent",
        "configuration":{"toolIds":["mcp://adashi/read"]}}]});
    let mut definitions = preview_mcp_definitions(&workflow, &settings).unwrap();
    // Discovery, rather than the older saved catalog, supplies the runtime hints.
    definitions
        .get_mut("mcp://adashi/read")
        .unwrap()
        .annotations = Some(aworkit_capability_host::McpToolAnnotationsV1 {
        read_only_hint: Some(true),
        destructive_hint: Some(false),
    });
    let frozen = freeze_graph_bindings(&workflow, &settings, &definitions, false).unwrap();
    let original = frozen.tools[0].tool_snapshot.clone();
    assert_eq!(
        original.configuration["annotations"],
        json!({"readOnlyHint": true, "destructiveHint": false})
    );
    assert!(!original.options.auto_approve);
    settings.mcp_servers[0].tools[0].options.auto_approve = true;
    let next = freeze_graph_bindings(&workflow, &settings, &definitions, false).unwrap();
    assert!(next.tools[0].tool_snapshot.options.auto_approve);
    assert_ne!(next.tools[0].tool_hash, frozen.tools[0].tool_hash);
    assert!(!frozen.tools[0].tool_snapshot.options.auto_approve);
    let restored: BuiltInToolConfigurationV2 =
        serde_json::from_value(serde_json::to_value(&original).unwrap()).unwrap();
    assert_eq!(restored, original);
    definitions
        .get_mut("mcp://adashi/read")
        .unwrap()
        .annotations = None;
    let changed = freeze_graph_bindings(&workflow, &settings, &definitions, false).unwrap();
    assert_ne!(changed.tools[0].tool_hash, next.tools[0].tool_hash);
    assert!(
        changed.tools[0]
            .tool_snapshot
            .configuration
            .get("annotations")
            .is_none()
    );
}

#[test]
fn frozen_mcp_descriptions_are_not_invented_instructions_and_custom_options_survive() {
    let (_, mut settings) = fixture();
    let workflow = json!({"nodes":[{"id":"agent","type":"agent",
        "configuration":{"toolIds":["mcp://adashi/read","mcp://adashi/write"]}}]});
    settings.mcp_servers[0].tools[1].options.instructions = Some("Custom write guidance".into());
    let definitions = preview_mcp_definitions(&workflow, &settings).unwrap();
    let frozen = freeze_graph_bindings(&workflow, &settings, &definitions, false).unwrap();
    assert!(frozen.tools[0].tool_snapshot.options.instructions.is_none());
    assert_eq!(
        frozen.tools[0].definition.as_ref().unwrap(),
        &definitions["mcp://adashi/read"].definition
    );
    assert_eq!(
        frozen.tools[1].tool_snapshot.options,
        settings.mcp_servers[0].tools[1].options
    );
    let original_hash = frozen.tools[1].tool_hash.clone();
    settings.mcp_servers[0].tools[1].options.instructions = Some("Later setting".into());
    let next = freeze_graph_bindings(&workflow, &settings, &definitions, false).unwrap();
    assert_ne!(next.tools[1].tool_hash, original_hash);
    assert_eq!(
        frozen.tools[1]
            .tool_snapshot
            .options
            .instructions
            .as_deref(),
        Some("Custom write guidance")
    );
}
