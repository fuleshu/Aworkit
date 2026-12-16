use super::*;
use aworkit_capability_host::{
    ModelEventV1, ModelRequestV1, ModelToolContextV1, ModelToolEventV1, ProviderAcceptanceV1,
    ProviderEnginePortV1,
};
use crate::runtime::output_contract::{
    JsonSchemaContractV1, parse_json_schema_contract,
};
use serde_json::json;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const TEXT: &str = "I can see Adashi in my tool list. Let me check its project context.";

fn call(id: &str) -> ModelToolCallV1 {
    ModelToolCallV1 {
        call_id: id.into(),
        provider_call_id: Some(id.into()),
        capability_id: format!("tool.{id}"),
        name: id.into(),
        arguments: json!({}),
        provider_context: None,
    }
}

fn request(id: &StableId) -> ModelToolLoopRequestV1<'_> {
    ModelToolLoopRequestV1 {
        agent_context: None,
        outer_invocation_id: id,
        input: json!("Can you see Adashi?"),
        initial_context: Vec::new(),
        initial_exchanges: Vec::new(),
        parameters: BTreeMap::new(),
        definitions: ["read", "shell", "adashi"]
            .into_iter()
            .map(|id| ModelToolDefinitionV1 {
                capability_id: format!("tool.{id}"),
                name: id.into(),
                description: id.into(),
                input_schema: json!({"type":"object"}),
            })
            .collect(),
        binding_id: "model".into(),
        binding_version_hash: "v1".into(),
        maximum_input_bytes: 1_000_000,
        maximum_output_bytes: 1_000_000,
        maximum_tool_output_bytes: 4096,
        maximum_timeout_recoveries: 0,
        output_contract: None,
    }
}

struct Provider(Arc<Mutex<Vec<ModelToolRequestV1>>>);
impl ProviderEnginePortV1 for Provider {
    fn binding_id(&self) -> &str {
        "model"
    }
    fn version_hash(&self) -> &str {
        "v1"
    }
    fn execute(
        &self,
        _: &ModelRequestV1,
        _: &mut dyn FnMut(ModelEventV1) -> Result<(), ProviderError>,
    ) -> Result<ProviderAcceptanceV1, ProviderError> {
        unreachable!()
    }
    fn execute_tool_turn_cancellable(
        &self,
        request: &ModelToolRequestV1,
        _: &CancellationToken,
        emit: &mut dyn FnMut(ModelToolEventV1) -> Result<(), ProviderError>,
    ) -> Result<ProviderAcceptanceV1, ProviderError> {
        self.0.lock().unwrap().push(request.clone());
        if request.exchanges.is_empty() {
            emit(ModelToolEventV1::AssistantOutput { text: TEXT.into() })?;
            for id in ["read", "shell", "adashi"] {
                emit(ModelToolEventV1::ToolCall { call: call(id) })?;
            }
        } else {
            emit(ModelToolEventV1::AssistantOutput {
                text: "Adashi remains available.".into(),
            })?;
        }
        emit(ModelToolEventV1::Usage {
            input_tokens: 10,
            output_tokens: 10,
            cache: Default::default(),
        })?;
        Ok(ProviderAcceptanceV1::Accepted)
    }
}

#[derive(Default)]
struct Authority {
    invoked: Mutex<Vec<String>>,
    resolved: Mutex<Vec<String>>,
    committed: Mutex<Vec<ModelToolExchangeV1>>,
    second_approval: bool,
    unresolved_jobs: bool,
    cleanup_requested: Mutex<bool>,
}
fn settled(call: &ModelToolCallV1, approved: bool) -> SettledModelToolCallV1 {
    SettledModelToolCallV1 {
        result: ModelToolResultV1 {
            images: Vec::new(),
            call_id: call.call_id.clone(),
            content: if approved {
                json!({"project":"Aworkit"})
            } else {
                json!({"error":"user_rejected","detail":"Do not run shell commands."})
            },
            is_error: !approved,
        },
        activity: WorkflowToolActivityV1 {
            call_id: call.call_id.clone(),
            invocation_id: StableId::parse(format!("invoke.{}", call.call_id)).unwrap(),
            capability_id: call.capability_id.clone(),
            path: String::new(),
            status: "completed".into(),
            summary: String::new(),
            outcome_hash: String::new(),
            replayed: false,
        },
    }
}
impl ModelToolInvocationPortV1 for Authority {
    fn outstanding_jobs(&self) -> Result<Option<String>, String> {
        Ok(self
            .unresolved_jobs
            .then(|| "Before finishing, collect job.test".into()))
    }
    fn stop_unkept_jobs(&self) {
        *self.cleanup_requested.lock().unwrap() = true;
    }
    fn invoke(
        &self,
        _: &StableId,
        _: u32,
        call: &ModelToolCallV1,
        _: &CancellationToken,
    ) -> Result<SettledModelToolCallV1, String> {
        Ok(settled(call, true))
    }
    fn invoke_extended(
        &self,
        _: &StableId,
        _: u32,
        call: &ModelToolCallV1,
        _: &CancellationToken,
    ) -> Result<ToolInvokeV1, String> {
        self.invoked.lock().unwrap().push(call.call_id.clone());
        if call.call_id == "shell" || self.second_approval && call.call_id == "adashi" {
            Ok(ToolInvokeV1::Approval(ToolApprovalChallengeV1 {
                filesystem: None,
                project_scope: None,
                decision_id: format!("decision.{}", call.call_id),
                invocation_id: format!("invoke.{}", call.call_id),
                nonce: "nonce.test".into(),
                expires_epoch_millis: 10000,
                capability_id: call.capability_id.clone(),
                call_id: call.call_id.clone(),
                title: "Review".into(),
                summary: "Review".into(),
                question: None,
            }))
        } else {
            Ok(ToolInvokeV1::Settled(settled(call, true)))
        }
    }
    fn resolve(
        &self,
        _: &StableId,
        _: u32,
        call: &ModelToolCallV1,
        response: &ApprovalResponseV1,
        _: &CancellationToken,
    ) -> Result<SettledModelToolCallV1, String> {
        self.resolved.lock().unwrap().push(call.call_id.clone());
        Ok(settled(call, response.approved))
    }
    fn commit_exchange(
        &self,
        _: &StableId,
        _: u32,
        exchange: &ModelToolExchangeV1,
    ) -> Result<(), String> {
        self.committed.lock().unwrap().push(exchange.clone());
        Ok(())
    }
}

fn pending(run: ModelToolLoopRunV1) -> ModelToolLoopPendingV1 {
    let ModelToolLoopRunV1::Suspended { pending, .. } = run else {
        panic!("expected approval")
    };
    // Exercise the exact checkpoint serialization used across process restart.
    serde_json::from_slice(&serde_json::to_vec(&pending).unwrap()).unwrap()
}

#[test]
fn approval_and_denial_keep_text_completed_results_and_every_requested_call() {
    for approved in [true, false] {
        let observed = Arc::new(Mutex::new(Vec::new()));
        let gateway = FrozenModelGateway::new(vec![Box::new(Provider(observed.clone()))]);
        let authority = Authority::default();
        let id = StableId::parse("outer.test").unwrap();
        let cancellation = CancellationToken::default();
        let checkpoint = pending(
            execute_model_tool_loop_approval_v1(&gateway, request(&id), &authority, &cancellation)
                .unwrap(),
        );
        let ModelToolLoopRunV1::Completed(outcome) = resume_model_tool_loop_v1(
            &gateway,
            request(&id),
            &authority,
            &checkpoint,
            approved,
            1,
            &cancellation,
        )
        .unwrap() else {
            panic!("expected completion")
        };
        let turns = observed.lock().unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(
            turns[0].tools, turns[1].tools,
            "A denial must not remove MCP definitions"
        );
        let exchange = &turns[1].exchanges[0];
        assert_eq!(
            exchange.assistant_content[0],
            ModelAssistantContentV1::Text { text: TEXT.into() }
        );
        assert_eq!(
            exchange
                .results
                .iter()
                .map(|r| r.call_id.as_str())
                .collect::<Vec<_>>(),
            vec!["read", "shell", "adashi"]
        );
        assert_eq!(exchange.results[0].content, json!({"project":"Aworkit"}));
        assert_eq!(exchange.results[1].is_error, !approved);
        if !approved {
            assert_eq!(
                exchange.results[2].content["error"],
                "not_executed_after_denial"
            );
        }
        assert_eq!(
            *authority.invoked.lock().unwrap(),
            if approved {
                vec!["read", "shell", "adashi"]
            } else {
                vec!["read", "shell"]
            }
        );
        assert_eq!(*authority.resolved.lock().unwrap(), vec!["shell"]);
        assert_eq!(outcome.settled_tool_calls, if approved { 3 } else { 2 });
        assert_eq!(authority.committed.lock().unwrap().len(), 1);
    }
}

#[test]
fn another_approval_in_the_same_response_does_not_replay_model_or_completed_calls() {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let gateway = FrozenModelGateway::new(vec![Box::new(Provider(observed.clone()))]);
    let authority = Authority {
        second_approval: true,
        ..Default::default()
    };
    let id = StableId::parse("outer.test").unwrap();
    let cancellation = CancellationToken::default();
    let first = pending(
        execute_model_tool_loop_approval_v1(&gateway, request(&id), &authority, &cancellation)
            .unwrap(),
    );
    let second = pending(
        resume_model_tool_loop_v1(
            &gateway,
            request(&id),
            &authority,
            &first,
            true,
            1,
            &cancellation,
        )
        .unwrap(),
    );
    assert_eq!(observed.lock().unwrap().len(), 1);
    assert_eq!(second.call.call_id, "adashi");
    assert_eq!(second.pending_exchange.as_ref().unwrap().results.len(), 2);
    let ModelToolLoopRunV1::Completed(outcome) = resume_model_tool_loop_v1(
        &gateway,
        request(&id),
        &authority,
        &second,
        true,
        2,
        &cancellation,
    )
    .unwrap() else {
        panic!("expected completion")
    };
    assert_eq!(outcome.exchanges[0].assistant_content.len(), 4);
    assert_eq!(outcome.exchanges[0].results.len(), 3);
    assert_eq!(outcome.settled_tool_calls, 3);
    assert_eq!(observed.lock().unwrap().len(), 2);
    assert_eq!(
        *authority.invoked.lock().unwrap(),
        vec!["read", "shell", "adashi"]
    );
    assert_eq!(*authority.resolved.lock().unwrap(), vec!["shell", "adashi"]);
}

#[test]
fn older_single_call_checkpoints_still_resume() {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let gateway = FrozenModelGateway::new(vec![Box::new(Provider(observed))]);
    let authority = Authority::default();
    let id = StableId::parse("outer.test").unwrap();
    let cancellation = CancellationToken::default();
    let mut checkpoint = pending(
        execute_model_tool_loop_approval_v1(&gateway, request(&id), &authority, &cancellation)
            .unwrap(),
    );
    checkpoint.pending_exchange = None;
    assert!(
        resume_pending_turn(
            &request(&id),
            &authority,
            &mut checkpoint,
            false,
            1,
            &cancellation
        )
        .unwrap()
    );
    assert_eq!(checkpoint.exchanges[0].results.len(), 1);
    assert_eq!(checkpoint.exchanges[0].results[0].call_id, "shell");
}

fn request_with_job_controls(id: &StableId) -> ModelToolLoopRequestV1<'_> {
    let mut req = request(id);
    req.definitions.push(ModelToolDefinitionV1 {
        capability_id: "tool.job.output".into(),
        name: "job_output".into(),
        description: "job_output".into(),
        input_schema: json!({"type":"object"}),
    });
    req
}

#[test]
fn completion_guard_survives_approval_resume_and_stops_unkept_jobs_without_ending_the_node() {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let gateway = FrozenModelGateway::new(vec![Box::new(Provider(observed.clone()))]);
    let authority = Authority {
        unresolved_jobs: true,
        ..Default::default()
    };
    let id = StableId::parse("outer.job-resume").unwrap();
    let cancellation = CancellationToken::default();
    let checkpoint = pending(
        execute_model_tool_loop_approval_v1(
            &gateway,
            request_with_job_controls(&id),
            &authority,
            &cancellation,
        )
        .unwrap(),
    );
    // The barrier asks repeatedly and then stops the unkept jobs. It never ends
    // the node: the model's answer stands after cleanup.
    let run = resume_model_tool_loop_v1(
        &gateway,
        request_with_job_controls(&id),
        &authority,
        &checkpoint,
        true,
        1,
        &cancellation,
    )
    .expect("the completion barrier never ends the node");
    let ModelToolLoopRunV1::Completed(outcome) = run else {
        panic!("expected completion after the barrier gave up asking")
    };
    assert_eq!(outcome.assistant_text, "Adashi remains available.");
    assert!(*authority.cleanup_requested.lock().unwrap());
    assert_eq!(observed.lock().unwrap().len(), 6);
    assert_eq!(authority.committed.lock().unwrap().len(), 5);
    assert!(
        observed
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .retry_notice
            .as_ref()
            .unwrap()
            .contains("job.test")
    );
}

#[test]
fn legacy_loop_stops_unkept_jobs_without_ending_the_node() {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let gateway = FrozenModelGateway::new(vec![Box::new(Provider(observed))]);
    let authority = Authority {
        unresolved_jobs: true,
        ..Default::default()
    };
    let id = StableId::parse("outer.job-legacy").unwrap();
    // Repeated refusal stops the unkept jobs and lets the answer stand; it is
    // never a node failure.
    let outcome = execute_model_tool_loop_v1(
        &gateway,
        request_with_job_controls(&id),
        &authority,
        &CancellationToken::default(),
    )
    .expect("the completion barrier never ends the node");
    assert_eq!(outcome.assistant_text, "Adashi remains available.");
    assert!(*authority.cleanup_requested.lock().unwrap());
}

#[test]
fn completion_guard_does_not_trap_nodes_without_job_control_tools() {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let gateway = FrozenModelGateway::new(vec![Box::new(Provider(observed.clone()))]);
    let authority = Authority {
        unresolved_jobs: true,
        ..Default::default()
    };
    let id = StableId::parse("outer.job-no-controls").unwrap();
    // Node has no `tool.job.*` declarations, so it cannot resolve jobs owned by
    // another node and must finish cleanly without deferring in a loop.
    let outcome = execute_model_tool_loop_v1(
        &gateway,
        request(&id),
        &authority,
        &CancellationToken::default(),
    )
    .expect("node without job tools completes immediately");
    assert_eq!(outcome.assistant_text, "Adashi remains available.");
    assert!(!*authority.cleanup_requested.lock().unwrap());
    assert_eq!(observed.lock().unwrap().len(), 2);
}


fn contract() -> JsonSchemaContractV1 {
    parse_json_schema_contract(&json!({
        "kind": "json_schema",
        "name": "judge_verdict",
        "schema": {
            "type": "object",
            "properties": {
                "overallScore": {"type": "number", "minimum": 0, "maximum": 100},
                "hardVetoes": {"type": "array", "items": {"type": "string"}}
            },
            "required": ["overallScore", "hardVetoes"],
            "additionalProperties": false
        }
    }))
    .expect("valid contract")
}

fn contract_request<'a>(
    id: &'a StableId,
    output_contract: Option<JsonSchemaContractV1>,
) -> ModelToolLoopRequestV1<'a> {
    let mut request = request(id);
    request.output_contract = output_contract;
    request
}

enum ScriptedTurn {
    Final(&'static str),
    Call(ModelToolCallV1),
}

struct ScriptedProvider {
    observed: Arc<Mutex<Vec<ModelToolRequestV1>>>,
    turns: Arc<Mutex<VecDeque<ScriptedTurn>>>,
}

impl ScriptedProvider {
    fn new(
        observed: Arc<Mutex<Vec<ModelToolRequestV1>>>,
        turns: Vec<ScriptedTurn>,
    ) -> Self {
        Self {
            observed,
            turns: Arc::new(Mutex::new(turns.into())),
        }
    }
}

impl ProviderEnginePortV1 for ScriptedProvider {
    fn binding_id(&self) -> &str {
        "model"
    }

    fn version_hash(&self) -> &str {
        "v1"
    }

    fn execute(
        &self,
        _: &ModelRequestV1,
        _: &mut dyn FnMut(ModelEventV1) -> Result<(), ProviderError>,
    ) -> Result<ProviderAcceptanceV1, ProviderError> {
        unreachable!()
    }

    fn execute_tool_turn_cancellable(
        &self,
        request: &ModelToolRequestV1,
        _: &CancellationToken,
        emit: &mut dyn FnMut(ModelToolEventV1) -> Result<(), ProviderError>,
    ) -> Result<ProviderAcceptanceV1, ProviderError> {
        self.observed.lock().unwrap().push(request.clone());
        let turn = self
            .turns
            .lock()
            .unwrap()
            .pop_front()
            .expect("scripted provider turn");
        match turn {
            ScriptedTurn::Final(text) => {
                emit(ModelToolEventV1::AssistantOutput { text: text.into() })?;
            }
            ScriptedTurn::Call(call) => {
                emit(ModelToolEventV1::ToolCall { call })?;
            }
        }
        emit(ModelToolEventV1::Usage {
            input_tokens: 10,
            output_tokens: 10,
            cache: Default::default(),
        })?;
        Ok(ProviderAcceptanceV1::Accepted)
    }
}

#[test]
fn tool_capable_agent_repairs_invalid_contract_answer_and_succeeds() {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let gateway = FrozenModelGateway::new(vec![Box::new(ScriptedProvider::new(
        observed.clone(),
        vec![
            ScriptedTurn::Final(r#"{"overallScore": "high", "hardVetoes": []}"#),
            ScriptedTurn::Final(r#"{"overallScore": 90, "hardVetoes": []}"#),
        ],
    ))]);
    let authority = Authority::default();
    let id = StableId::parse("outer.contract-repair").unwrap();
    let cancellation = CancellationToken::default();
    let outcome = execute_model_tool_loop_approval_v1(
        &gateway,
        contract_request(&id, Some(contract())),
        &authority,
        &cancellation,
    )
    .expect("repair should complete")
    .into_completed();
    assert_eq!(outcome.assistant_text, r#"{"overallScore": 90, "hardVetoes": []}"#);
    let requests = observed.lock().unwrap();
    assert_eq!(requests.len(), 2, "tool definitions stay present across repair");
    assert_eq!(requests[0].tools.len(), 3);
    assert_eq!(requests[1].tools.len(), 3);
    let feedback = requests[1]
        .retry_notice
        .as_deref()
        .expect("repair validation feedback");
    assert!(feedback.contains("judge_verdict"), "{feedback}");
    assert!(feedback.contains("$.overallScore"), "{feedback}");
    // The invalid assistant answer is committed as its own turn so the model
    // sees what it said before the repair instruction.
    assert_eq!(requests[1].exchanges.len(), 1);
    assert_eq!(authority.committed.lock().unwrap().len(), 1);
}

#[test]
fn tool_capable_agent_exhausted_contract_repairs_fail_structurally() {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let gateway = FrozenModelGateway::new(vec![Box::new(ScriptedProvider::new(
        observed.clone(),
        vec![
            ScriptedTurn::Final(r#"{"overallScore": "high", "hardVetoes": []}"#),
            ScriptedTurn::Final(r#"{"overallScore": "still-high", "hardVetoes": []}"#),
            ScriptedTurn::Final(r#"{"overallScore": "high-again", "hardVetoes": []}"#),
        ],
    ))]);
    let authority = Authority::default();
    let id = StableId::parse("outer.contract-exhausted").unwrap();
    let cancellation = CancellationToken::default();
    let Err(failure) = execute_model_tool_loop_approval_v1(
        &gateway,
        contract_request(&id, Some(contract())),
        &authority,
        &cancellation,
    ) else {
        panic!("exhausted repairs must fail");
    };
    let message = failure.error.to_string();
    assert!(message.contains("judge_verdict"), "{message}");
    assert!(message.contains("$.overallScore"), "{message}");
    assert!(message.contains("repair attempt"), "{message}");
    assert!(
        matches!(failure.error, ModelToolLoopErrorV1::OutputContract(_)),
        "{:?}",
        failure.error
    );
    assert_eq!(observed.lock().unwrap().len(), 3);
}

#[test]
fn approval_resume_preserves_contract_repair_attempts() {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let gateway = FrozenModelGateway::new(vec![Box::new(ScriptedProvider::new(
        observed.clone(),
        vec![
            // Turn 1: invalid final answer spends one repair attempt.
            ScriptedTurn::Final(r#"{"overallScore": "bad", "hardVetoes": []}"#),
            // Turn 2: the shell call suspends for approval.
            ScriptedTurn::Call(call("shell")),
            // After resume the remaining repair budget is one attempt only.
            ScriptedTurn::Final(r#"{"overallScore": "bad", "hardVetoes": []}"#),
            ScriptedTurn::Final(r#"{"overallScore": "bad", "hardVetoes": []}"#),
        ],
    ))]);
    let authority = Authority::default();
    let id = StableId::parse("outer.contract-resume").unwrap();
    let cancellation = CancellationToken::default();
    let checkpoint = pending(
        execute_model_tool_loop_approval_v1(
            &gateway,
            contract_request(&id, Some(contract())),
            &authority,
            &cancellation,
        )
        .expect("approval suspension"),
    );
    assert_eq!(
        checkpoint.contract_repairs, 1,
        "the repair attempt before suspension must persist in the checkpoint"
    );
    assert_eq!(
        observed.lock().unwrap().len(),
        2,
        "the second request carries the repair feedback before its tool call suspends"
    );
    assert!(
        observed.lock().unwrap()[1]
            .retry_notice
            .as_deref()
            .is_some_and(|notice| notice.contains("judge_verdict")),
        "repair feedback reaches the model on the turn that suspends"
    );
    let Err(failure) = resume_model_tool_loop_v1(
        &gateway,
        contract_request(&id, Some(contract())),
        &authority,
        &checkpoint,
        true,
        1,
        &cancellation,
    ) else {
        panic!("the repaired budget is exhausted after the second post-resume failure");
    };
    let message = failure.error.to_string();
    assert!(message.contains("judge_verdict"), "{message}");
    assert!(message.contains("$.overallScore"), "{message}");
    assert_eq!(
        observed.lock().unwrap().len(),
        4,
        "after resume only one repair retry is allowed before failure"
    );
    assert_eq!(checkpoint.contract_repairs, 1);
}

#[derive(Default)]
struct IsolationAuthority {
    ambient_calls: Mutex<Vec<&'static str>>,
    settled_tool_calls: Mutex<u32>,
    committed: Mutex<u32>,
}

impl ModelToolInvocationPortV1 for IsolationAuthority {
    fn project_context(&self) -> Option<Value> {
        Some(json!({"name":"PROJECT-SECRET","directory":"/secret/project"}))
    }
    fn prepare_context(
        &self,
        _: &StableId,
        _: usize,
        _: &[ModelToolDefinitionV1],
        _: &CancellationToken,
    ) -> Result<Vec<ModelToolContextV1>, String> {
        self.ambient_calls.lock().unwrap().push("prepare_context");
        Ok(vec![ModelToolContextV1 {
            content: "PREPARE-CONTEXT-LEAK".into(),
            role: Some("user".into()),
            ..Default::default()
        }])
    }
    fn outstanding_jobs(&self) -> Result<Option<String>, String> {
        self.ambient_calls.lock().unwrap().push("outstanding_jobs");
        Ok(Some("AMBIENT-JOB".into()))
    }
    fn pending_delegation_reports(&self) -> Result<Option<String>, String> {
        self.ambient_calls
            .lock()
            .unwrap()
            .push("pending_delegation_reports");
        Ok(Some("AMBIENT-DELEGATION".into()))
    }
    fn revise_model_context(&self, request: &mut ModelToolRequestV1) -> Result<(), String> {
        self.ambient_calls.lock().unwrap().push("revise_model_context");
        request.context_messages.push(ModelToolContextV1 {
            content: "REVISE-CONTEXT-LEAK".into(),
            role: Some("user".into()),
            ..Default::default()
        });
        Ok(())
    }
    fn prepare_automatic_context(
        &self,
        _: &StableId,
        _: usize,
        _: &AgentContextV1,
        request: &mut ModelToolRequestV1,
        _: &CancellationToken,
    ) -> Result<(), String> {
        self.ambient_calls
            .lock()
            .unwrap()
            .push("prepare_automatic_context");
        request.context_messages.push(ModelToolContextV1 {
            content: "AUTOMATIC-CONTEXT-LEAK".into(),
            role: Some("user".into()),
            ..Default::default()
        });
        Ok(())
    }
    fn invoke(
        &self,
        _: &StableId,
        _: u32,
        call: &ModelToolCallV1,
        _: &CancellationToken,
    ) -> Result<SettledModelToolCallV1, String> {
        *self.settled_tool_calls.lock().unwrap() += 1;
        Ok(settled(call, true))
    }
    fn commit_exchange(
        &self,
        _: &StableId,
        _: u32,
        _: &ModelToolExchangeV1,
    ) -> Result<(), String> {
        *self.committed.lock().unwrap() += 1;
        Ok(())
    }
}

trait CompletedOutcome {
    fn into_completed(self) -> ModelToolLoopOutcomeV1;
}

impl CompletedOutcome for ModelToolLoopRunV1 {
    fn into_completed(self) -> ModelToolLoopOutcomeV1 {
        let ModelToolLoopRunV1::Completed(outcome) = self else {
            panic!("expected completed outcome")
        };
        outcome
    }
}

#[test]
fn fresh_context_tool_loop_keeps_only_node_input_and_declared_tools() {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let gateway = FrozenModelGateway::new(vec![Box::new(ScriptedProvider::new(
        observed.clone(),
        vec![
            ScriptedTurn::Call(call("read")),
            ScriptedTurn::Final("FRESH-TOOL-FINAL"),
        ],
    ))]);
    let authority = IsolationAuthority::default();
    let id = StableId::parse("outer.fresh-tools").unwrap();
    let cancellation = CancellationToken::default();
    let mut fresh_request = request(&id);
    fresh_request.agent_context = Some(AgentContextV1 {
        node_id: "judge.one".into(),
        tool_ids: vec!["tool.read".into(), "tool.shell".into(), "tool.adashi".into()],
        child: None,
        compaction: None,
        fresh_context: true,
    });
    fresh_request.input = json!({
        "messages": [
            {"role": "system", "content": "JUDGE-TOOL-INSTRUCTIONS"},
            {"role": "user", "content": "UPSTREAM-JSON-PAYLOAD"}
        ]
    });
    // A caller-supplied stale context must not leak into a fresh invocation.
    fresh_request.initial_context = vec![ModelToolContextV1 {
        content: "INITIAL-CONTEXT-LEAK".into(),
        role: Some("user".into()),
        ..Default::default()
    }];
    let outcome = execute_model_tool_loop_approval_v1(
        &gateway,
        fresh_request,
        &authority,
        &cancellation,
    )
    .expect("fresh tool loop")
    .into_completed();
    assert_eq!(outcome.assistant_text, "FRESH-TOOL-FINAL");
    assert_eq!(outcome.settled_tool_calls, 1);
    assert_eq!(outcome.activities.len(), 1);
    assert_eq!(outcome.activities[0].call_id, "read");
    assert_eq!(outcome.exchanges.len(), 1);
    assert_eq!(*authority.settled_tool_calls.lock().unwrap(), 1);
    assert_eq!(*authority.committed.lock().unwrap(), 1);
    assert!(
        authority.ambient_calls.lock().unwrap().is_empty(),
        "fresh context must skip prepare_context, job/delegation notices and automatic context"
    );
    let requests = observed.lock().unwrap();
    assert_eq!(requests.len(), 2);
    for (index, request) in requests.iter().enumerate() {
        assert!(
            request.context_messages.is_empty(),
            "request {index} must have no injected context messages"
        );
        assert_eq!(
            request.tools.len(),
            3,
            "declared tool definitions remain available"
        );
        assert_eq!(request.tools[0].name, "read");
        assert_eq!(request.retry_notice, None);
        let rendered = serde_json::to_string(&request.input).unwrap();
        assert!(rendered.contains("JUDGE-TOOL-INSTRUCTIONS"));
        assert!(rendered.contains("UPSTREAM-JSON-PAYLOAD"));
        for forbidden in [
            "INITIAL-CONTEXT-LEAK",
            "PREPARE-CONTEXT-LEAK",
            "REVISE-CONTEXT-LEAK",
            "AUTOMATIC-CONTEXT-LEAK",
            "AMBIENT-JOB",
            "AMBIENT-DELEGATION",
            "PROJECT-SECRET",
        ] {
            assert!(
                !rendered.contains(forbidden),
                "request {index} leaked '{forbidden}': {rendered}"
            );
        }
    }
    assert_eq!(
        requests[1].exchanges.len(),
        1,
        "the node's own tool exchange is retained across turns"
    );
    assert_eq!(requests[1].exchanges[0].results[0].call_id, "read");
}
