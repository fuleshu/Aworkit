//! Bounded JSON Schema output contracts for workflow model nodes.
//!
//! The contract is an author-declared structured output shape. Only a small,
//! closed JSON Schema subset is accepted: enough for score and veto objects
//! without introducing remote references, custom vocabularies or unbounded
//! schemas. Validation is deterministic and reports concrete instance paths so
//! a model can repair its answer from the feedback.

use serde_json::Value;

/// Largest accepted contract name in UTF-8 bytes.
pub(crate) const MAXIMUM_CONTRACT_NAME_BYTES: usize = 128;
/// Largest serialized schema accepted in a workflow document.
pub(crate) const MAXIMUM_CONTRACT_SCHEMA_BYTES: usize = 16 * 1024;
/// Largest accepted schema nesting depth.
const MAXIMUM_SCHEMA_DEPTH: usize = 32;
/// Largest accepted number of schema keyword objects.
const MAXIMUM_SCHEMA_NODES: usize = 2_048;
/// Largest accepted property or required-key name.
const MAXIMUM_PROPERTY_NAME_BYTES: usize = 128;
/// Most concrete validation errors reported in one failure message.
const MAXIMUM_VALIDATION_ERRORS: usize = 16;
/// Repair attempts after the initial invalid answer.
pub(crate) const MAXIMUM_CONTRACT_REPAIR_ATTEMPTS: u32 = 2;

/// One validated named JSON Schema contract.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct JsonSchemaContractV1 {
    pub name: String,
    pub schema: Value,
}

/// The model_call structured output contract: the legacy Plan contract or a
/// custom JSON Schema contract.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ModelCallOutputContractV1 {
    Plan,
    JsonSchema(JsonSchemaContractV1),
}

impl JsonSchemaContractV1 {
    /// Instructions telling the model to return one value matching the schema.
    pub(crate) fn instructions(&self) -> String {
        format!(
            "Return only one JSON value matching the JSON Schema for output contract \"{}\". \
             Do not include Markdown headings, fences, commentary, or any text outside that JSON \
             value. The schema is:\n{}",
            self.name,
            compact_json(&self.schema)
        )
    }

    /// Feedback for an invalid answer that names the errors and keeps the
    /// declared contract visible for the repair attempt.
    pub(crate) fn repair_notice(&self, errors: &str) -> String {
        format!(
            "Your previous response failed the output contract \"{}\": {errors}. \
             Return only one JSON value that conforms to the contract schema:\n{}",
            self.name,
            compact_json(&self.schema)
        )
    }

    /// A structured failure message naming the contract and its errors.
    pub(crate) fn violation_message(&self, errors: &str) -> String {
        format!("output contract \"{}\" failed: {errors}", self.name)
    }

    /// A structured failure message after the repair budget is spent.
    pub(crate) fn exhausted_message(&self, errors: &str) -> String {
        format!(
            "output contract \"{}\" failed after {} repair attempt(s): {errors}",
            self.name, MAXIMUM_CONTRACT_REPAIR_ATTEMPTS
        )
    }

    /// Parses one model answer as a single JSON value and validates it against
    /// this contract. Markdown JSON fences are stripped like the Plan parser.
    pub(crate) fn parse_output(&self, text: &str) -> Result<Value, String> {
        let json = strip_json_fence(text.trim());
        let value: Value = serde_json::from_str(json)
            .map_err(|error| format!("expected one JSON value: {error}"))?;
        validate_instance(&self.schema, &value)?;
        Ok(value)
    }
}

impl ModelCallOutputContractV1 {
    /// Parse a `model_call` configuration value. `None` means plain text.
    /// `"plan"` keeps the existing Plan contract unchanged.
    pub(crate) fn from_configuration(value: Option<&Value>) -> Result<Option<Self>, String> {
        let Some(value) = value else {
            return Ok(None);
        };
        if value.as_str() == Some("plan") {
            return Ok(Some(Self::Plan));
        }
        parse_json_schema_contract(value).map(|contract| Some(Self::JsonSchema(contract)))
    }
}

/// Validate a `model_call` outputContract value at workflow save/validation
/// time without constructing the runtime contract.
pub(crate) fn validate_model_call_contract(value: &Value) -> Result<(), String> {
    if value.as_str() == Some("plan") {
        return Ok(());
    }
    parse_json_schema_contract(value).map(|_| ())
}

/// Validate an optional `agent` final-output contract at save/validation time.
pub(crate) fn validate_agent_contract(value: &Value) -> Result<(), String> {
    if value.as_str() == Some("plan") {
        return Err(
            "agent outputContract must be a json_schema contract object; the plan contract is \
             available on model_call nodes"
                .into(),
        );
    }
    parse_json_schema_contract(value).map(|_| ())
}

/// Parse an optional `agent` final-output contract configuration value.
pub(crate) fn agent_contract_from_configuration(
    value: Option<&Value>,
) -> Result<Option<JsonSchemaContractV1>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.as_str() == Some("plan") {
        return Err(
            "agent outputContract must be a json_schema contract object; the plan contract is \
             available on model_call nodes"
                .into(),
        );
    }
    parse_json_schema_contract(value).map(Some)
}

/// Parse and validate one `{ "kind": "json_schema", "name": ..., "schema": ... }`.
pub(crate) fn parse_json_schema_contract(value: &Value) -> Result<JsonSchemaContractV1, String> {
    let object = value.as_object().ok_or_else(|| {
        "outputContract must be 'plan' or a json_schema contract object".to_owned()
    })?;
    for key in object.keys() {
        if !matches!(key.as_str(), "kind" | "name" | "schema") {
            return Err(format!(
                "json_schema outputContract accepts only kind, name, and schema; unknown key '{key}'"
            ));
        }
    }
    if object.get("kind").and_then(Value::as_str) != Some("json_schema") {
        return Err("outputContract kind must be \"json_schema\"".to_owned());
    }
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| valid_contract_name(name))
        .ok_or_else(|| {
            format!(
                "json_schema outputContract name must be a non-empty string of at most \
                 {MAXIMUM_CONTRACT_NAME_BYTES} bytes without control characters"
            )
        })?
        .to_owned();
    let schema = object
        .get("schema")
        .filter(|schema| schema.is_object())
        .ok_or_else(|| "json_schema outputContract schema must be a JSON object".to_owned())?;
    let encoded_len = serde_json::to_vec(schema)
        .map_err(|_| "json_schema outputContract schema could not be encoded".to_owned())?
        .len();
    if encoded_len > MAXIMUM_CONTRACT_SCHEMA_BYTES {
        return Err(format!(
            "json_schema outputContract schema exceeds {} KiB",
            MAXIMUM_CONTRACT_SCHEMA_BYTES / 1024
        ));
    }
    validate_schema(schema).map_err(|error| format!("json_schema outputContract schema: {error}"))?;
    Ok(JsonSchemaContractV1 {
        name,
        schema: schema.clone(),
    })
}

fn valid_contract_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name.len() <= MAXIMUM_CONTRACT_NAME_BYTES
        && !name.chars().any(char::is_control)
}

fn compact_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned())
}

fn strip_json_fence(text: &str) -> &str {
    let trimmed = text.trim();
    let body = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```JSON"))
        .or_else(|| trimmed.strip_prefix("```"));
    body.and_then(|body| body.trim_end().strip_suffix("```"))
        .map(str::trim)
        .unwrap_or(trimmed)
}

/// Validate that a value is inside the supported bounded JSON Schema subset.
pub(crate) fn validate_schema(schema: &Value) -> Result<(), String> {
    if !schema.is_object() {
        return Err("schema must be a JSON object".into());
    }
    let mut nodes = 0_usize;
    validate_schema_node(schema, "$", 0, &mut nodes)
}

fn validate_schema_node(
    schema: &Value,
    path: &str,
    depth: usize,
    nodes: &mut usize,
) -> Result<(), String> {
    if depth > MAXIMUM_SCHEMA_DEPTH {
        return Err(format!(
            "{path}: schema nesting exceeds {MAXIMUM_SCHEMA_DEPTH} levels"
        ));
    }
    *nodes = nodes.saturating_add(1);
    if *nodes > MAXIMUM_SCHEMA_NODES {
        return Err(format!(
            "schema exceeds the bound of {MAXIMUM_SCHEMA_NODES} schema nodes"
        ));
    }
    let object = schema
        .as_object()
        .ok_or_else(|| format!("{path}: schema must be a JSON object"))?;
    for (keyword, value) in object {
        let keyword_path = format!("{path}.{keyword}");
        match keyword.as_str() {
            "type" => validate_type_keyword(value, &keyword_path)?,
            "properties" => {
                let properties = value
                    .as_object()
                    .ok_or_else(|| format!("{keyword_path}: must be an object"))?;
                for (name, subschema) in properties {
                    if !valid_property_name(name) {
                        return Err(format!(
                            "{keyword_path}: property name must be non-empty and at most \
                             {MAXIMUM_PROPERTY_NAME_BYTES} bytes without control characters"
                        ));
                    }
                    if !subschema.is_object() {
                        return Err(format!(
                            "{keyword_path}.{name}: property schema must be a JSON object"
                        ));
                    }
                    validate_schema_node(
                        subschema,
                        &format!("{keyword_path}.{name}"),
                        depth + 1,
                        nodes,
                    )?;
                }
            }
            "required" => {
                let required = value
                    .as_array()
                    .ok_or_else(|| format!("{keyword_path}: must be an array of property names"))?;
                let mut seen = std::collections::BTreeSet::new();
                for name in required {
                    let name = name.as_str().filter(|name| valid_property_name(name)).ok_or_else(
                        || {
                            format!(
                                "{keyword_path}: entries must be non-empty strings of at most \
                                 {MAXIMUM_PROPERTY_NAME_BYTES} bytes without control characters"
                            )
                        },
                    )?;
                    if !seen.insert(name) {
                        return Err(format!(
                            "{keyword_path}: property '{name}' is listed more than once"
                        ));
                    }
                }
            }
            "additionalProperties" => match value {
                Value::Bool(_) => {}
                Value::Object(_) => validate_schema_node(
                    value,
                    &format!("{keyword_path}"),
                    depth + 1,
                    nodes,
                )?,
                _ => {
                    return Err(format!(
                        "{keyword_path}: must be a boolean or a JSON Schema object"
                    ));
                }
            },
            "items" => {
                if !value.is_object() {
                    return Err(format!("{keyword_path}: must be a JSON Schema object"));
                }
                validate_schema_node(value, keyword_path.as_str(), depth + 1, nodes)?;
            }
            "minItems" | "maxItems" | "minLength" | "maxLength" => {
                if value.as_u64().is_none() {
                    return Err(format!(
                        "{keyword_path}: must be a non-negative integer"
                    ));
                }
            }
            "enum" => {
                let values = value
                    .as_array()
                    .ok_or_else(|| format!("{keyword_path}: must be a non-empty array"))?;
                if values.is_empty() {
                    return Err(format!("{keyword_path}: must be a non-empty array"));
                }
            }
            "const" => {}
            "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" => {
                if !value.is_number() {
                    return Err(format!("{keyword_path}: must be a number"));
                }
            }
            other => {
                return Err(format!(
                    "{keyword_path}: unsupported JSON Schema keyword '{other}'"
                ));
            }
        }
    }
    Ok(())
}

fn validate_type_keyword(value: &Value, path: &str) -> Result<(), String> {
    const TYPES: &[&str] = &[
        "null", "boolean", "object", "array", "number", "integer", "string",
    ];
    let is_valid = match value {
        Value::String(name) => TYPES.contains(&name.as_str()),
        Value::Array(names) => {
            !names.is_empty()
                && names.iter().all(|name| {
                    name.as_str()
                        .is_some_and(|name| TYPES.contains(&name))
                })
                && names
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
                    == names.len()
        }
        _ => false,
    };
    if !is_valid {
        return Err(format!(
            "{path}: must be a supported type name or non-empty array of unique type names"
        ));
    }
    Ok(())
}

fn valid_property_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAXIMUM_PROPERTY_NAME_BYTES
        && !name.chars().any(char::is_control)
}

/// Validate one instance value against a pre-validated schema subset and return
/// concrete error paths for model repair feedback.
pub(crate) fn validate_instance(schema: &Value, instance: &Value) -> Result<(), String> {
    let mut errors = Vec::new();
    validate_instance_node(schema, instance, "$", &mut errors);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

fn push_error(errors: &mut Vec<String>, message: String) {
    if errors.len() < MAXIMUM_VALIDATION_ERRORS {
        errors.push(message);
    }
}

fn validate_instance_node(schema: &Value, instance: &Value, path: &str, errors: &mut Vec<String>) {
    if errors.len() >= MAXIMUM_VALIDATION_ERRORS {
        return;
    }
    let Some(object) = schema.as_object() else {
        return;
    };
    if let Some(expected) = object.get("type") {
        let matches = match expected {
            Value::String(name) => instance_has_type(instance, name),
            Value::Array(names) => names
                .iter()
                .filter_map(Value::as_str)
                .any(|name| instance_has_type(instance, name)),
            _ => true,
        };
        if !matches {
            push_error(
                errors,
                format!(
                    "{path}: expected {}, got {}",
                    describe_type_expectation(expected),
                    instance_type_name(instance)
                ),
            );
        }
    }
    if let Some(allowed) = object.get("enum").and_then(Value::as_array)
        && !allowed.iter().any(|candidate| candidate == instance)
    {
        push_error(
            errors,
            format!("{path}: expected one of {}", compact_json(&Value::Array(allowed.clone()))),
        );
    }
    if let Some(expected) = object.get("const")
        && instance != expected
    {
        push_error(
            errors,
            format!("{path}: expected {}", compact_json(expected)),
        );
    }
    match instance {
        Value::Object(fields) => validate_object(schema, object, fields, path, errors),
        Value::Array(items) => validate_array(schema, object, items, path, errors),
        Value::String(text) => validate_string(object, text, path, errors),
        Value::Number(number) => validate_number(object, number, path, errors),
        _ => {}
    }
}

fn validate_object(
    _schema: &Value,
    object: &serde_json::Map<String, Value>,
    fields: &serde_json::Map<String, Value>,
    path: &str,
    errors: &mut Vec<String>,
) {
    let properties = object.get("properties").and_then(Value::as_object);
    if let Some(required) = object.get("required").and_then(Value::as_array) {
        for name in required.iter().filter_map(Value::as_str) {
            if !fields.contains_key(name) {
                push_error(
                    errors,
                    format!("{path}.{name}: required property is missing"),
                );
            }
        }
    }
    if let Some(properties) = properties {
        for (name, subschema) in properties {
            if let Some(value) = fields.get(name) {
                validate_instance_node(
                    subschema,
                    value,
                    &format!("{path}.{name}"),
                    errors,
                );
            }
        }
    }
    match object.get("additionalProperties") {
        Some(Value::Bool(false)) => {
            let known = properties.cloned().unwrap_or_default();
            for name in fields.keys() {
                if !known.contains_key(name) {
                    push_error(
                        errors,
                        format!("{path}.{name}: additional property is not allowed"),
                    );
                }
            }
        }
        Some(Value::Object(_)) => {
            let additional = object
                .get("additionalProperties")
                .expect("checked additionalProperties");
            let known = properties.cloned().unwrap_or_default();
            for (name, value) in fields {
                if !known.contains_key(name) {
                    validate_instance_node(
                        additional,
                        value,
                        &format!("{path}.{name}"),
                        errors,
                    );
                }
            }
        }
        _ => {}
    }
}

fn validate_array(
    _schema: &Value,
    object: &serde_json::Map<String, Value>,
    items: &[Value],
    path: &str,
    errors: &mut Vec<String>,
) {
    if let Some(minimum) = object.get("minItems").and_then(Value::as_u64)
        && (items.len() as u64) < minimum
    {
        push_error(
            errors,
            format!(
                "{path}: array length {} is less than minItems {minimum}",
                items.len()
            ),
        );
    }
    if let Some(maximum) = object.get("maxItems").and_then(Value::as_u64)
        && (items.len() as u64) > maximum
    {
        push_error(
            errors,
            format!(
                "{path}: array length {} exceeds maxItems {maximum}",
                items.len()
            ),
        );
    }
    if let Some(subschema) = object.get("items") {
        for (index, item) in items.iter().enumerate() {
            validate_instance_node(subschema, item, &format!("{path}[{index}]"), errors);
        }
    }
}

fn validate_string(
    object: &serde_json::Map<String, Value>,
    text: &str,
    path: &str,
    errors: &mut Vec<String>,
) {
    let length = text.chars().count() as u64;
    if let Some(minimum) = object.get("minLength").and_then(Value::as_u64)
        && length < minimum
    {
        push_error(
            errors,
            format!("{path}: string length {length} is less than minLength {minimum}"),
        );
    }
    if let Some(maximum) = object.get("maxLength").and_then(Value::as_u64)
        && length > maximum
    {
        push_error(
            errors,
            format!("{path}: string length {length} exceeds maxLength {maximum}"),
        );
    }
}

fn validate_number(
    object: &serde_json::Map<String, Value>,
    number: &serde_json::Number,
    path: &str,
    errors: &mut Vec<String>,
) {
    let Some(value) = number.as_f64() else {
        return;
    };
    let bounds = [
        ("minimum", "less than minimum"),
        ("exclusiveMinimum", "not greater than exclusiveMinimum"),
        ("maximum", "greater than maximum"),
        ("exclusiveMaximum", "not less than exclusiveMaximum"),
    ];
    for (keyword, label) in bounds {
        let Some(limit) = object.get(keyword).and_then(Value::as_f64) else {
            continue;
        };
        let failed = match keyword {
            "minimum" => value < limit,
            "exclusiveMinimum" => value <= limit,
            "maximum" => value > limit,
            "exclusiveMaximum" => value >= limit,
            _ => false,
        };
        if failed {
            push_error(errors, format!("{path}: {value} is {label} {limit}"));
        }
    }
}

fn instance_has_type(instance: &Value, expected: &str) -> bool {
    match expected {
        "null" => instance.is_null(),
        "boolean" => instance.is_boolean(),
        "object" => instance.is_object(),
        "array" => instance.is_array(),
        "number" => instance.is_number(),
        "string" => instance.is_string(),
        "integer" => instance.as_number().is_some_and(|number| {
            number.is_i64()
                || number.is_u64()
                || number
                    .as_f64()
                    .is_some_and(|value| value.is_finite() && value.fract() == 0.0)
        }),
        _ => false,
    }
}

fn instance_type_name(instance: &Value) -> &'static str {
    match instance {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn describe_type_expectation(expected: &Value) -> String {
    match expected {
        Value::String(name) => name.clone(),
        Value::Array(names) => names
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" or "),
        _ => "a supported type".into(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn judge_contract() -> JsonSchemaContractV1 {
        parse_json_schema_contract(&json!({
            "kind": "json_schema",
            "name": "judge_verdict",
            "schema": {
                "type": "object",
                "properties": {
                    "overallScore": {"type": "integer", "minimum": 0, "maximum": 100},
                    "hardVetoes": {"type": "array", "items": {"type": "string"}, "maxItems": 5},
                    "verdict": {"type": "string", "enum": ["pass", "revise"]},
                    "notes": {"type": "string", "maxLength": 400}
                },
                "required": ["overallScore", "hardVetoes"],
                "additionalProperties": false
            }
        }))
        .expect("valid contract")
    }

    #[test]
    fn accepts_valid_json_and_strips_markdown_fences() {
        let contract = judge_contract();
        let value = contract
            .parse_output(
                "```json\n{\"overallScore\": 92, \"hardVetoes\": [], \"verdict\": \"pass\"}\n```",
            )
            .expect("valid answer");
        assert_eq!(value["overallScore"], 92);
        let fenced_plain = contract
            .parse_output("```\n{\"overallScore\": 88, \"hardVetoes\": []}\n```")
            .expect("valid plain fence");
        assert_eq!(fenced_plain["overallScore"], 88);
    }

    #[test]
    fn reports_concrete_paths_for_invalid_values() {
        let contract = judge_contract();
        let error = contract
            .parse_output(
                r#"{"overallScore": 101, "hardVetoes": [1], "unexpected": true, "verdict": "maybe"}"#,
            )
            .unwrap_err();
        assert!(error.contains("$.overallScore"), "{error}");
        assert!(error.contains("greater than maximum 100"), "{error}");
        assert!(error.contains("$.hardVetoes[0]"), "{error}");
        assert!(error.contains("expected string, got number"), "{error}");
        assert!(error.contains("$.unexpected"), "{error}");
        assert!(error.contains("$.verdict"), "{error}");
    }

    #[test]
    fn missing_required_and_non_object_answers_fail_structurally() {
        let contract = judge_contract();
        assert!(
            contract
                .parse_output(r#"{"overallScore": 90}"#)
                .unwrap_err()
                .contains("$.hardVetoes: required property is missing")
        );
        assert!(
            contract
                .parse_output("not json")
                .unwrap_err()
                .contains("expected one JSON value")
        );
        assert!(
            contract
                .parse_output("[]")
                .unwrap_err()
                .contains("expected object, got array")
        );
    }

    #[test]
    fn rejects_unsupported_keywords_remote_refs_and_bounds() {
        let unsupported = parse_json_schema_contract(&json!({
            "kind": "json_schema",
            "name": "x",
            "schema": {"type": "object", "properties": {"a": {"$ref": "https://example.invalid/a.json"}}}
        }))
        .unwrap_err();
        assert!(unsupported.contains("$ref"), "{unsupported}");
        assert!(
            parse_json_schema_contract(&json!({
                "kind": "json_schema",
                "name": "",
                "schema": {"type": "object"}
            }))
            .unwrap_err()
            .contains("name")
        );
        assert!(
            parse_json_schema_contract(&json!({
                "kind": "json_schema",
                "name": "x",
                "schema": {"type": "object", "pattern": "."}
            }))
            .unwrap_err()
            .contains("pattern")
        );
        // Bounded nesting is refused rather than overflowing the validator.
        let mut nested = json!({"type": "string"});
        for _ in 0..(MAXIMUM_SCHEMA_DEPTH + 1) {
            nested = json!({"type": "array", "items": nested});
        }
        let deep = parse_json_schema_contract(&json!({
            "kind": "json_schema",
            "name": "deep",
            "schema": nested
        }))
        .unwrap_err();
        assert!(deep.contains("nesting"), "{deep}");
        // Oversized schema bytes are refused.
        let huge = json!({
            "kind": "json_schema",
            "name": "huge",
            "schema": {
                "type": "object",
                "properties": {"a": {"const": "x".repeat(MAXIMUM_CONTRACT_SCHEMA_BYTES)}}
            }
        });
        assert!(
            parse_json_schema_contract(&huge)
                .unwrap_err()
                .contains("exceeds")
        );
    }

    #[test]
    fn validates_scalar_roots_and_type_arrays() {
        let contract = parse_json_schema_contract(&json!({
            "kind": "json_schema",
            "name": "scalar",
            "schema": {
                "type": ["integer", "null"],
                "exclusiveMinimum": 0,
                "exclusiveMaximum": 10
            }
        }))
        .expect("scalar schema");
        assert_eq!(contract.parse_output("3").unwrap(), json!(3));
        assert_eq!(contract.parse_output("null").unwrap(), json!(null));
        assert!(contract.parse_output("0").is_err());
        assert!(contract.parse_output("10").is_err());
        assert!(contract.parse_output("\"3\"").is_err());
    }

    #[test]
    fn model_call_accepts_plan_or_json_schema_but_agent_only_json_schema() {
        assert_eq!(
            ModelCallOutputContractV1::from_configuration(Some(&json!("plan"))).unwrap(),
            Some(ModelCallOutputContractV1::Plan)
        );
        assert!(
            ModelCallOutputContractV1::from_configuration(Some(&json!("other"))).is_err()
        );
        assert!(validate_agent_contract(&json!("plan")).is_err());
        assert!(
            agent_contract_from_configuration(Some(&json!({
                "kind": "json_schema",
                "name": "final",
                "schema": {"type": "object"}
            })))
            .unwrap()
            .is_some()
        );
    }
}
