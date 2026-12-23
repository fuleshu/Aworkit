//! Text-only graph nodes and bounded correction of structured model responses.

use super::*;
use crate::runtime::output_contract::{
    MAXIMUM_CONTRACT_REPAIR_ATTEMPTS, ModelCallOutputContractV1,
};
use crate::runtime::plan_contract::{parse_plan_output_v1, plan_output_instructions_v1};

impl PassMachine<'_> {
    /// Keep both model attempts in the normal evidence, cancellation and budget path.
    /// Only validated structured JSON is allowed to reach downstream nodes.
    pub(super) fn run_model_call(
        &mut self,
        node: &CompiledGraphNodeV1,
        cancellation: &CancellationToken,
    ) -> Result<Value, String> {
        let instructions = node
            .configuration
            .get("instructions")
            .and_then(Value::as_str)
            .unwrap_or("");
        let contract = ModelCallOutputContractV1::from_configuration(
            node.configuration.get("outputContract"),
        )
        .map_err(|error| {
            format!(
                "model_call node '{}' has an invalid outputContract: {error}",
                node.id
            )
        })?;
        let is_plan = matches!(contract, Some(ModelCallOutputContractV1::Plan));
        let schema_contract = match &contract {
            Some(ModelCallOutputContractV1::JsonSchema(contract)) => Some(contract),
            _ => None,
        };
        let fresh = context::fresh_context(node);
        let mut messages = Vec::new();
        if let Some(notice) = context::capability_notice(node) {
            messages.push(WorkflowMessageV1 {
                images: Vec::new(),
                role: "system".into(),
                content: notice,
            });
        }
        if !instructions.trim().is_empty() {
            messages.push(WorkflowMessageV1 {
                images: Vec::new(),
                role: "system".into(),
                content: instructions.to_owned(),
            });
        }
        if !fresh
            && let Some(project) = self.tool_authority.project_context()
        {
            messages.push(context::project_message(project));
        }
        if is_plan {
            messages.push(WorkflowMessageV1 {
                images: Vec::new(),
                role: "system".into(),
                content: context::planning_tools(self.compiled, &node.id),
            });
            messages.push(WorkflowMessageV1 {
                images: Vec::new(),
                role: "system".into(),
                content: plan_output_instructions_v1(),
            });
        }
        if let Some(contract) = schema_contract {
            messages.push(WorkflowMessageV1 {
                images: Vec::new(),
                role: "system".into(),
                content: contract.instructions(),
            });
        }
        let upstream = self.incoming_value(&node.id);
        if fresh {
            messages.push(context::fresh_model_call_message(&upstream));
        } else {
            messages.push(WorkflowMessageV1 {
                images: self
                    .conversation
                    .iter()
                    .flat_map(|message| message.images.clone())
                    .collect(),
                role: "user".into(),
                content: value_text(&upstream),
            });
        }
        if !fresh
            && self.steered_node.as_deref() == Some(node.id.as_str())
            && let Some(message) = self
                .conversation
                .last()
                .filter(|message| message.role == "user")
        {
            messages.push(message.clone());
        }
        let messages = context::merge_system_messages(messages);
        let (model_binding_id, model_version_hash) = self.model_route_for(node);
        let plan = ModelResolutionPlanV1 {
            candidates: vec![ModelCandidateV1 {
                binding_id: model_binding_id,
                version_hash: model_version_hash,
            }],
            maximum_input_bytes: MAXIMUM_MODEL_CALL_INPUT_BYTES,
            maximum_output_bytes: MAXIMUM_NODE_OUTPUT_BYTES,
        };
        let parameters = node_model_parameters(&node.configuration);
        let mut correction_notice: Option<String> = None;
        let mut repairs_used: u32 = 0;
        loop {
            let evidence = self
                .execute_text_turn(
                    &instruction_agent_outer(
                        self.outer_invocation_id,
                        node,
                        false,
                        self.active_iteration(),
                    ),
                    &plan,
                    ModelRequestV1 {
                        input: json!({"messages": messages}),
                        parameters: parameters.clone(),
                    },
                    None,
                    &[],
                    correction_notice.as_deref(),
                    fresh,
                    cancellation,
                )
                .map_err(|error| format!("model_call node '{}' failed: {error}", node.id))?;
            let turn = project_model_events(&evidence.events);
            // Surrounding whitespace is not part of the answer. A provider that
            // separates its answer from its reasoning with a blank line would
            // otherwise hand "\n\nSIMPLE" to a condition comparing "SIMPLE",
            // which is exactly how a Triage Router sent a simple request down
            // its tool-enabled branch. Agent nodes carry their trimmed answer.
            let text = turn.assistant_text.trim().to_owned();
            self.input_units = self.input_units.saturating_add(turn.input_tokens);
            self.output_units = self.output_units.saturating_add(turn.output_tokens);
            self.cache_units.add(turn.cache);
            if text.is_empty() && schema_contract.is_none() {
                return Err(format!(
                    "model_call node '{}' returned no assistant text",
                    node.id
                ));
            }
            if !is_plan && schema_contract.is_none() {
                return Ok(Value::String(text));
            }
            if is_plan {
                match parse_plan_output_v1(&text) {
                    Ok(output) => return Ok(output),
                    Err(error) if correction_notice.is_none() => {
                        // Retry notices survive restoration of the first attempt's
                        // context checkpoint; appended input messages do not.
                        correction_notice = Some(format!(
                            "Your previous Plan response failed validation: {error}. \
                             Generate the plan for the original request again in the required format. {}",
                            plan_output_instructions_v1()
                        ));
                    }
                    Err(error) => {
                        return Err(format!(
                            "model_call node '{}' violated its plan output contract: {error}",
                            node.id
                        ));
                    }
                }
                continue;
            }
            let contract = schema_contract.expect("json_schema contract present");
            match contract.parse_output(&text) {
                Ok(value) => return Ok(value),
                Err(error) if repairs_used < MAXIMUM_CONTRACT_REPAIR_ATTEMPTS => {
                    repairs_used = repairs_used.saturating_add(1);
                    correction_notice = Some(contract.repair_notice(&error));
                }
                Err(error) => {
                    return Err(format!(
                        "model_call node '{}' {}",
                        node.id,
                        contract.exhausted_message(&error)
                    ));
                }
            }
        }
    }
}
