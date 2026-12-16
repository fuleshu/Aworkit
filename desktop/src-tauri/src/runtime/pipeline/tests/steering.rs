//! Stop resumes the interrupted graph node; completion starts a fresh pass.
use super::*;
use crate::runtime::semantic_events::{SemanticEventCommitter, SemanticEventDraft};

#[derive(Default)]
struct SteeringControl {
    stop_at: AtomicUsize,
    inputs: Mutex<Vec<Value>>,
    providers: Mutex<Vec<(StoredProviderBindingV1, bool)>>,
}
struct SteeringFactory(Arc<SteeringControl>);
struct SteeringProvider {
    binding: String,
    version: String,
    control: Arc<SteeringControl>,
}
impl ProviderFactoryV1 for SteeringFactory {
    fn create(
        &self,
        descriptor: &CapabilityDescriptor,
        provider: &StoredProviderBindingV1,
        api_key: Option<Zeroizing<String>>,
    ) -> Result<Box<dyn ProviderEnginePortV1>, String> {
        self.0.providers.lock().unwrap().push((
            provider.clone(),
            api_key
                .as_ref()
                .is_some_and(|key| key.as_str() == "replacement-test-secret"),
        ));
        Ok(Box::new(SteeringProvider {
            binding: descriptor.capability_id.clone(),
            version: descriptor.version_hash.clone(),
            control: self.0.clone(),
        }))
    }
}
impl ProviderEnginePortV1 for SteeringProvider {
    fn binding_id(&self) -> &str {
        &self.binding
    }
    fn version_hash(&self) -> &str {
        &self.version
    }
    fn execute(
        &self,
        request: &ModelRequestV1,
        emit: &mut dyn FnMut(ModelEventV1) -> Result<(), ProviderError>,
    ) -> Result<ProviderAcceptanceV1, ProviderError> {
        self.execute_cancellable(request, &CancellationToken::default(), emit)
    }
    fn execute_cancellable(
        &self,
        request: &ModelRequestV1,
        cancellation: &CancellationToken,
        emit: &mut dyn FnMut(ModelEventV1) -> Result<(), ProviderError>,
    ) -> Result<ProviderAcceptanceV1, ProviderError> {
        let index = {
            let mut inputs = self.control.inputs.lock().unwrap();
            inputs.push(request.input.clone());
            inputs.len()
        };
        if index == self.control.stop_at.load(Ordering::SeqCst) {
            cancellation.cancel();
            return Err(ProviderError::Cancelled);
        }
        emit(ModelEventV1::AssistantOutput(
            "Preserved plan and answer".into(),
        ))?;
        emit(ModelEventV1::Usage {
            input_tokens: 12,
            output_tokens: 6,
            cache: Default::default(),
        })?;
        Ok(ProviderAcceptanceV1::Accepted)
    }
}

fn record_message(events: &Arc<dyn SemanticEventCommitter>, text: &str) {
    events
        .commit(vec![SemanticEventDraft::new(
            "message.user",
            json!({"body":text}),
        )])
        .unwrap();
}

fn verify_steering(stop_at: usize, node_id: &str) {
    let root = TempDir::new().unwrap();
    let (initial, credentials, metadata, _, _) = setup(&root, ScriptedBehavior::Succeed);
    let events = initial.event_committer.clone();
    drop(initial);
    let control = Arc::new(SteeringControl::default());
    control.stop_at.store(stop_at, Ordering::SeqCst);
    let factory = Arc::new(SteeringFactory(control.clone()));
    let pipeline =
        WorkflowExecutionPipeline::compose(root.path(), credentials.clone(), factory.clone())
            .unwrap()
            .with_chat_events(events.clone());
    let first = graph_request(metadata);
    record_message(&events, &first.messages[0].content);
    let interrupted = pipeline.execute(first.clone()).unwrap();
    assert_ne!(interrupted.status, WorkflowExecutionStatusV1::Succeeded);
    assert_eq!(
        pipeline.stopped_node(&first.request_id).unwrap().as_deref(),
        Some(node_id)
    );
    let saved = pipeline
        .records
        .stopped_pass(&first.request_id)
        .unwrap()
        .unwrap();
    assert_eq!(saved.completed.contains(&"plan.1".into()), stop_at == 2);
    drop(pipeline);

    // Both the stopped pass and its frozen authority survive a new pipeline.
    let pipeline = WorkflowExecutionPipeline::compose(root.path(), credentials, factory)
        .unwrap()
        .with_chat_events(events.clone());
    let mut steer = first.clone();
    steer.request_id = stable("command.steer-one").unwrap();
    steer.steer_from_request_id = Some(first.request_id.clone());
    steer.messages.push(WorkflowMessageV1 {
        role: "user".into(),
        content: "Steer once".into(),
        images: vec![],
    });
    let mut foreign = steer.clone();
    foreign.chat_id = stable("chat.foreign").unwrap();
    assert!(pipeline.preflight(&foreign).is_err());
    let mut changed = steer.clone();
    changed.frozen_context_hash = format!("sha256:{}", "c".repeat(64));
    pipeline
        .preflight(&changed)
        .expect("stopped Chat uses saved configuration despite echoed metadata drift");
    record_message(&events, "Steer once");
    control.stop_at.store(stop_at + 1, Ordering::SeqCst);
    let interrupted_again = pipeline.execute(steer.clone()).unwrap();
    assert_eq!(
        pipeline.stopped_node(&steer.request_id).unwrap().as_deref(),
        Some(node_id)
    );
    assert_eq!(
        interrupted_again
            .node_activity
            .iter()
            .find(|a| a.status == "started")
            .unwrap()
            .node_id,
        node_id
    );

    let mut twice = steer.clone();
    twice.request_id = stable("command.steer-two").unwrap();
    twice.steer_from_request_id = Some(steer.request_id.clone());
    twice.messages.push(WorkflowMessageV1 {
        role: "user".into(),
        content: "Steer twice".into(),
        images: vec![],
    });
    record_message(&events, "Steer twice");
    let completed = pipeline.execute(twice.clone()).unwrap();
    assert_eq!(
        completed.status,
        WorkflowExecutionStatusV1::Succeeded,
        "{:?}",
        completed.error
    );
    assert_eq!(
        completed
            .node_activity
            .iter()
            .find(|a| a.status == "started")
            .unwrap()
            .node_id,
        node_id
    );
    assert_eq!(completed.snapshot_hash, interrupted.snapshot_hash);
    assert_eq!(
        completed.authority_manifest_id,
        interrupted.authority_manifest_id
    );
    assert_eq!(pipeline.stopped_node(&twice.request_id).unwrap(), None);
    assert!(pipeline.execute(twice.clone()).unwrap().replayed);
    for (offset, steering_text) in [(stop_at, "Steer once"), (stop_at + 1, "Steer twice")] {
        let inputs = control.inputs.lock().unwrap();
        let messages = inputs[offset]["messages"].as_array().unwrap();
        assert_eq!(
            messages
                .iter()
                .filter(|m| m["content"] == steering_text)
                .count(),
            1
        );
    }
    let mut follow_up = twice.clone();
    follow_up.request_id = stable("command.normal-followup").unwrap();
    follow_up.steer_from_request_id = None;
    follow_up.messages.push(WorkflowMessageV1 {
        role: "user".into(),
        content: "A new task".into(),
        images: vec![],
    });
    record_message(&events, "A new task");
    let fresh = pipeline.execute(follow_up).unwrap();
    assert_eq!(
        fresh.status,
        WorkflowExecutionStatusV1::Succeeded,
        "{:?}",
        fresh.error
    );
    assert_eq!(
        fresh
            .node_activity
            .iter()
            .filter(|a| a.status == "started")
            .map(|a| a.node_id.as_str())
            .collect::<Vec<_>>(),
        ["input.1", "plan.1", "agent.1", "output.1", "wait.1"]
    );
}

#[test]
fn stopped_agent_resumes_without_replanning_after_restart_and_repeated_stop() {
    verify_steering(2, "agent.1");
}

#[test]
fn stopped_planner_receives_steering_before_continuing_the_workflow() {
    verify_steering(1, "plan.1");
}

#[test]
fn stopped_agent_dispatches_with_the_current_provider_and_its_credential() {
    let root = TempDir::new().unwrap();
    let (initial, credentials, metadata, _, _) = setup(&root, ScriptedBehavior::Succeed);
    let events = initial.event_committer.clone();
    drop(initial);
    let switched_credential = SecretBroker::with_store(credentials.clone())
        .put_credential(
            CredentialRef(stable("credential.replacement").unwrap()),
            BTreeMap::from([(API_KEY_FIELD.into(), b"replacement-test-secret".to_vec())]),
        )
        .unwrap();
    let control = Arc::new(SteeringControl::default());
    control.stop_at.store(2, Ordering::SeqCst);
    let pipeline = WorkflowExecutionPipeline::compose(
        root.path(),
        credentials,
        Arc::new(SteeringFactory(control.clone())),
    )
    .unwrap()
    .with_chat_events(events.clone());

    let first = graph_request(metadata);
    record_message(&events, &first.messages[0].content);
    let stopped = pipeline.execute(first.clone()).unwrap();
    assert_eq!(
        pipeline.stopped_node(&first.request_id).unwrap().as_deref(),
        Some("agent.1")
    );

    let mut steer = first.clone();
    steer.request_id = stable("command.steer-provider-change").unwrap();
    steer.steer_from_request_id = Some(first.request_id.clone());
    steer.use_current_model_binding = true;
    steer.provider.kind = "xiaomi_mimo".into();
    steer.provider.base_url = "http://127.0.0.1:9877/v1".into();
    steer.provider.model = "mimo-v2.6-pro".into();
    steer.provider.credential = Some(switched_credential);
    steer.provider.request_timeout_seconds = 75;
    steer.provider.maximum_tool_output_bytes = 32 * 1024;
    steer
        .model_parameters
        .insert("enableThinking".into(), json!(false));
    steer.model_context = json!({"contextWindow":65536});
    steer.messages.push(WorkflowMessageV1 {
        role: "user".into(),
        content: "Continue on the new provider".into(),
        images: vec![],
    });
    record_message(&events, &steer.messages.last().unwrap().content);
    let resumed = pipeline.execute(steer.clone()).unwrap();
    assert_eq!(
        resumed.status,
        WorkflowExecutionStatusV1::Succeeded,
        "{:?}",
        resumed.error
    );
    assert_eq!(resumed.chat_id, stopped.chat_id);
    assert_eq!(resumed.run_id, stopped.run_id);
    assert_eq!(resumed.snapshot_hash, stopped.snapshot_hash);
    assert_eq!(resumed.model, steer.provider.model);
    assert_eq!(
        resumed
            .node_activity
            .iter()
            .find(|a| a.status == "started")
            .unwrap()
            .node_id,
        "agent.1"
    );
    {
        let providers = control.providers.lock().unwrap();
        assert_eq!(providers.len(), 2);
        assert_eq!(providers[0].0.model, first.provider.model);
        let (provider, used_replacement_key) = &providers[1];
        assert!(*used_replacement_key);
        assert_eq!(provider.kind, "xiaomi_mimo");
        assert_eq!(provider.base_url, steer.provider.base_url);
        assert_eq!(provider.request_timeout_seconds, 75);
        assert_eq!(provider.maximum_tool_output_bytes, 32 * 1024);
        assert_eq!(provider.parameters, steer.model_parameters);
        assert_eq!(provider.model_context, steer.model_context);
    }

    // A retry returns the settled pass even after Settings changes again.
    steer.provider.kind = "anthropic".into();
    steer.provider.base_url = "http://127.0.0.1:9878".into();
    steer.provider.model = "other-protocol-model".into();
    steer.provider.credential = None;
    let replay = pipeline.execute(steer.clone()).unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.model, resumed.model);
    assert_eq!(control.providers.lock().unwrap().len(), 2);

    // A fresh follow-up changes the broker capability along with the route.
    steer.request_id = stable("command.follow-up-provider-change").unwrap();
    steer.steer_from_request_id = None;
    steer.messages.last_mut().unwrap().content = "Start another pass".into();
    record_message(&events, &steer.messages.last().unwrap().content);
    let follow_up = pipeline.execute(steer.clone()).unwrap();
    assert_eq!(
        follow_up.status,
        WorkflowExecutionStatusV1::Succeeded,
        "{:?}",
        follow_up.error
    );
    assert_eq!(follow_up.model, steer.provider.model);
    assert_eq!(follow_up.snapshot_hash, stopped.snapshot_hash);
    assert_ne!(
        follow_up.authority_manifest_id,
        resumed.authority_manifest_id
    );
    let prepared = pipeline
        .records
        .execution(&steer.request_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        prepared.broker_proposal.capability_id.as_str(),
        "model.anthropic-messages"
    );
    assert!(prepared.secret.is_none());
}

#[test]
fn mid_graph_failure_preserves_live_node_checkpoint_for_resume_without_replanning() {
    struct FailSecondNodeProvider {
        binding: String,
        version: String,
        calls: Arc<AtomicUsize>,
        fail_on_call: Arc<AtomicUsize>,
    }
    struct FailSecondNodeFactory {
        calls: Arc<AtomicUsize>,
        fail_on_call: Arc<AtomicUsize>,
    }
    impl ProviderFactoryV1 for FailSecondNodeFactory {
        fn create(
            &self,
            descriptor: &CapabilityDescriptor,
            _provider: &StoredProviderBindingV1,
            _api_key: Option<Zeroizing<String>>,
        ) -> Result<Box<dyn ProviderEnginePortV1>, String> {
            Ok(Box::new(FailSecondNodeProvider {
                binding: descriptor.capability_id.clone(),
                version: descriptor.version_hash.clone(),
                calls: self.calls.clone(),
                fail_on_call: self.fail_on_call.clone(),
            }))
        }
    }
    impl ProviderEnginePortV1 for FailSecondNodeProvider {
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
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if n == self.fail_on_call.load(Ordering::SeqCst) {
                return Err(ProviderError::AcceptanceAmbiguous);
            }
            emit(ModelEventV1::AssistantOutput(format!("answer-{n}")))?;
            emit(ModelEventV1::Usage {
                input_tokens: 10,
                output_tokens: 5,
                cache: Default::default(),
            })?;
            Ok(ProviderAcceptanceV1::Accepted)
        }
    }

    let root = TempDir::new().unwrap();
    let (initial, credentials, metadata, _, _) = setup(&root, ScriptedBehavior::Succeed);
    let events = initial.event_committer.clone();
    drop(initial);
    let calls = Arc::new(AtomicUsize::new(0));
    let fail_on_call = Arc::new(AtomicUsize::new(2));
    let factory = Arc::new(FailSecondNodeFactory {
        calls: calls.clone(),
        fail_on_call: fail_on_call.clone(),
    });
    let pipeline = WorkflowExecutionPipeline::compose(root.path(), credentials, factory)
        .unwrap()
        .with_chat_events(events.clone());

    let first = graph_request(metadata);
    record_message(&events, &first.messages[0].content);
    let failed = pipeline.execute(first.clone()).unwrap();
    assert_ne!(failed.status, WorkflowExecutionStatusV1::Succeeded);
    // Live checkpoint persisted right before `agent.1` started, preserving `plan.1`.
    assert_eq!(
        pipeline.stopped_node(&first.request_id).unwrap().as_deref(),
        Some("agent.1")
    );
    let saved = pipeline
        .records
        .stopped_pass(&first.request_id)
        .unwrap()
        .unwrap();
    assert!(saved.completed.contains(&"plan.1".into()));

    // Next pass steers from the failed request and resumes directly at `agent.1`
    // without re-running `plan.1`.
    fail_on_call.store(0, Ordering::SeqCst);
    let mut resume = first.clone();
    resume.request_id = stable("command.resume-after-crash").unwrap();
    resume.steer_from_request_id = Some(first.request_id.clone());
    resume.messages.push(WorkflowMessageV1 {
        role: "user".into(),
        content: "Continue from checkpoint".into(),
        images: vec![],
    });
    record_message(&events, "Continue from checkpoint");
    let resumed = pipeline.execute(resume.clone()).unwrap();
    assert_eq!(resumed.status, WorkflowExecutionStatusV1::Succeeded);
    assert_eq!(calls.load(Ordering::SeqCst), 3, "plan.1 + failed agent.1 + resumed agent.1");
    assert!(!resumed.node_activity.iter().any(|a| a.node_id == "plan.1"));
    assert!(
        resumed
            .node_activity
            .iter()
            .any(|a| a.node_id == "agent.1" && a.status == "completed")
    );
    // Clean completion clears the live checkpoint for the finished pass.
    assert_eq!(pipeline.stopped_node(&resume.request_id).unwrap(), None);
}
