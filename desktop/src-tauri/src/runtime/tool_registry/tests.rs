//! Registry and migration contracts, independent of installed third-party programs.
use super::*;
use serde_json::json;

#[test]
fn every_bundled_tool_is_available_by_default() {
    let defaults = native_defaults();
    assert_eq!(
        defaults.len(),
        native_plugin().tools.len(),
        "every bundled tool has a default entry"
    );
    assert!(
        defaults.iter().all(|tool| tool.enabled),
        "a new profile offers every bundled tool; the user disables what it should not offer"
    );
}

#[test]
fn bundled_manifest_drives_valid_settings_and_unique_model_definitions() {
    let defaults = native_defaults();
    // The frontend validates bindings from this manifest; keep native admission aligned.
    assert_eq!(
        native_plugin()
            .tools
            .iter()
            .map(|tool| tool.id.clone())
            .collect::<BTreeSet<_>>(),
        super::super::documents::builtin_tool_binding_ids()
    );
    let mut names = BTreeSet::new();
    for entry in &native_plugin().tools {
        assert!(names.insert(&entry.provider_name));
        assert!(!entry.provider_name.starts_with("aworkit_"));
        if entry.id.starts_with("tool.files.") {
            assert!(!entry.provider_name.contains("project"));
            assert!(!entry.requires_project);
        }
        let settings = defaults.iter().find(|tool| tool.id == entry.id).unwrap();
        let mut configuration = serde_json::to_value(&settings.configuration).unwrap();
        // First-input freeze resolves a delegation tool's configured product
        // target and stores it with the snapshot; this round-trip stands in for
        // that resolution so every manifest tool is frozen exactly once.
        if super::super::external_agent::delegation_tool_adapter(&entry.id).is_some() {
            configuration["resolvedTarget"] = json!({
                "backend": if entry.id == "tool.subagent_codex" { "codex" } else { "claude-code" },
                "executable": std::env::current_exe().unwrap().display().to_string(),
                "arguments": if entry.id == "tool.subagent_codex" {
                    json!(["app-server"])
                } else {
                    json!([])
                },
                "permissionMode": if entry.id == "tool.subagent_codex" { "never" } else { "dontAsk" },
            });
        }
        let frozen = super::super::tool_loop::freeze_file_tool_bindings(&[
            super::super::tool_loop::WorkflowToolBindingV1 {
                capability_id: entry.id.clone(),
                configuration,
                credential_bindings: vec![],
                definition: None,
                options: ToolOptions::default(),
            },
        ])
        .unwrap();
        assert_eq!(frozen[0].provider_name, entry.provider_name);
        assert_eq!(frozen[0].input_schema, entry.input_schema);
    }
    let mut malformed: Value = serde_json::from_str(BUNDLED).unwrap();
    malformed["tools"][1] = malformed["tools"][0].clone();
    assert!(NativeToolPlugin::parse(&malformed.to_string()).is_err());
    malformed = serde_json::from_str(BUNDLED).unwrap();
    malformed["tools"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|tool| tool["id"] == "tool.files.read")
        .unwrap()["fields"] = json!([]);
    assert!(NativeToolPlugin::parse(&malformed.to_string()).is_err());
}

#[test]
fn instructions_are_selected_frozen_and_legacy_serialization_is_unchanged() {
    let mut tool = native_defaults()
        .into_iter()
        .find(|tool| tool.id == "tool.web_fetch")
        .unwrap();
    assert!(
        serde_json::to_value(&tool)
            .unwrap()
            .get("options")
            .is_none()
    );
    let frozen = freeze_settings(&tool).unwrap();
    tool.options.instructions = Some("Custom retrieval guidance".into());
    let customized = freeze_settings(&tool).unwrap();
    assert_ne!(frozen.options.instructions, customized.options.instructions);
    assert_eq!(
        customized.options.instructions.as_deref(),
        Some("Custom retrieval guidance")
    );
    let block = instruction_block([("tool.web_fetch", &frozen.options)]);
    assert!(block.contains("Tool instructions for tool.web_fetch:"));
    assert!(!block.contains("Tool instructions for tool.web_search:"));
    tool.options.instructions = Some(String::new());
    assert!(
        instruction_block([("tool.web_fetch", &freeze_settings(&tool).unwrap().options)])
            .is_empty()
    );
    assert!(instruction_block([("legacy", &ToolOptions::default())]).is_empty());
}

#[test]
fn prompt_migration_preserves_custom_workflows_and_is_idempotent() {
    let mut workflow = json!({"nodes":[{"type":"agent","configuration":{"instructions":
        "You are Aworkit's standard agent. Keep the todo list current, inspect project evidence with the file tools, use web_search and web_fetch when current information is required, and produce a final answer with citations. Do not claim tool results you did not receive."}}]});
    assert!(migrate_persona(&mut workflow));
    assert!(!workflow.to_string().contains("web_search"));
    assert!(!migrate_persona(&mut workflow));
    let mut custom = json!({"nodes":[{"type":"agent","configuration":{"instructions":"Keep our custom persona."}}]});
    assert!(!migrate_persona(&mut custom));
    assert_eq!(
        custom["nodes"][0]["configuration"]["instructions"],
        "Keep our custom persona."
    );
}

#[test]
fn tool_options_reject_invalid_execution_and_preserve_the_resolved_path() {
    let auto = ToolOptions {
        auto_approve: true,
        ..Default::default()
    };
    assert!(auto.validate("mcp").is_ok());
    assert!(auto.validate("native").is_err());
    assert!(auto.validate("shell").is_err());
    assert_eq!(
        serde_json::to_value(ToolOptions::default()).unwrap(),
        json!({})
    );
    assert!(
        ToolOptions {
            executable: Some("relative.exe".into()),
            ..Default::default()
        }
        .validate("shell")
        .is_err()
    );
    let path = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let options = ToolOptions {
        executable: Some(path.clone()),
        ..Default::default()
    };
    assert!(options.validate("mcp").is_err());
    for id in [
        "tool.shell.host",
        "tool.shell.start",
        "tool.python.host",
        "tool.python.start",
    ] {
        let mut tool = native_defaults()
            .into_iter()
            .find(|tool| tool.id == id)
            .unwrap();
        tool.options = options.clone();
        let frozen = freeze_settings(&tool).unwrap();
        assert!(std::path::Path::new(frozen.options.executable.as_ref().unwrap()).is_absolute());
        assert_eq!(freeze_settings(&frozen).unwrap(), frozen);
    }
}

#[test]
fn plugin_discovery_is_inert_and_changed_packages_fail_verification() {
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("fixture");
    std::fs::create_dir(&folder).unwrap();
    let path = folder.join("tool-plugin.json");
    let manifest = json!({"schemaVersion":1,"id":"plugin.fixture","name":"Fixture","version":"1.0.0",
        "execution":{"transport":"stdio","command":"missing-server.exe","args":[],"env":[]},
        "tools":[{"name":"echo","description":"Echo text","inputSchema":{"type":"object"},"enabled":true}]});
    std::fs::write(&path, manifest.to_string()).unwrap();
    let discoveries = discovery::discover(root.path());
    let server = discoveries[0].server.as_ref().unwrap();
    assert!(!server.enabled && !server.auto_connect);
    let super::super::settings_v2::IntegrationTransportV2::Stdio { command, cwd, .. } =
        &server.transport
    else {
        panic!("stdio")
    };
    // A bare command name stays a name for the operating system to resolve from
    // PATH, so a package can launch a Python or Node MCP server.
    assert_eq!(command, "missing-server.exe");
    assert!(std::path::Path::new(cwd.as_ref().unwrap()).is_absolute());
    let pin = server.plugin.as_ref().unwrap();
    discovery::verify(pin).unwrap();
    std::fs::write(&path, manifest.to_string() + "\n").unwrap();
    assert!(discovery::verify(pin).unwrap_err().contains("changed"));
    let second = root.path().join("duplicate");
    std::fs::create_dir(&second).unwrap();
    std::fs::write(second.join("tool-plugin.json"), manifest.to_string()).unwrap();
    assert_eq!(
        discovery::discover(root.path())
            .iter()
            .filter(|entry| entry.error.is_some())
            .count(),
        1
    );
    let mut traversal = manifest.clone();
    traversal["execution"]["command"] = "../outside.exe".into();
    std::fs::write(&path, traversal.to_string()).unwrap();
    assert!(discovery::inspect(&path).unwrap_err().contains("within"));
}

#[test]
fn installing_and_removing_a_package_is_inert_reversible_and_bounded() {
    let root = tempfile::tempdir().unwrap();
    let plugin_root = root.path().join("plugins");
    let source = root.path().join("downloads/example");
    std::fs::create_dir_all(source.join("skills/example")).unwrap();
    let manifest = json!({"schemaVersion":1,"id":"plugin.example","name":"Example plugin","version":"1.0.0",
        "execution":{"transport":"stdio","command":"python","args":["bridge.py"],"env":[]},
        "tools":[{"name":"example_queue","description":"Queue a workflow","inputSchema":{"type":"object"},"enabled":true}]});
    std::fs::write(source.join("tool-plugin.json"), manifest.to_string()).unwrap();
    std::fs::write(source.join("bridge.py"), b"print('bridge')").unwrap();
    std::fs::write(source.join("skills/example/SKILL.md"), b"# Example").unwrap();

    let installed = discovery::install(&source, &plugin_root).unwrap();
    assert_eq!(installed.id, "plugin.example");
    assert!(!installed.enabled && !installed.auto_connect);
    let listed = discovery::discover(&plugin_root);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].server.as_ref().unwrap().id, "plugin.example");
    // The package's own files are copied, including its optional skill folder.
    assert!(
        plugin_root
            .join("example/skills/example/SKILL.md")
            .is_file()
    );
    // Re-installing replaces the package instead of duplicating it.
    discovery::install(&source, &plugin_root).unwrap();
    assert_eq!(discovery::discover(&plugin_root).len(), 1);
    // A second, valid package appears and the first is still discoverable.
    let other = root.path().join("downloads/other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(
        other.join("tool-plugin.json"),
        json!({"schemaVersion":1,"id":"plugin.other","name":"Other","version":"1.0.0",
            "execution":{"transport":"stdio","command":"python","args":[],"env":[]}})
        .to_string(),
    )
    .unwrap();
    discovery::install(&other, &plugin_root).unwrap();
    assert_eq!(discovery::discover(&plugin_root).len(), 2);

    // Removing by id removes only that package.
    let removed = discovery::remove(&plugin_root, "plugin.example").unwrap();
    assert!(std::path::Path::new(&removed).starts_with(dunce::canonicalize(&plugin_root).unwrap()));
    assert!(!plugin_root.join("example").exists());
    let remaining = discovery::discover(&plugin_root);
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].server.as_ref().unwrap().id, "plugin.other");
    // Removing it twice, or removing an unknown id, is a definite failure.
    let _ = discovery::remove(&plugin_root, "plugin.example");
    assert!(discovery::remove(&plugin_root, "plugin.example").is_err());

    // A chosen folder that holds no plugin is refused with a plain reason.
    let empty = root.path().join("downloads/two-packages");
    std::fs::create_dir_all(empty.join("a")).unwrap();
    std::fs::create_dir_all(empty.join("b")).unwrap();
    for folder in ["a", "b"] {
        std::fs::write(
            empty.join(folder).join("tool-plugin.json"),
            json!({"schemaVersion":1,"id":format!("plugin.{folder}"),"name":"x","version":"1",
                "execution":{"transport":"stdio","command":"python","args":[],"env":[]}})
            .to_string(),
        )
        .unwrap();
    }
    assert!(discovery::install(&empty, &plugin_root).is_err());
    assert!(discovery::install(&plugin_root, &plugin_root).is_err());
    // A relative traversal in the package folder name cannot escape the root.
    assert!(discovery::plugin_folder(std::path::Path::new("")).is_err());
    let _ = std::fs::remove_dir_all(root.path().join("downloads"));
}

#[test]
#[cfg(unix)]
fn installing_refuses_a_package_that_contains_a_symbolic_link() {
    let root = tempfile::tempdir().unwrap();
    let plugin_root = root.path().join("plugins");
    let source = root.path().join("downloads/linked");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(
        source.join("tool-plugin.json"),
        json!({"schemaVersion":1,"id":"plugin.linked","name":"Linked","version":"1.0.0",
            "execution":{"transport":"stdio","command":"python","args":[],"env":[]}})
        .to_string(),
    )
    .unwrap();
    std::os::unix::fs::symlink("/etc/passwd", source.join("escape")).unwrap();
    assert!(discovery::install(&source, &plugin_root).is_err());
    assert!(discovery::discover(&plugin_root).is_empty());
}

#[test]
fn the_ffmpeg_reference_plugin_is_a_valid_installable_package() {
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tool-plugins/ffmpeg");
    let server = discovery::inspect(&base.join("tool-plugin.json"))
        .expect("the shipped ffmpeg plugin must validate");
    assert_eq!(server.id, "plugin.ffmpeg");
    assert!(!server.enabled && !server.auto_connect);
    assert!(base.join("ffmpeg_bridge.py").is_file());
    assert!(
        base.join("skills/ffmpeg/SKILL.md").is_file(),
        "the plugin ships its skill"
    );
    let super::super::settings_v2::IntegrationTransportV2::Stdio {
        command, args, cwd, ..
    } = &server.transport
    else {
        panic!("the ffmpeg plugin launches a local MCP server")
    };
    assert_eq!(command, "python");
    assert_eq!(args.first().map(String::as_str), Some("ffmpeg_bridge.py"));
    // The arguments carry no credential material and name the two binaries.
    assert!(args.iter().any(|argument| argument == "--ffmpeg"));
    assert!(args.iter().any(|argument| argument == "ffprobe"));
    assert_eq!(
        std::path::Path::new(cwd.as_ref().expect("package working directory")),
        dunce::canonicalize(&base).unwrap()
    );
    assert_eq!(server.tools.len(), 10);
    let runner = server
        .tools
        .iter()
        .find(|tool| tool.name == "ffmpeg_run")
        .expect("the advanced tool is declared");
    assert_eq!(
        runner
            .annotations
            .as_ref()
            .and_then(|hints| hints.destructive_hint),
        Some(true),
        "the escape hatch is a destructive hint"
    );
    let probe = server
        .tools
        .iter()
        .find(|tool| tool.name == "ffmpeg_probe")
        .expect("the probe tool is declared");
    assert_eq!(
        probe
            .annotations
            .as_ref()
            .and_then(|hints| hints.read_only_hint),
        Some(true)
    );
    let qc = server
        .tools
        .iter()
        .find(|tool| tool.name == "ffmpeg_qc_probe")
        .expect("the QC probe tool is declared");
    let qc_annotations = qc.annotations.as_ref().expect("QC tool annotations");
    assert_eq!(qc_annotations.read_only_hint, Some(true));
    assert_eq!(qc_annotations.destructive_hint, Some(false));
    let sampler = server
        .tools
        .iter()
        .find(|tool| tool.name == "ffmpeg_sample_frames")
        .expect("the frame-sampling tool is declared");
    let sampler_annotations = sampler
        .annotations
        .as_ref()
        .expect("frame-sampling tool annotations");
    assert_eq!(sampler_annotations.read_only_hint, Some(false));
    assert_eq!(sampler_annotations.destructive_hint, Some(false));
    let listed = discovery::discover(base.parent().unwrap());
    assert!(listed.iter().any(|entry| {
        entry
            .server
            .as_ref()
            .is_some_and(|server| server.id == "plugin.ffmpeg")
    }));
}

#[test]
fn the_claude_seo_plugin_is_a_valid_installable_package() {
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tool-plugins/claude-seo");
    let server = discovery::inspect(&base.join("tool-plugin.json"))
        .expect("the shipped claude-seo plugin must validate");
    assert_eq!(server.id, "plugin.claude-seo");
    assert!(!server.enabled && !server.auto_connect);
    assert!(base.join("seo_bridge.py").is_file());
    assert!(base.join("seo_runtime.py").is_file());
    assert!(
        base.join("skills/claude-seo/SKILL.md").is_file(),
        "the plugin ships its skill"
    );
    let super::super::settings_v2::IntegrationTransportV2::Stdio {
        command, args, cwd, ..
    } = &server.transport
    else {
        panic!("the claude-seo plugin launches a local MCP server")
    };
    assert_eq!(command, "python");
    assert_eq!(args.first().map(String::as_str), Some("seo_bridge.py"));
    // The interpreter is configuration, and no credential belongs in argv.
    assert!(args.iter().any(|argument| argument == "--python"));
    assert!(!args.iter().any(|argument| argument.contains("KEY")));
    assert_eq!(
        std::path::Path::new(cwd.as_ref().expect("package working directory")),
        dunce::canonicalize(&base).unwrap()
    );
    assert_eq!(server.tools.len(), 14);
    assert!(
        server.tools.iter().all(|tool| !tool.name.contains('/')),
        "portable tool names"
    );
    for tool in &server.tools {
        assert!(
            tool.options
                .instructions
                .as_deref()
                .is_some_and(|text| !text.trim().is_empty()),
            "{} needs model instructions",
            tool.name
        );
    }
    let runner = server
        .tools
        .iter()
        .find(|tool| tool.name == "seo_run")
        .expect("the escape hatch is declared");
    assert_eq!(
        runner
            .annotations
            .as_ref()
            .and_then(|hints| hints.destructive_hint),
        Some(true),
        "the escape hatch is a destructive hint"
    );
    let doctor = server
        .tools
        .iter()
        .find(|tool| tool.name == "seo_doctor")
        .expect("the doctor tool is declared");
    assert_eq!(
        doctor
            .annotations
            .as_ref()
            .and_then(|hints| hints.read_only_hint),
        Some(true)
    );
    let listed = discovery::discover(base.parent().unwrap());
    assert!(listed.iter().any(|entry| {
        entry
            .server
            .as_ref()
            .is_some_and(|server| server.id == "plugin.claude-seo")
    }));
}

#[test]
fn mcp_working_directory_affects_frozen_transport_and_rejects_relative_paths() {
    use super::super::{
        mcp::prepare_mcp_server,
        settings_v2::{IntegrationTransportV2, McpServerConfigurationV2},
    };
    let mut server = McpServerConfigurationV2 {
        id: "mcp.fixture".into(),
        name: "Fixture".into(),
        enabled: true,
        auto_connect: false,
        tools: vec![],
        plugin: None,
        transport: IntegrationTransportV2::Stdio {
            command: "fixture".into(),
            args: vec![],
            cwd: None,
            env: vec![],

            environment: Default::default(),
        },
    };
    let original = prepare_mcp_server(&server, &[]).unwrap();
    let IntegrationTransportV2::Stdio { cwd, .. } = &mut server.transport else {
        unreachable!()
    };
    *cwd = Some(std::env::temp_dir().to_string_lossy().into_owned());
    let updated = prepare_mcp_server(&server, &[]).unwrap();
    assert_ne!(
        serde_json::to_value(&original.endpoint).unwrap(),
        serde_json::to_value(&updated.endpoint).unwrap()
    );
    let IntegrationTransportV2::Stdio { cwd, .. } = &mut server.transport else {
        unreachable!()
    };
    *cwd = Some("relative".into());
    assert!(
        prepare_mcp_server(&server, &[])
            .err()
            .unwrap()
            .contains("absolute")
    );
}

#[test]
fn plugin_paths_never_carry_the_windows_verbatim_prefix() {
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("fixture");
    std::fs::create_dir(&folder).unwrap();
    let path = folder.join("tool-plugin.json");
    let manifest = json!({"schemaVersion":1,"id":"plugin.fixture","name":"Fixture","version":"1.0.0",
        "execution":{"transport":"stdio","command":"missing-server.exe","args":[],"env":[]},
        "tools":[{"name":"echo","description":"Echo text","inputSchema":{"type":"object"},"enabled":true}]});
    std::fs::write(&path, manifest.to_string()).unwrap();
    let server = discovery::inspect(&path).unwrap();
    let pin = server.plugin.unwrap();
    // Displayed, stored and forwarded paths are ordinary OS paths on every
    // platform, so nothing downstream shows or passes on the `\\?\\` prefix.
    assert!(
        !pin.manifest_path.starts_with("\\?\\"),
        "{}",
        pin.manifest_path
    );
    let super::super::settings_v2::IntegrationTransportV2::Stdio { command, cwd, .. } =
        &server.transport
    else {
        panic!("stdio")
    };
    let cwd = cwd.as_ref().unwrap();
    assert!(!cwd.starts_with("\\?\\"), "{}", cwd);
    assert!(!command.starts_with("\\?\\"), "{}", command);
    assert!(
        std::path::Path::new(cwd)
            .join("tool-plugin.json")
            .is_absolute()
    );
}

#[test]
#[cfg(windows)]
fn a_pin_stored_with_the_legacy_verbatim_prefix_still_verifies() {
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("fixture");
    std::fs::create_dir(&folder).unwrap();
    let path = folder.join("tool-plugin.json");
    let manifest = json!({"schemaVersion":1,"id":"plugin.fixture","name":"Fixture","version":"1.0.0",
        "execution":{"transport":"stdio","command":"missing-server.exe","args":[],"env":[]},
        "tools":[{"name":"echo","description":"Echo text","inputSchema":{"type":"object"},"enabled":true}]});
    std::fs::write(&path, manifest.to_string()).unwrap();
    let server = discovery::inspect(&path).unwrap();
    let pin = server.plugin.unwrap();
    // A pin persisted before Windows paths lost their extended-length prefix
    // names the same plugin, not drift.
    let legacy = discovery::ToolPluginPin {
        manifest_path: format!(r"\\?\{}", pin.manifest_path),
        ..pin
    };
    discovery::verify(&legacy).expect("a legacy verbatim pin path must still verify");
}
