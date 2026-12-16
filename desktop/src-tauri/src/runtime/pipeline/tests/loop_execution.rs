//! End-to-end freezing and execution of workflows containing declared `loop` nodes.
use super::*;
use aworkit_workflow_worker::plan::ExecutionPlanV1;

struct SequenceProviderFactory {
    outputs: Arc<Mutex<Vec<String>>>,
    calls: Arc<AtomicUsize>,
}

struct SequenceProvider {
    binding: String,
    version: String,
    outputs: Arc<Mutex<Vec<String>>>,
    calls: Arc<AtomicUsize>,
}

impl ProviderFactoryV1 for SequenceProviderFactory {
    fn create(
        &self,
        descriptor: &CapabilityDescriptor,
        _provider: &StoredProviderBindingV1,
        _api_key: Option<Zeroizing<String>>,
    ) -> Result<Box<dyn ProviderEnginePortV1>, String> {
        Ok(Box::new(SequenceProvider {
            binding: descriptor.capability_id.clone(),
            version: descriptor.version_hash.clone(),
            outputs: self.outputs.clone(),
            calls: self.calls.clone(),
        }))
    }
}

impl ProviderEnginePortV1 for SequenceProvider {
    fn binding_id(&self) -> &str {
        &self.binding
    }

    fn version_hash(&self) -> &str {
        &self.version
    }

    fn execute(
        &self,
        _request: &ModelRequestV1,
        emit: &mut dyn FnMut(ModelEventV1) -> Result<(), ProviderError>,
    ) -> Result<ProviderAcceptanceV1, ProviderError> {
        let index = self.calls.fetch_add(1, Ordering::SeqCst);
        let outputs = self.outputs.lock().unwrap();
        let text = outputs
            .get(index)
            .or_else(|| outputs.last())
            .cloned()
            .unwrap_or_else(|| "fallback answer".to_owned());
        emit(ModelEventV1::AssistantOutput(text))?;
        emit(ModelEventV1::Usage {
            input_tokens: 10,
            output_tokens: 5,
            cache: Default::default(),
        })?;
        Ok(ProviderAcceptanceV1::Accepted)
    }
}

fn verdict_contract() -> Value {
    json!({
        "kind": "json_schema",
        "name": "judge_verdict_v1",
        "schema": {
            "type": "object",
            "required": ["verdict", "weighted_score", "hard_fails"],
            "properties": {
                "verdict": { "type": "string", "enum": ["APPROVE", "REVISE"] },
                "weighted_score": { "type": "number" },
                "hard_fails": { "type": "array", "items": { "type": "string" } }
            },
            "additionalProperties": false
        }
    })
}

fn judge_loop_workflow(maximum_iterations: Option<u32>, use_source_port: bool) -> Value {
    let mut loop_config = serde_json::Map::new();
    loop_config.insert(
        "exitCondition".into(),
        json!({
            "kind": "and",
            "operands": [
                { "kind": "eq", "path": "verdict", "value": "APPROVE" },
                { "kind": "gte", "path": "weighted_score", "value": 8.0 },
                { "kind": "length_eq", "path": "hard_fails", "value": 0 }
            ]
        }),
    );
    if let Some(maximum) = maximum_iterations {
        loop_config.insert("maximumIterations".into(), json!(maximum));
    }

    let edge = |id: &str, source: &str, target: &str, route: Option<&str>| -> Value {
        match route {
            None => json!({ "id": id, "source": source, "target": target }),
            Some(route) if use_source_port => json!({
                "id": id,
                "source": source,
                "target": target,
                "sourcePort": route
            }),
            Some(route) => json!({
                "id": id,
                "source": source,
                "target": target,
                "configuration": { "route": route }
            }),
        }
    };

    json!({
        "id": "workflow.loop.test",
        "schemaVersion": 1,
        "nodes": [
            { "id": "input.1", "label": "Input", "type": "input", "configuration": {} },
            {
                "id": "judge.initial",
                "label": "Initial judge",
                "type": "model_call",
                "configuration": {
                    "modelTierId": "tier:default",
                    "instructions": "Evaluate initial output.",
                    "freshContext": true,
                    "outputContract": verdict_contract()
                }
            },
            {
                "id": "loop.1",
                "label": "Repair loop",
                "type": "loop",
                "configuration": Value::Object(loop_config)
            },
            {
                "id": "repair.1",
                "label": "Repair step",
                "type": "model_call",
                "configuration": {
                    "modelTierId": "tier:default",
                    "instructions": "Apply judge feedback."
                }
            },
            {
                "id": "judge.repair",
                "label": "Repair judge",
                "type": "model_call",
                "configuration": {
                    "modelTierId": "tier:default",
                    "instructions": "Re-evaluate repaired output.",
                    "freshContext": true,
                    "outputContract": verdict_contract()
                }
            },
            {
                "id": "export.1",
                "label": "Export",
                "type": "model_call",
                "configuration": {
                    "modelTierId": "tier:default",
                    "instructions": "Export approved result."
                }
            },
            {
                "id": "quarantine.1",
                "label": "Quarantine",
                "type": "model_call",
                "configuration": {
                    "modelTierId": "tier:default",
                    "instructions": "Quarantine rejected result."
                }
            },
            { "id": "output.1", "label": "Output", "type": "output", "configuration": {} },
            { "id": "complete.1", "label": "Complete", "type": "completion", "configuration": {} }
        ],
        "edges": [
            edge("e1", "input.1", "judge.initial", None),
            edge("e2", "judge.initial", "loop.1", None),
            edge("e3", "loop.1", "repair.1", Some("body")),
            edge("e4", "repair.1", "judge.repair", None),
            edge("e5", "judge.repair", "loop.1", Some("feedback")),
            edge("e6", "loop.1", "export.1", Some("exit")),
            edge("e7", "loop.1", "quarantine.1", Some("fallback")),
            edge("e8", "export.1", "output.1", None),
            edge("e9", "quarantine.1", "output.1", None),
            edge("e10", "output.1", "complete.1", None)
        ]
    })
}

fn loop_pipeline(
    root: &TempDir,
    outputs: Vec<&str>,
) -> (
    WorkflowExecutionPipeline,
    CredentialMetadataV1,
    Arc<AtomicUsize>,
) {
    let (initial, credentials, metadata, _, _) = setup(root, ScriptedBehavior::Succeed);
    let events = initial.event_committer.clone();
    drop(initial);
    let calls = Arc::new(AtomicUsize::new(0));
    let factory = Arc::new(SequenceProviderFactory {
        outputs: Arc::new(Mutex::new(outputs.into_iter().map(str::to_owned).collect())),
        calls: calls.clone(),
    });
    let pipeline = WorkflowExecutionPipeline::compose(root.path(), credentials, factory)
        .unwrap()
        .with_chat_events(events);
    (pipeline, metadata, calls)
}

#[test]
fn loop_workflow_freezes_valid_worker_plan_and_exits_after_repair_iteration() {
    let root = TempDir::new().expect("temporary directory");
    let (pipeline, metadata, calls) = loop_pipeline(
        &root,
        vec![
            r#"{"verdict":"REVISE","weighted_score":7.2,"hard_fails":["safe_zone"]}"#,
            "repaired draft",
            r#"{"verdict":"APPROVE","weighted_score":9.1,"hard_fails":[]}"#,
            "final approved export",
        ],
    );
    let mut request = graph_request(metadata);
    request.workflow_snapshot = judge_loop_workflow(Some(2), false);
    request.budget.turns = 10;
    request.budget.attempts = 10;
    request.budget.actions = 10;

    let result = pipeline.execute(request.clone()).expect("loop graph pass");
    assert_eq!(result.status, WorkflowExecutionStatusV1::Succeeded);
    assert_eq!(
        result.assistant_text.as_deref(),
        Some("final approved export")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    assert!(
        result
            .node_activity
            .iter()
            .any(|activity| activity.node_id == "export.1" && activity.status == "completed")
    );
    assert!(
        result
            .node_activity
            .iter()
            .any(|activity| activity.node_id == "quarantine.1" && activity.status == "skipped")
    );
    assert!(
        !result
            .node_activity
            .iter()
            .any(|activity| activity.node_id == "quarantine.1" && activity.status == "completed")
    );

    let prepared = pipeline
        .records
        .execution(&request.request_id)
        .expect("read execution record")
        .expect("prepared execution record");
    assert_eq!(prepared.snapshot.loop_descriptors.len(), 1);
    let descriptor = &prepared.snapshot.loop_descriptors[0];
    assert_eq!(descriptor.loop_id.as_str(), "loop.1");
    assert_eq!(descriptor.maximum_iterations, 2);
    assert_eq!(descriptor.body_entry.as_str(), "loop.1");
    assert_eq!(descriptor.body_exit.as_str(), "judge.repair");
    let feedback = prepared
        .snapshot
        .transitions
        .iter()
        .find(|transition| transition.transition_id.as_str() == "e5")
        .expect("feedback transition");
    assert_eq!(
        feedback.declared_loop_id.as_ref().map(StableId::as_str),
        Some("loop.1")
    );
    let snapshot_hash = prepared.snapshot.snapshot_hash.clone();
    ExecutionPlanV1::compile(prepared.snapshot, &snapshot_hash)
        .expect("frozen loop snapshot compiles under ExecutionPlanV1");
}

#[test]
fn loop_workflow_routes_to_fallback_when_maximum_iterations_is_exhausted() {
    let root = TempDir::new().expect("temporary directory");
    let (pipeline, metadata, calls) = loop_pipeline(
        &root,
        vec![
            r#"{"verdict":"REVISE","weighted_score":6.0,"hard_fails":["audio"]}"#,
            "repair attempt 1",
            r#"{"verdict":"REVISE","weighted_score":6.5,"hard_fails":["audio"]}"#,
            "repair attempt 2",
            r#"{"verdict":"REVISE","weighted_score":7.0,"hard_fails":["audio"]}"#,
            "quarantined campaign",
        ],
    );
    let mut request = graph_request(metadata);
    request.workflow_snapshot = judge_loop_workflow(Some(2), false);
    request.budget.turns = 12;
    request.budget.attempts = 12;
    request.budget.actions = 12;

    let result = pipeline.execute(request).expect("loop fallback pass");
    assert_eq!(result.status, WorkflowExecutionStatusV1::Succeeded);
    assert_eq!(
        result.assistant_text.as_deref(),
        Some("quarantined campaign")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 6);
    assert!(
        result
            .node_activity
            .iter()
            .any(|activity| activity.node_id == "quarantine.1" && activity.status == "completed")
    );
    assert!(
        result
            .node_activity
            .iter()
            .any(|activity| activity.node_id == "export.1" && activity.status == "skipped")
    );
    assert!(
        !result
            .node_activity
            .iter()
            .any(|activity| activity.node_id == "export.1" && activity.status == "completed")
    );
}

#[test]
fn loop_workflow_supports_source_port_routes_and_unbounded_loop_freeze() {
    let root = TempDir::new().expect("temporary directory");
    let (pipeline, metadata, calls) = loop_pipeline(
        &root,
        vec![
            r#"{"verdict":"APPROVE","weighted_score":9.5,"hard_fails":[]}"#,
            "approved on first pass",
        ],
    );
    let mut request = graph_request(metadata);
    request.workflow_snapshot = judge_loop_workflow(None, true);
    request.budget.turns = 6;
    request.budget.attempts = 6;
    request.budget.actions = 6;

    let result = pipeline
        .execute(request.clone())
        .expect("sourcePort unbounded loop pass");
    assert_eq!(result.status, WorkflowExecutionStatusV1::Succeeded);
    assert_eq!(
        result.assistant_text.as_deref(),
        Some("approved on first pass")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    let prepared = pipeline
        .records
        .execution(&request.request_id)
        .expect("read execution record")
        .expect("prepared execution record");
    assert_eq!(prepared.snapshot.loop_descriptors.len(), 1);
    assert_eq!(
        prepared.snapshot.loop_descriptors[0].maximum_iterations,
        u32::MAX
    );
    let snapshot_hash = prepared.snapshot.snapshot_hash.clone();
    ExecutionPlanV1::compile(prepared.snapshot, &snapshot_hash)
        .expect("unbounded sourcePort loop snapshot compiles under ExecutionPlanV1");
}
