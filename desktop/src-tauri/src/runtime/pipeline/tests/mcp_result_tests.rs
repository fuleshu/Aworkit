//! Full authority/provider regressions for structured MCP continuation results.
use super::*;

#[test]
fn duplicate_structured_result_reaches_provider_once_and_respects_configured_limit() {
    for maximum_bytes in [512 * 1024, 4096] {
        let root = TempDir::new().unwrap();
        let (pipeline, metadata, calls, _, results) =
            setup_mcp_pipeline(&root, ScriptedMcpBehavior::DuplicatedResult);
        let mut request = mcp_graph_request(&pipeline, metadata);
        request.provider.maximum_tool_output_bytes = maximum_bytes;
        let result = pipeline.execute(request).unwrap();
        assert_eq!(
            result.status,
            WorkflowExecutionStatusV1::Succeeded,
            "{:?}",
            result.error
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(result.tool_activity[0].status, "completed");
        let results = results.lock().unwrap();
        if maximum_bytes > 270_000 {
            assert_eq!(
                results[0]["result"]["structuredContent"]["body"]
                    .as_str()
                    .unwrap()
                    .len(),
                270_000
            );
            assert_eq!(
                results[0]["result"]["structuredContent"]["tail"],
                "complete"
            );
            assert_eq!(results[0]["result"]["content"], json!([]));
        } else {
            assert!(results[0].to_string().len() <= maximum_bytes);
            assert_eq!(results[0]["aworkitOutput"]["truncated"], true);
            assert_eq!(
                results[0]["preview"]["result"]["structuredContent"]["tail"],
                "complete"
            );
            assert_eq!(results[0]["preview"]["result"]["content"], json!([]));
        }
    }
}

#[test]
fn mcp_image_blocks_become_attachments_without_truncating_the_result() {
    let root = TempDir::new().unwrap();
    let initializations = Arc::new(AtomicUsize::new(0));
    let (pipeline, metadata, calls, _, observed_results, _, observed_contexts) =
        setup_mcp_pipeline_counting(&root, ScriptedMcpBehavior::ImageResult, initializations);
    let mut execution = mcp_graph_request(&pipeline, metadata);
    execution.provider.maximum_tool_output_bytes = 64 * 1024;
    let maximum_bytes = execution.provider.maximum_tool_output_bytes;
    let expected_png = mcp_test_image_base64();
    assert!(expected_png.len() > maximum_bytes);
    let result = pipeline.execute(execution.clone()).unwrap();
    assert_eq!(
        result.status,
        WorkflowExecutionStatusV1::Succeeded,
        "{:?}",
        result.error
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let observed = observed_results.lock().unwrap();
    assert_eq!(observed.len(), 1);
    let result = &observed[0]["result"];
    let text = serde_json::to_string(&observed[0]).unwrap();
    assert!(
        !text.contains(&expected_png[..expected_png.len().min(1024)]),
        "base64 image data must never reach the model-facing result"
    );
    assert!(
        observed[0].get("aworkitOutput").is_none(),
        "storing the image must keep the whole result below the tool-output bound"
    );
    assert_eq!(result["content"][0]["text"], "Chart attached.");
    let block = &result["content"][1];
    assert_eq!(block["type"], "image");
    assert_eq!(block["omitted"], Value::Null);
    let attachment = &block["attachment"];
    let id = attachment["id"].as_str().expect("attachment id");
    assert_eq!(id.len(), 64);
    assert_eq!(block["artifactId"], id);
    assert!(block.get("data").is_none());
    assert!(
        root.path().join("images").join(id).is_file(),
        "the image must be stored in the profile image store"
    );

    let contexts = observed_contexts.lock().unwrap();
    let image_context = contexts
        .iter()
        .flat_map(|contexts| contexts.as_array().into_iter().flatten())
        .find(|message| {
            message["content"]
                .as_str()
                .is_some_and(|content| content.contains("Image output from tool call call.echo"))
        })
        .expect("the vision model receives the image after the tool exchange");
    assert_eq!(image_context["images"][0]["id"], id);
    assert!(
        image_context["images"][0]["data"]
            .as_str()
            .is_some_and(|data| !data.is_empty()),
        "the dispatch copy carries image bytes, never the durable transcript"
    );

    let record = pipeline
        .records
        .execution(&execution.request_id)
        .unwrap()
        .expect("durable execution record");
    let serialized = serde_json::to_string(&record).unwrap();
    assert!(
        !serialized.contains(&expected_png[..expected_png.len().min(1024)]),
        "durable execution history must not contain image base64"
    );
}

#[test]
fn invalid_mcp_image_becomes_a_placeholder_without_truncating_the_result() {
    let root = TempDir::new().unwrap();
    let initializations = Arc::new(AtomicUsize::new(0));
    let (pipeline, metadata, calls, _, observed_results, _, observed_contexts) =
        setup_mcp_pipeline_counting(&root, ScriptedMcpBehavior::ImagePlaceholder, initializations);
    let execution = mcp_graph_request(&pipeline, metadata);
    let result = pipeline.execute(execution.clone()).unwrap();
    assert_eq!(result.status, WorkflowExecutionStatusV1::Succeeded);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let observed = observed_results.lock().unwrap();
    let encoded = serde_json::to_string(&observed[0]).unwrap();
    assert!(!encoded.contains("not-base64!!"));
    assert!(observed[0].get("aworkitOutput").is_none());
    assert_eq!(observed[0]["result"]["content"][0]["text"], "Bad image attached.");
    let block = &observed[0]["result"]["content"][1];
    assert_eq!(block["omitted"], true);
    assert!(
        block["reason"]
            .as_str()
            .is_some_and(|reason| reason.starts_with("image omitted:"))
    );
    assert!(block.get("data").is_none());
    assert!(block.get("attachment").is_none());
    assert!(
        observed_contexts
            .lock()
            .unwrap()
            .iter()
            .all(|contexts| contexts.as_array().is_none_or(|items| items
                .iter()
                .all(|message| message["images"].as_array().is_none_or(Vec::is_empty))))
    );
    let record = pipeline
        .records
        .execution(&execution.request_id)
        .unwrap()
        .expect("durable execution record");
    assert!(!serde_json::to_string(&record).unwrap().contains("not-base64!!"));
}

#[test]
fn server_error_remains_a_failed_tool_call_after_projection() {
    let root = TempDir::new().unwrap();
    let (pipeline, metadata, calls, _, results) =
        setup_mcp_pipeline(&root, ScriptedMcpBehavior::ToolError);
    let result = pipeline
        .execute(mcp_graph_request(&pipeline, metadata))
        .unwrap();
    assert_eq!(result.status, WorkflowExecutionStatusV1::Succeeded);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(result.tool_activity[0].status, "failed");
    assert_eq!(results.lock().unwrap()[0]["result"]["isError"], true);
}
