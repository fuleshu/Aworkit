//! Freeze, validation and in-process execution of one native ComfyUI workflow tool.
//!
//! The tool runs through the real broker and capability authority against a stub
//! ComfyUI HTTP server, so the path an Agent uses is covered end to end: the
//! Settings-derived descriptor that admits the call, the frozen binding, the
//! in-process dispatch and the stored image evidence.
use super::*;
use aworkit_capability_host::AdapterRegistry;
use aworkit_protocol::{AttestedExtensionSetV1, attested_extension_set_hash_v1};
use sha2::Digest as _;

const COMFYUI_TOOL: &str = "comfyui.krea";

/// One Settings-derived workflow tool binding with a required prompt and an
/// optional prefix, both bound to real inputs of the shipped stub workflow.
fn frozen_workflow_tool(endpoint: &str, workflow_path: &str) -> StoredFileToolBindingV1 {
    let mut tool = freeze_file_tool_bindings(&[WorkflowToolBindingV1 {
        options: Default::default(),
        capability_id: COMFYUI_TOOL.into(),
        configuration: json!({
            "endpoint": endpoint,
            "workflowPath": workflow_path,
            "parameters": [
                {"name":"prompt","nodeId":"6","inputName":"text","valueKind":"string","required":true,"choices":[]},
                {"name":"prefix","nodeId":"9","inputName":"filename_prefix","valueKind":"string","required":false,"choices":[]}
            ],
        }),
        credential_bindings: Vec::new(),
        definition: Some(ModelToolDefinitionV1 {
            capability_id: COMFYUI_TOOL.into(),
            name: "krea_image".into(),
            description: "Generate an image".into(),
            input_schema: json!({
                "type":"object",
                "properties":{"prompt":{"type":"string"},"prefix":{"type":"string"}},
                "required":["prompt"],
                "additionalProperties":false
            }),
        }),
    }])
    .unwrap()
    .remove(0);
    // A workflow run is a per-invocation decision in production. This test
    // resolves it as already approved instead of opening an interactive
    // challenge, exactly as the approval store does after a user says yes.
    assert!(tool.requires_approval);
    tool.requires_approval = false;
    tool
}

/// A 1x1 RGBA PNG, because stored image evidence is decoded before it is kept.
fn tiny_png() -> Vec<u8> {
    use image::ImageEncoder;
    let mut buffer = Vec::new();
    image::codecs::png::PngEncoder::new(&mut buffer)
        .write_image(&[0_u8, 0, 0, 255], 1, 1, image::ExtendedColorType::Rgba8)
        .unwrap();
    buffer
}

/// Serves the requests one workflow run makes: queue, history and one view per
/// produced image. The fixture saves a batch of two, because a result that keeps
/// only the first image is exactly the defect this path must not reintroduce.
fn spawn_comfyui_stub() -> (String, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let image = tiny_png();
        let mut served = 0;
        while served < 4 {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut buffer = [0_u8; 8192];
            let read = std::io::Read::read(&mut stream, &mut buffer).unwrap_or(0);
            let request = String::from_utf8_lossy(&buffer[..read]).to_string();
            let (content_type, body) = if request.starts_with("POST /prompt") {
                (
                    "application/json",
                    br#"{"prompt_id":"fixture-prompt"}"#.to_vec(),
                )
            } else if request.starts_with("GET /history/") {
                (
                    "application/json",
                    br#"{"fixture-prompt":{"outputs":{"9":{"images":[{"filename":"krea_00001_.png","subfolder":"","type":"output"},{"filename":"krea_00002_.png","subfolder":"","type":"output"}]}}}}"#.to_vec(),
                )
            } else {
                ("image/png", image.clone())
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let mut out = response.into_bytes();
            out.extend_from_slice(&body);
            let _ = std::io::Write::write_all(&mut stream, &out);
            served += 1;
        }
    });
    (format!("http://{address}"), handle)
}

#[test]
fn an_unknown_or_missing_comfyui_argument_is_refused_before_the_workflow_runs() {
    let tool = frozen_workflow_tool("http://127.0.0.1:1", "C:\\workflows\\krea.json");
    // The optional parameter may be omitted; the required one may not.
    validate_call_arguments(&tool, &json!({"prompt": "a quiet harbour"})).unwrap();
    validate_call_arguments(&tool, &json!({"prompt": "x", "prefix": "Krea"})).unwrap();
    assert!(validate_call_arguments(&tool, &json!({"prefix": "Krea"})).is_err());
    assert!(validate_call_arguments(&tool, &json!({"prompt": "x", "bogus": 1})).is_err());
    assert!(validate_call_arguments(&tool, &json!({"prompt": 7})).is_err());
}

#[test]
fn a_frozen_comfyui_workflow_tool_is_admitted_and_records_its_image() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let workflow_path = root.path().join("krea.json");
    std::fs::write(
        &workflow_path,
        br#"{"6":{"class_type":"CLIPTextEncode","inputs":{"text":"a quiet harbour"}},"9":{"class_type":"SaveImage","inputs":{"filename_prefix":"Krea"}}}"#,
    )
    .unwrap();
    let (endpoint, server) = spawn_comfyui_stub();

    let projects = ProjectCoordinator::open(root.path().join("projects")).unwrap();
    let descriptors = file_tool_descriptors().unwrap();
    let mut registry = AdapterRegistry::default();
    for descriptor in descriptors.values() {
        registry.register_capability(descriptor.clone()).unwrap();
    }
    let generation = ProcessGeneration(41);
    let mut attested = AttestedExtensionSetV1 {
        host_id: stable("host.comfyui-test").unwrap(),
        host_generation: generation,
        host_protocol: 1,
        extensions: Vec::new(),
        set_hash: String::new(),
    };
    attested.set_hash = attested_extension_set_hash_v1(&attested).unwrap();
    let key = Arc::new(CoreAuthenticationKey::random().unwrap());
    let host = Arc::new(
        CapabilityHost::from_attested_registry(
            registry.materialize_attested_set(&attested).unwrap(),
            key.copy(),
            2,
        )
        .unwrap(),
    );
    let database = root.path().join("invocations.sqlite3");
    let runtime = FileToolAuthorityRuntimeV1::open(
        &database,
        crate::runtime::images::ChatImageStore::new(root.path()),
        projects.clone(),
        host,
        descriptors.clone(),
        generation,
        key,
        Arc::new(aworkit_trusted_core::NativeCredentialStore::new()),
    )
    .unwrap();

    let tool = frozen_workflow_tool(&endpoint, &workflow_path.to_string_lossy());
    let limit = match &tool.limit {
        StoredFileToolLimitV1::ComfyUi {
            endpoint,
            workflow_path,
            parameters,
            ..
        } => (endpoint.clone(), workflow_path.clone(), parameters.len()),
        other => panic!("expected a frozen ComfyUI limit, got {other:?}"),
    };
    assert_eq!(limit.2, 2);
    assert!(
        !descriptors.contains_key(COMFYUI_TOOL),
        "generated, not compiled in"
    );

    // Registry admission: a Settings-derived descriptor exists for this Run and
    // the frozen binding carries its exact version and hash into the manifest.
    let descriptor = comfyui_tool_descriptor(COMFYUI_TOOL).unwrap();
    assert_eq!(descriptor.capability_id, COMFYUI_TOOL);
    let binding =
        file_tool_capability_binding_with_nodes(&tool, &descriptor, vec!["agent".to_owned()])
            .unwrap();
    assert_eq!(
        binding.adapter_id.as_str(),
        crate::runtime::comfyui::COMFYUI_ADAPTER_ID
    );
    assert_eq!(binding.descriptor_hash, descriptor.version_hash);
    assert_eq!(binding.approval, ApprovalRequirement::Never);

    let definitions = vec![ModelToolDefinitionV1 {
        capability_id: tool.capability_id.clone(),
        name: tool.provider_name.clone(),
        description: tool.description.clone(),
        input_schema: tool.input_schema.clone(),
    }];
    let authority = runtime.bind(FrozenFileToolAuthorityContextV1 {
        delegation: None,
        chat_id: "chat.comfyui".into(),
        approvals: Default::default(),
        review_messages: vec![super::super::pipeline::WorkflowMessageV1 {
            role: "user".into(),
            content: "Draw a quiet harbour".into(),
            images: Vec::new(),
        }],
        manifest: AuthorityManifestV1 {
            manifest_id: stable("manifest.comfyui-test").unwrap(),
            manifest_hash: format!("sha256:{}", "1".repeat(64)),
            capability_bindings: vec![binding],
            summary: "comfyui test".into(),
        },
        run_id: stable("run.comfyui-test").unwrap(),
        request_id: stable("command.comfyui-test").unwrap(),
        node_id: stable("agent.1").unwrap(),
        workspace: projects.resolve_workspace_v1(&workspace).unwrap(),
        project_branch: None,
        bindings: vec![tool],
        deadline_epoch_millis: u64::MAX,
        model_gateway: None,
        model_binding_id: None,
        model_version_hash: None,
        model_context: serde_json::json!({}),
        maximum_tool_output_bytes: MAXIMUM_TOOL_RESULT_BYTES,
        mcp_manifests: BTreeMap::new(),
        cancellation: CancellationToken::default(),
    });
    let outer = stable("invocation.comfyui-test").unwrap();
    let cancel = CancellationToken::default();
    // Validation admits the same call shape the model would propose.
    assert_eq!(
        authority
            .prepare_context(&outer, 0, &definitions, &cancel)
            .unwrap()
            .len(),
        0
    );
    let call = ModelToolCallV1 {
        call_id: "comfyui.krea.1".into(),
        provider_call_id: Some("comfyui.krea.1".into()),
        capability_id: COMFYUI_TOOL.into(),
        name: "krea_image".into(),
        arguments: json!({"prompt": "a quiet harbour"}),
        provider_context: None,
    };
    let settled = authority.invoke(&outer, 0, &call, &cancel).unwrap();
    assert!(!settled.result.is_error, "{:?}", settled.result.content);
    assert_eq!(
        settled.result.content["source"]["promptId"],
        json!("fixture-prompt")
    );
    assert_eq!(
        settled.result.content["source"]["workflowPath"],
        json!(workflow_path.to_string_lossy())
    );
    // Every produced image is stored as immutable evidence and reaches the
    // model; a batch of two must not collapse into one.
    assert_eq!(settled.result.images.len(), 2);
    let names = settled
        .result
        .images
        .iter()
        .map(|image| image.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, vec!["krea_00001_.png", "krea_00002_.png"]);
    for image in &settled.result.images {
        assert_eq!(image.mime_type, "image/png");
        assert!(image.byte_length > 0);
        assert!(root.path().join("images").join(&image.id).is_file());
    }
    // Task #207: the result must name the produced media by absolute path, so
    // the Agent can find it without searching the machine. `outputPath` is the
    // named media file; `storedPath` is the immutable evidence blob it links to.
    let output_path = settled.result.content["source"]["outputPath"]
        .as_str()
        .expect("the ComfyUI result reports the produced media path");
    let output_path = std::path::Path::new(output_path);
    assert!(output_path.is_absolute(), "{}", output_path.display());
    assert!(output_path.is_file(), "{}", output_path.display());
    assert_eq!(
        output_path,
        root.path()
            .join("media")
            .join("comfyui")
            .join("krea_00001_.png")
    );
    // The second image is reported as well, with its own published path.
    let produced = settled.result.content["source"]["images"]
        .as_array()
        .expect("the ComfyUI result lists every produced image");
    assert_eq!(produced.len(), 2);
    assert_eq!(settled.result.content["source"]["imageCount"], json!(2));
    for entry in produced {
        let path = std::path::Path::new(entry["outputPath"].as_str().unwrap());
        assert!(path.is_file(), "{}", path.display());
    }
    assert_eq!(
        settled.result.content["image"]["id"],
        settled.result.images[0].id
    );
    let stored_path = settled.result.content["source"]["storedPath"]
        .as_str()
        .expect("the ComfyUI result reports the stored evidence path");
    let stored_path = std::path::Path::new(stored_path);
    assert!(stored_path.is_file(), "{}", stored_path.display());
    assert_eq!(
        stored_path,
        root.path()
            .join("images")
            .join(&settled.result.images[0].id)
    );

    // An undeclared argument is refused as a tool error, never executed.
    let bad = ModelToolCallV1 {
        call_id: "comfyui.krea.2".into(),
        provider_call_id: Some("comfyui.krea.2".into()),
        arguments: json!({"prompt": "a quiet harbour", "bogus": true}),
        ..call.clone()
    };
    let refused = authority.invoke(&outer, 1, &bad, &cancel).unwrap();
    assert!(refused.result.is_error);
    assert!(refused.result.images.is_empty());
    server.join().unwrap();
}

#[test]
fn the_workflow_reader_freezes_the_tool_catalogue_for_the_chat() {
    // The listing form must report what Settings held when the Chat froze, not
    // what it holds now, exactly like the workflow path table beside it.
    let definition = || ModelToolDefinitionV1 {
        capability_id: crate::runtime::comfyui::COMFYUI_GET_WORKFLOW_CAPABILITY_ID.into(),
        name: "comfyui_get_workflow".into(),
        description: "List or read".into(),
        input_schema: crate::runtime::comfyui::comfyui_authoring_schema(
            crate::runtime::comfyui::COMFYUI_GET_WORKFLOW_CAPABILITY_ID,
        ),
    };
    let configuration = json!({
        "endpoint": "http://127.0.0.1:8188/",
        "workflows": {"krea": "D:\\wf\\krea.json"},
        "tools": [{
            "id": "krea",
            "name": "Krea",
            "enabled": true,
            "workflowPath": "D:\\wf\\krea.json",
            "parameters": []
        }],
    });
    let binding = |configuration: Value| WorkflowToolBindingV1 {
        options: Default::default(),
        capability_id: crate::runtime::comfyui::COMFYUI_GET_WORKFLOW_CAPABILITY_ID.into(),
        configuration,
        credential_bindings: Vec::new(),
        definition: Some(definition()),
    };
    let frozen = freeze_file_tool_bindings(&[binding(configuration.clone())])
        .unwrap()
        .remove(0);
    match &frozen.limit {
        StoredFileToolLimitV1::ComfyUiAuthoring {
            workflows, tools, ..
        } => {
            assert_eq!(
                workflows.get("krea").map(String::as_str),
                Some("D:\\wf\\krea.json")
            );
            assert_eq!(tools.len(), 1);
            assert_eq!(tools[0]["name"], json!("Krea"));
        }
        other => panic!("expected a frozen ComfyUI authoring limit, got {other:?}"),
    }

    // A configuration key the helper does not accept is refused outright.
    let mut unknown = configuration;
    unknown["extra"] = json!(true);
    assert!(freeze_file_tool_bindings(&[binding(unknown)]).is_err());
}

/// Reads one complete HTTP request (headers plus Content-Length body).
fn read_comfyui_request(stream: &mut std::net::TcpStream) -> (String, Vec<u8>) {
    let mut raw = Vec::new();
    let mut buffer = [0_u8; 8192];
    let header_end = loop {
        let read = std::io::Read::read(stream, &mut buffer).unwrap_or(0);
        if read == 0 {
            break raw.len();
        }
        raw.extend_from_slice(&buffer[..read]);
        if let Some(position) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
    };
    let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let content_length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while raw.len() < header_end + content_length {
        let read = std::io::Read::read(stream, &mut buffer).unwrap_or(0);
        if read == 0 {
            break;
        }
        raw.extend_from_slice(&buffer[..read]);
    }
    let body_end = (header_end + content_length).min(raw.len());
    (head, raw[header_end..body_end].to_vec())
}

fn send_comfyui_response(stream: &mut std::net::TcpStream, content_type: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = std::io::Write::write_all(stream, head.as_bytes());
    let _ = std::io::Write::write_all(stream, body);
}

struct UploadVideoCapture {
    upload_request: String,
    prompt: Value,
}

/// Serves upload, prompt, history and view for one LoadImage + SaveVideo run.
fn spawn_upload_video_stub(mp4: Vec<u8>) -> (String, std::thread::JoinHandle<UploadVideoCapture>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let mut upload_request = String::new();
        let mut prompt = Value::Null;
        for _ in 0..4 {
            let (mut stream, _) = listener.accept().unwrap();
            let (head, body) = read_comfyui_request(&mut stream);
            if head.starts_with("POST /upload/image") {
                upload_request = format!("{head}\n{}", String::from_utf8_lossy(&body));
                send_comfyui_response(
                    &mut stream,
                    "application/json",
                    br#"{"name":"aworkit-uploaded.png","subfolder":"","type":"input"}"#,
                );
            } else if head.starts_with("POST /prompt") {
                prompt = serde_json::from_slice(&body).unwrap();
                send_comfyui_response(
                    &mut stream,
                    "application/json",
                    br#"{"prompt_id":"fixture-video"}"#,
                );
            } else if head.starts_with("GET /history/") {
                send_comfyui_response(
                    &mut stream,
                    "application/json",
                    br#"{"fixture-video":{"outputs":{"20":{"gifs":[{"filename":"clip_00001_.mp4","subfolder":"video","type":"output"}]}}}}"#,
                );
            } else {
                send_comfyui_response(&mut stream, "video/mp4", &mp4);
            }
        }
        UploadVideoCapture {
            upload_request,
            prompt,
        }
    });
    (format!("http://{address}"), handle)
}

fn upload_video_tool(
    endpoint: &str,
    workflow_path: &str,
    timeout_seconds: Option<u32>,
) -> StoredFileToolBindingV1 {
    let mut configuration = json!({
        "endpoint": endpoint,
        "workflowPath": workflow_path,
        "parameters": [
            {"name":"image","nodeId":"10","inputName":"image","valueKind":"upload_image","required":true,"choices":[]},
            {"name":"prefix","nodeId":"20","inputName":"filename_prefix","valueKind":"string","required":false,"choices":[]}
        ],
    });
    if let Some(timeout) = timeout_seconds {
        configuration["timeoutSeconds"] = json!(timeout);
    }
    let mut tool = freeze_file_tool_bindings(&[WorkflowToolBindingV1 {
        options: Default::default(),
        capability_id: "comfyui.video".into(),
        configuration,
        credential_bindings: Vec::new(),
        definition: Some(ModelToolDefinitionV1 {
            capability_id: "comfyui.video".into(),
            name: "video_tool".into(),
            description: "Create a video from an image".into(),
            input_schema: json!({
                "type":"object",
                "properties":{
                    "image":{"type":"string"},
                    "prefix":{"type":"string"}
                },
                "required":["image"],
                "additionalProperties":false
            }),
        }),
    }])
    .unwrap()
    .remove(0);
    tool.requires_approval = false;
    tool
}

#[test]
fn a_load_image_upload_and_save_video_workflow_streams_a_large_mp4_without_image_import() {
    // Larger than the 32 MiB image bound: the video must bypass image import.
    let mp4_length = 32 * 1024 * 1024 + 1_024;
    let mut mp4 = vec![0x5A_u8; mp4_length];
    mp4[..12].copy_from_slice(b"\x00\x00\x00\x18ftypmp42");
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let workflow_path = root.path().join("video.json");
    std::fs::write(
        &workflow_path,
        br#"{"10":{"class_type":"LoadImage","inputs":{"image":"placeholder.png"}},"20":{"class_type":"VHS_VideoCombine","inputs":{"filename_prefix":"clip"}}}"#,
    )
    .unwrap();
    let source_image = root.path().join("input.png");
    let png = tiny_png();
    std::fs::write(&source_image, &png).unwrap();
    let expected_digest = format!("{:x}", sha2::Sha256::digest(&png));

    let (endpoint, server) = spawn_upload_video_stub(mp4);

    let projects = ProjectCoordinator::open(root.path().join("projects")).unwrap();
    let descriptors = file_tool_descriptors().unwrap();
    let mut registry = AdapterRegistry::default();
    for descriptor in descriptors.values() {
        registry.register_capability(descriptor.clone()).unwrap();
    }
    let generation = ProcessGeneration(42);
    let mut attested = AttestedExtensionSetV1 {
        host_id: stable("host.comfyui-video-test").unwrap(),
        host_generation: generation,
        host_protocol: 1,
        extensions: Vec::new(),
        set_hash: String::new(),
    };
    attested.set_hash = attested_extension_set_hash_v1(&attested).unwrap();
    let key = Arc::new(CoreAuthenticationKey::random().unwrap());
    let host = Arc::new(
        CapabilityHost::from_attested_registry(
            registry.materialize_attested_set(&attested).unwrap(),
            key.copy(),
            2,
        )
        .unwrap(),
    );
    let database = root.path().join("invocations.sqlite3");
    let runtime = FileToolAuthorityRuntimeV1::open(
        &database,
        crate::runtime::images::ChatImageStore::new(root.path()),
        projects.clone(),
        host,
        descriptors.clone(),
        generation,
        key,
        Arc::new(aworkit_trusted_core::NativeCredentialStore::new()),
    )
    .unwrap();

    let tool = upload_video_tool(&endpoint, &workflow_path.to_string_lossy(), Some(120));
    match &tool.limit {
        StoredFileToolLimitV1::ComfyUi {
            timeout_seconds, ..
        } => assert_eq!(*timeout_seconds, 120),
        other => panic!("expected a frozen ComfyUI limit, got {other:?}"),
    }
    let descriptor = comfyui_tool_descriptor("comfyui.video").unwrap();
    let binding =
        file_tool_capability_binding_with_nodes(&tool, &descriptor, vec!["agent".to_owned()])
            .unwrap();
    let definitions = vec![ModelToolDefinitionV1 {
        capability_id: tool.capability_id.clone(),
        name: tool.provider_name.clone(),
        description: tool.description.clone(),
        input_schema: tool.input_schema.clone(),
    }];
    let authority = runtime.bind(FrozenFileToolAuthorityContextV1 {
        delegation: None,
        chat_id: "chat.comfyui-video".into(),
        approvals: Default::default(),
        review_messages: vec![super::super::pipeline::WorkflowMessageV1 {
            role: "user".into(),
            content: "Render a video from this image".into(),
            images: Vec::new(),
        }],
        manifest: AuthorityManifestV1 {
            manifest_id: stable("manifest.comfyui-video").unwrap(),
            manifest_hash: format!("sha256:{}", "2".repeat(64)),
            capability_bindings: vec![binding],
            summary: "comfyui video test".into(),
        },
        run_id: stable("run.comfyui-video").unwrap(),
        request_id: stable("command.comfyui-video").unwrap(),
        node_id: stable("agent.1").unwrap(),
        workspace: projects.resolve_workspace_v1(&workspace).unwrap(),
        project_branch: None,
        bindings: vec![tool],
        deadline_epoch_millis: u64::MAX,
        model_gateway: None,
        model_binding_id: None,
        model_version_hash: None,
        model_context: serde_json::json!({}),
        maximum_tool_output_bytes: MAXIMUM_TOOL_RESULT_BYTES,
        mcp_manifests: BTreeMap::new(),
        cancellation: CancellationToken::default(),
    });
    let outer = stable("invocation.comfyui-video").unwrap();
    let cancel = CancellationToken::default();
    assert_eq!(
        authority
            .prepare_context(&outer, 0, &definitions, &cancel)
            .unwrap()
            .len(),
        0
    );
    let call = ModelToolCallV1 {
        call_id: "comfyui.video.1".into(),
        provider_call_id: Some("comfyui.video.1".into()),
        capability_id: "comfyui.video".into(),
        name: "video_tool".into(),
        arguments: json!({"image": source_image.to_string_lossy(), "prefix": "clip"}),
        provider_context: None,
    };
    let settled = authority.invoke(&outer, 0, &call, &cancel).unwrap();
    assert!(!settled.result.is_error, "{:?}", settled.result.content);

    // Video-only results keep the legacy image shape empty and name the first
    // media output in source.outputPath.
    assert_eq!(settled.result.content["image"], Value::Null);
    assert_eq!(settled.result.content["images"], json!([]));
    assert!(settled.result.images.is_empty());
    let media = settled.result.content["media"].as_array().unwrap();
    assert_eq!(media.len(), 1);
    let entry = &media[0];
    assert_eq!(entry["kind"], json!("video"));
    assert_eq!(entry["filename"], json!("clip_00001_.mp4"));
    assert_eq!(entry["subfolder"], json!("video"));
    assert_eq!(entry["mimeType"], json!("video/mp4"));
    assert_eq!(entry["byteLength"], json!(mp4_length));
    let output_path = std::path::Path::new(entry["outputPath"].as_str().unwrap());
    assert_eq!(
        output_path,
        root.path()
            .join("media")
            .join("comfyui")
            .join("video")
            .join("clip_00001_.mp4")
    );
    assert_eq!(
        std::fs::metadata(output_path).unwrap().len(),
        mp4_length as u64
    );
    assert_eq!(
        settled.result.content["source"]["outputPath"],
        entry["outputPath"]
    );
    assert_eq!(settled.result.content["source"]["mediaCount"], json!(1));
    assert_eq!(settled.result.content["source"]["imageCount"], json!(0));
    assert_eq!(settled.result.content["source"]["attachedCount"], json!(0));
    assert_eq!(settled.result.content["source"]["media"][0], *entry);

    // Undeclared and wrongly typed arguments are refused before any server
    // contact; the upload can only come from the bound upload_image parameter.
    let bad_unknown = ModelToolCallV1 {
        call_id: "comfyui.video.2".into(),
        provider_call_id: Some("comfyui.video.2".into()),
        arguments: json!({"image": source_image.to_string_lossy(), "bogus": "/etc/passwd"}),
        ..call.clone()
    };
    let refused = authority.invoke(&outer, 1, &bad_unknown, &cancel).unwrap();
    assert!(refused.result.is_error);
    let bad_type = ModelToolCallV1 {
        call_id: "comfyui.video.3".into(),
        provider_call_id: Some("comfyui.video.3".into()),
        arguments: json!({"image": 7}),
        ..call
    };
    let refused = authority.invoke(&outer, 2, &bad_type, &cancel).unwrap();
    assert!(refused.result.is_error);

    let capture = server.join().unwrap();
    // The prompt carried the server-returned uploaded filename, not the path.
    assert_eq!(
        capture.prompt["prompt"]["10"]["inputs"]["image"],
        json!("aworkit-uploaded.png")
    );
    assert_eq!(
        capture.prompt["prompt"]["20"]["inputs"]["filename_prefix"],
        json!("clip")
    );
    // The upload was multipart with type=input, overwrite=true and a content
    // hash filename preserving the original extension.
    assert!(
        capture
            .upload_request
            .contains("multipart/form-data; boundary=")
    );
    assert!(capture.upload_request.contains(&format!(
        "name=\"image\"; filename=\"aworkit-{expected_digest}.png\""
    )));
    assert!(
        capture
            .upload_request
            .contains("name=\"type\"\r\n\r\ninput")
    );
    assert!(
        capture
            .upload_request
            .contains("name=\"overwrite\"\r\n\r\ntrue")
    );
}

#[test]
fn the_comfyui_freeze_applies_and_bounds_the_timeout() {
    let root = tempfile::tempdir().unwrap();
    let workflow = root.path().join("video.json");
    std::fs::write(&workflow, b"{}").unwrap();
    let path = workflow.to_string_lossy().into_owned();
    // An older binding without timeoutSeconds freezes at 600 seconds.
    let legacy = upload_video_tool("http://127.0.0.1:8188", &path, None);
    match &legacy.limit {
        StoredFileToolLimitV1::ComfyUi {
            timeout_seconds, ..
        } => assert_eq!(*timeout_seconds, 600),
        other => panic!("expected a ComfyUI limit, got {other:?}"),
    }
    // Explicit bounds inside 30..=3600 are accepted...
    let bounded = upload_video_tool("http://127.0.0.1:8188", &path, Some(3_600));
    match &bounded.limit {
        StoredFileToolLimitV1::ComfyUi {
            timeout_seconds, ..
        } => assert_eq!(*timeout_seconds, 3_600),
        other => panic!("expected a ComfyUI limit, got {other:?}"),
    }
    // ...and out-of-range values are refused at freeze.
    for invalid in [0, 29, 3_601] {
        let mut tool = json!({
            "endpoint": "http://127.0.0.1:8188/",
            "workflowPath": path,
            "parameters": [],
            "timeoutSeconds": invalid,
        });
        let binding = WorkflowToolBindingV1 {
            options: Default::default(),
            capability_id: "comfyui.video".into(),
            configuration: tool.take(),
            credential_bindings: Vec::new(),
            definition: Some(ModelToolDefinitionV1 {
                capability_id: "comfyui.video".into(),
                name: "video_tool".into(),
                description: "Create a video".into(),
                input_schema: json!({"type":"object","properties":{},"additionalProperties":false}),
            }),
        };
        assert!(
            freeze_file_tool_bindings(&[binding]).is_err(),
            "timeout {invalid} must be refused"
        );
    }
}
