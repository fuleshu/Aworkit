//! Provider-safe normalization of tool input schemas.
//!
//! MCP servers publish standard JSON Schema, including draft-07 tuple arrays
//! (`"items": [{...}, {...}]`) and 2020-12 `prefixItems`. Provider
//! function-calling APIs accept only one schema (or a boolean) at `items`; a
//! tuple array makes the provider reject the *whole* request, so one server's
//! schema would remove every tool from an agent turn. These tuple forms are
//! normalized to the single-schema shape providers accept while the published
//! and frozen schema (and its hash) stay untouched.

use serde_json::{Map, Value, json};

/// Return a provider-safe copy of one JSON Schema tool input.
///
/// The transformation is deterministic and keeps every schema-valued keyword
/// in place, so a stable tool catalog still serializes to the same wire bytes.
/// It only changes the tuple forms (`items` as an array, `prefixItems`) and
/// drops validator-only metadata that describes tuple semantics.
pub(crate) fn provider_tool_schema(schema: &Value) -> Value {
    let Some(object) = schema.as_object() else {
        return schema.clone();
    };
    let mut normalized = Map::new();
    for (key, value) in object {
        match key.as_str() {
            // The schema version marker is validator metadata, not a constraint
            // the model or a provider needs on the wire.
            "$schema" => {}
            // Only meaningful next to a draft-07 tuple `items` array, which no
            // longer exists after normalization.
            "additionalItems" => {}
            "items" => {
                let items = match value {
                    Value::Array(_) => combined_schema(value),
                    Value::Bool(_) | Value::Object(_) => provider_tool_schema(value),
                    // A non-schema value would be rejected by the provider and
                    // take the whole tool catalog with it; omitting the keyword
                    // leaves the array unconstrained instead.
                    _ => continue,
                };
                normalized.insert(key.clone(), items);
            }
            // Folded into `items` after the loop so it can merge with an
            // existing trailing `items` schema.
            "prefixItems" => {}
            "properties" | "patternProperties" | "definitions" | "$defs"
            | "dependentSchemas" => {
                normalized.insert(key.clone(), normalize_schema_map(value));
            }
            "allOf" | "anyOf" | "oneOf" => {
                normalized.insert(key.clone(), normalize_schema_array(value));
            }
            "additionalProperties" | "contains" | "propertyNames" | "not" | "if" | "then"
            | "else" => {
                normalized.insert(key.clone(), provider_tool_schema(value));
            }
            "dependencies" => {
                normalized.insert(key.clone(), normalize_dependencies(value));
            }
            _ => {
                normalized.insert(key.clone(), value.clone());
            }
        }
    }

    if let Some(prefix_items) = object.get("prefixItems") {
        let prefix = combined_schema(prefix_items);
        let items = match normalized.get("items") {
            None => prefix,
            Some(trailing) => {
                // Both prefix and trailing item schemas constrain elements;
                // merge them into one option list and collapse when uniform.
                let mut options = Vec::new();
                collect_schema_options(&prefix, &mut options);
                collect_schema_options(trailing, &mut options);
                collapsed_options(options)
            }
        };
        normalized.insert("items".to_owned(), items);
    }
    Value::Object(normalized)
}

fn normalize_schema_map(value: &Value) -> Value {
    let Some(map) = value.as_object() else {
        return value.clone();
    };
    Value::Object(
        map.iter()
            .map(|(name, schema)| (name.clone(), provider_tool_schema(schema)))
            .collect(),
    )
}

fn normalize_schema_array(value: &Value) -> Value {
    let Some(schemas) = value.as_array() else {
        return value.clone();
    };
    Value::Array(schemas.iter().map(provider_tool_schema).collect())
}

fn normalize_dependencies(value: &Value) -> Value {
    let Some(map) = value.as_object() else {
        return value.clone();
    };
    Value::Object(
        map.iter()
            .map(|(name, dependency)| {
                let dependency = if dependency.is_object() || dependency.is_boolean() {
                    provider_tool_schema(dependency)
                } else {
                    dependency.clone()
                };
                (name.clone(), dependency)
            })
            .collect(),
    )
}

/// Normalize tuple item schemas into a single provider-accepted schema.
///
/// Identical tuple entries collapse to one schema; differing entries become an
/// `anyOf`. An empty tuple leaves items unconstrained.
fn combined_schema(value: &Value) -> Value {
    let Some(items) = value.as_array() else {
        return provider_tool_schema(value);
    };
    let mut options = Vec::new();
    for item in items {
        let normalized = provider_tool_schema(item);
        if !options.contains(&normalized) {
            options.push(normalized);
        }
    }
    collapsed_options(options)
}

fn collect_schema_options(schema: &Value, options: &mut Vec<Value>) {
    let merged = schema.as_object().and_then(|object| {
        if object.len() != 1 {
            return None;
        }
        object.get("anyOf").and_then(Value::as_array)
    });
    if let Some(merged) = merged {
        for option in merged {
            if !options.contains(option) {
                options.push(option.clone());
            }
        }
    } else if !options.contains(schema) {
        options.push(schema.clone());
    }
}

fn collapsed_options(options: Vec<Value>) -> Value {
    match options.len() {
        0 => json!({}),
        1 => options.into_iter().next().expect("one schema option"),
        _ => json!({ "anyOf": options }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tuple_items_collapse_to_one_schema_and_keep_property_names() {
        let source = json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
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
                },
                // These are property names, not schema keywords, and must stay.
                "$schema": {"type": "string"},
                "items": {"type": "string"},
                "additionalItems": {"type": "boolean"}
            }
        });
        let normalized = provider_tool_schema(&source);
        assert!(normalized.get("$schema").is_none());
        assert_eq!(
            normalized["properties"]["ends"]["items"],
            json!({"type": "number", "minimum": -850, "maximum": 850})
        );
        assert!(
            normalized["properties"]["ends"]
                .get("additionalItems")
                .is_none()
        );
        assert_eq!(
            normalized["properties"]["$schema"],
            json!({"type": "string"})
        );
        assert_eq!(normalized["properties"]["items"], json!({"type": "string"}));
        assert_eq!(
            normalized["properties"]["additionalItems"],
            json!({"type": "boolean"})
        );
    }

    #[test]
    fn nested_tuple_rows_and_different_item_types_are_normalized() {
        let source = json!({
            "type": "object",
            "properties": {
                "front": {
                    "type": "array",
                    "items": {
                        "type": "array",
                        "minItems": 3,
                        "maxItems": 3,
                        "additionalItems": false,
                        "items": [
                            {"type": "number"},
                            {"type": "number"},
                            {"type": "number"}
                        ]
                    }
                },
                "mixed": {
                    "type": "array",
                    "items": [{"type": "string"}, {"type": "number"}]
                }
            }
        });
        let normalized = provider_tool_schema(&source);
        assert_eq!(
            normalized["properties"]["front"]["items"]["items"],
            json!({"type": "number"})
        );
        assert_eq!(
            normalized["properties"]["mixed"]["items"],
            json!({"anyOf": [{"type": "string"}, {"type": "number"}]})
        );
    }

    #[test]
    fn prefix_items_merge_with_a_trailing_items_schema() {
        let source = json!({
            "type": "array",
            "prefixItems": [{"type": "string"}, {"type": "string"}],
            "items": {"type": "number"}
        });
        let normalized = provider_tool_schema(&source);
        assert!(normalized.get("prefixItems").is_none());
        assert_eq!(
            normalized["items"],
            json!({"anyOf": [{"type": "string"}, {"type": "number"}]})
        );
    }

    #[test]
    fn ordinary_schema_is_unchanged() {
        let source = json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"],
            "additionalProperties": false
        });
        assert_eq!(provider_tool_schema(&source), source);
    }
}
