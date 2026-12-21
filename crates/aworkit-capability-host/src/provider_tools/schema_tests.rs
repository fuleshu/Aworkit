//! A tuple-schema MCP tool must stay sendable on every provider wire.
use super::{
    anthropic::anthropic_tool_request,
    gemini::gemini_tool_request,
    openai::{OpenAiRequestParametersV1, openai_tool_request},
};
use crate::{ModelToolDefinitionV1, ModelToolRequestV1};
use serde_json::json;

fn request_with_tuple_items() -> ModelToolRequestV1 {
    ModelToolRequestV1 {
        input: json!({"messages":[{"role":"user","content":"propose a haircut"}]}),
        parameters: Default::default(),
        tools: vec![ModelToolDefinitionV1 {
            capability_id: "mcp.homanoit.design_hair".to_owned(),
            name: "homanoit_humanoit_design_hair".to_owned(),
            description: "Propose a haircut design.".to_owned(),
            input_schema: json!({
                "$schema": "http://json-schema.org/draft-07/schema#",
                "type": "object",
                "properties": {
                    "design": {
                        "type": "object",
                        "properties": {
                            "ends": {
                                "type": "array",
                                "minItems": 2,
                                "maxItems": 2,
                                "additionalItems": false,
                                "items": [
                                    {"type": "number", "minimum": -850, "maximum": 850},
                                    {"type": "number", "minimum": -850, "maximum": 850}
                                ]
                            }
                        }
                    }
                }
            }),
        }],
        exchanges: Vec::new(),
        retry_notice: None,
        context_messages: Vec::new(),
    }
}

fn assert_provider_safe(schema: &serde_json::Value) {
    assert!(
        schema["properties"]["design"]["properties"]["ends"]["items"].is_object(),
        "tuple items must become a single schema object: {}",
        schema["properties"]["design"]["properties"]["ends"]["items"]
    );
    assert!(
        schema["properties"]["design"]["properties"]["ends"]
            .get("additionalItems")
            .is_none()
    );
    assert!(schema.get("$schema").is_none());
}

#[test]
fn every_provider_wire_normalizes_tuple_items() {
    let request = request_with_tuple_items();
    let openai =
        openai_tool_request("deepseek-fixture", &request, &OpenAiRequestParametersV1::default())
            .expect("OpenAI tool body");
    assert_provider_safe(&openai["tools"][0]["function"]["parameters"]);

    let anthropic =
        anthropic_tool_request("claude-fixture", 100, &request).expect("Anthropic tool body");
    assert_provider_safe(&anthropic["tools"][0]["input_schema"]);

    let gemini =
        gemini_tool_request(&request, "gemini-fixture").expect("Gemini tool body");
    assert_provider_safe(
        &gemini["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"],
    );
}
