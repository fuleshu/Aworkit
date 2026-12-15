//! Deterministic evaluation of frozen route predicates.

use aworkit_protocol::{StableId, WorkerRouteRuleV1};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

const MAX_PREDICATE_DEPTH: usize = 32;
const MAX_PREDICATE_TERMS: usize = 256;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteTraceOutcome {
    Matched,
    NotMatched,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RouteTraceEntry {
    pub route_id: StableId,
    pub priority: i32,
    pub outcome: RouteTraceOutcome,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RoutingDecisionV1 {
    pub route_id: StableId,
    pub transition_id: StableId,
    pub trace: Vec<RouteTraceEntry>,
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum RoutingError {
    #[error("no declared route matched node {0}")]
    NoMatch(String),
    #[error("route predicate is malformed: {0}")]
    InvalidPredicate(String),
    #[error("route predicate exceeded its bounded complexity")]
    PredicateTooComplex,
}

/// Evaluates only the frozen Aworkit predicate language. Rules are selected in
/// ascending `(priority, route_id)` order and a fallback must be explicit via
/// `{ "always": true }`; there is no implicit truthiness or hidden default.
pub fn choose_route(
    node_id: &StableId,
    rules: &[WorkerRouteRuleV1],
    facts: &Value,
) -> Result<RoutingDecisionV1, RoutingError> {
    let mut ordered = rules.to_vec();
    ordered.sort_by(|left, right| {
        left.priority
            .cmp(&right.priority)
            .then_with(|| left.route_id.as_str().cmp(right.route_id.as_str()))
    });
    let mut trace = Vec::with_capacity(ordered.len());
    for rule in ordered {
        let matched = evaluate_predicate(&rule.predicate, facts)?;
        trace.push(RouteTraceEntry {
            route_id: rule.route_id.clone(),
            priority: rule.priority,
            outcome: if matched {
                RouteTraceOutcome::Matched
            } else {
                RouteTraceOutcome::NotMatched
            },
        });
        if matched {
            return Ok(RoutingDecisionV1 {
                route_id: rule.route_id,
                transition_id: rule.destination_transition,
                trace,
            });
        }
    }
    Err(RoutingError::NoMatch(node_id.to_string()))
}

pub fn evaluate_predicate(predicate: &Value, facts: &Value) -> Result<bool, RoutingError> {
    let mut terms = 0;
    evaluate(predicate, facts, 0, &mut terms)
}

fn evaluate(
    predicate: &Value,
    facts: &Value,
    depth: usize,
    terms: &mut usize,
) -> Result<bool, RoutingError> {
    if depth > MAX_PREDICATE_DEPTH || *terms >= MAX_PREDICATE_TERMS {
        return Err(RoutingError::PredicateTooComplex);
    }
    *terms += 1;
    let object = predicate
        .as_object()
        .ok_or_else(|| RoutingError::InvalidPredicate("predicate must be an object".to_owned()))?;
    if object.len() != 1 {
        return Err(RoutingError::InvalidPredicate(
            "predicate must contain exactly one operator".to_owned(),
        ));
    }
    let (operator, operand) = object.iter().next().expect("length checked");
    match operator.as_str() {
        "always" => operand
            .as_bool()
            .ok_or_else(|| RoutingError::InvalidPredicate("always requires a boolean".to_owned())),
        "exists" => {
            let path = operand.as_str().ok_or_else(|| {
                RoutingError::InvalidPredicate("exists requires a path".to_owned())
            })?;
            Ok(resolve_path(facts, path).is_some())
        }
        "eq" | "neq" | "ne" => {
            let comparison = comparison_operand(operator, operand)?;
            let path = comparison["path"].as_str().ok_or_else(|| {
                RoutingError::InvalidPredicate(format!("{operator}.path must be text"))
            })?;
            let equal = resolve_path(facts, path) == comparison.get("value");
            Ok(if operator == "eq" { equal } else { !equal })
        }
        "gt" | "gte" | "lt" | "lte" => {
            let comparison = comparison_operand(operator, operand)?;
            let path = comparison["path"].as_str().ok_or_else(|| {
                RoutingError::InvalidPredicate(format!("{operator}.path must be text"))
            })?;
            let expected = comparison["value"].as_number().ok_or_else(|| {
                RoutingError::InvalidPredicate(format!(
                    "{operator}.value must be a number, not {}",
                    value_kind(&comparison["value"])
                ))
            })?;
            let actual = resolve_path(facts, path).ok_or_else(|| {
                RoutingError::InvalidPredicate(format!(
                    "{operator} path '{path}' did not resolve"
                ))
            })?;
            let actual = actual.as_number().ok_or_else(|| {
                RoutingError::InvalidPredicate(format!(
                    "{operator} path '{path}' must resolve to a number, not {}",
                    value_kind(&actual)
                ))
            })?;
            let ordering = compare_numbers(actual, expected).ok_or_else(|| {
                RoutingError::InvalidPredicate(format!(
                    "{operator} values at path '{path}' are not comparable"
                ))
            })?;
            Ok(match operator.as_str() {
                "gt" => ordering.is_gt(),
                "gte" => ordering.is_ge(),
                "lt" => ordering.is_lt(),
                "lte" => ordering.is_le(),
                _ => unreachable!("numeric operator"),
            })
        }
        "length_eq" | "length_gte" | "length_lte" => {
            let comparison = comparison_operand(operator, operand)?;
            let path = comparison["path"].as_str().ok_or_else(|| {
                RoutingError::InvalidPredicate(format!("{operator}.path must be text"))
            })?;
            let expected = comparison["value"].as_u64().ok_or_else(|| {
                RoutingError::InvalidPredicate(format!(
                    "{operator}.value must be a non-negative integer, not {}",
                    value_kind(&comparison["value"])
                ))
            })?;
            let actual = resolve_path(facts, path).ok_or_else(|| {
                RoutingError::InvalidPredicate(format!(
                    "{operator} path '{path}' did not resolve"
                ))
            })?;
            let items = actual.as_array().ok_or_else(|| {
                RoutingError::InvalidPredicate(format!(
                    "{operator} path '{path}' must resolve to an array, not {}",
                    value_kind(&actual)
                ))
            })?;
            let length = items.len() as u64;
            Ok(match operator.as_str() {
                "length_eq" => length == expected,
                "length_gte" => length >= expected,
                "length_lte" => length <= expected,
                _ => unreachable!("length operator"),
            })
        }
        "and" | "all" | "or" | "any" => {
            let conjunction = matches!(operator.as_str(), "and" | "all");
            let children = operand.as_array().ok_or_else(|| {
                RoutingError::InvalidPredicate(format!("{operator} requires an array"))
            })?;
            if children.is_empty() || children.len() > MAX_PREDICATE_TERMS {
                return Err(RoutingError::InvalidPredicate(format!(
                    "{operator} requires a non-empty bounded array"
                )));
            }
            if conjunction {
                for child in children {
                    if !evaluate(child, facts, depth + 1, terms)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            } else {
                for child in children {
                    if evaluate(child, facts, depth + 1, terms)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
        }
        "not" => Ok(!evaluate(operand, facts, depth + 1, terms)?),
        other => Err(RoutingError::InvalidPredicate(format!(
            "unknown operator {other}"
        ))),
    }
}

fn comparison_operand<'a>(
    operator: &str,
    operand: &'a Value,
) -> Result<&'a serde_json::Map<String, Value>, RoutingError> {
    let comparison = operand.as_object().ok_or_else(|| {
        RoutingError::InvalidPredicate(format!("{operator} requires an object"))
    })?;
    if comparison.len() != 2
        || !comparison.contains_key("path")
        || !comparison.contains_key("value")
    {
        return Err(RoutingError::InvalidPredicate(format!(
            "{operator} requires only path and value"
        )));
    }
    Ok(comparison)
}

fn value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn compare_numbers(
    left: &serde_json::Number,
    right: &serde_json::Number,
) -> Option<std::cmp::Ordering> {
    if let (Some(left), Some(right)) = (left.as_i64(), right.as_i64()) {
        return Some(left.cmp(&right));
    }
    if let (Some(left), Some(right)) = (left.as_u64(), right.as_u64()) {
        return Some(left.cmp(&right));
    }
    left.as_f64()?.partial_cmp(&right.as_f64()?)
}

fn resolve_path<'a>(facts: &'a Value, path: &str) -> Option<&'a Value> {
    if path.is_empty() || path.len() > 512 {
        return None;
    }
    path.split('.').try_fold(facts, |value, segment| {
        if segment.is_empty() {
            None
        } else if let Ok(index) = segment.parse::<usize>() {
            value.as_array()?.get(index)
        } else {
            value.as_object()?.get(segment)
        }
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn evaluate(predicate: Value, facts: Value) -> Result<bool, RoutingError> {
        super::evaluate_predicate(&predicate, &facts)
    }

    #[test]
    fn numeric_operators_compare_strictly_without_string_coercion() {
        let facts = json!({"overallScore": 88, "ratio": 0.5, "label": "88"});
        assert!(evaluate(json!({"gte": {"path": "overallScore", "value": 88}}), facts.clone()).unwrap());
        assert!(evaluate(json!({"gt": {"path": "overallScore", "value": 87.5}}), facts.clone()).unwrap());
        assert!(!evaluate(json!({"gt": {"path": "overallScore", "value": 88}}), facts.clone()).unwrap());
        assert!(evaluate(json!({"lte": {"path": "ratio", "value": 0.5}}), facts.clone()).unwrap());
        assert!(evaluate(json!({"lt": {"path": "ratio", "value": 1}}), facts.clone()).unwrap());
        // A string fact is never coerced, and a string comparator is rejected.
        assert!(matches!(
            evaluate(json!({"gte": {"path": "label", "value": 88}}), facts.clone()),
            Err(RoutingError::InvalidPredicate(_))
        ));
        assert!(matches!(
            evaluate(json!({"gte": {"path": "overallScore", "value": "88"}}), facts.clone()),
            Err(RoutingError::InvalidPredicate(_))
        ));
        assert!(matches!(
            evaluate(json!({"gte": {"path": "missing", "value": 1}}), facts.clone()),
            Err(RoutingError::InvalidPredicate(_))
        ));
    }

    #[test]
    fn equality_aliases_and_array_length_operators() {
        let facts = json!({"status": "PASS", "hardVetoes": [], "warnings": ["a", "b"]});
        assert!(evaluate(json!({"ne": {"path": "status", "value": "FAIL"}}), facts.clone()).unwrap());
        assert!(!evaluate(json!({"ne": {"path": "status", "value": "PASS"}}), facts.clone()).unwrap());
        assert!(evaluate(json!({"neq": {"path": "status", "value": "FAIL"}}), facts.clone()).unwrap());
        assert!(evaluate(json!({"length_eq": {"path": "hardVetoes", "value": 0}}), facts.clone()).unwrap());
        assert!(evaluate(json!({"length_gte": {"path": "warnings", "value": 2}}), facts.clone()).unwrap());
        assert!(evaluate(json!({"length_lte": {"path": "warnings", "value": 2}}), facts.clone()).unwrap());
        assert!(!evaluate(json!({"length_eq": {"path": "warnings", "value": 0}}), facts.clone()).unwrap());
        // Length requires an array and a non-negative integer comparator.
        assert!(matches!(
            evaluate(json!({"length_eq": {"path": "status", "value": 1}}), facts.clone()),
            Err(RoutingError::InvalidPredicate(_))
        ));
        for bad in [json!(-1), json!(1.5), json!("0")] {
            assert!(matches!(
                evaluate(json!({"length_eq": {"path": "hardVetoes", "value": bad}}), facts.clone()),
                Err(RoutingError::InvalidPredicate(_))
            ));
        }
    }

    #[test]
    fn combinator_aliases_and_bounds_are_enforced() {
        let facts = json!({"overallScore": 91, "hardVetoes": [], "flag": true});
        let passing = json!({
            "all": [
                {"gte": {"path": "overallScore", "value": 88}},
                {"length_eq": {"path": "hardVetoes", "value": 0}}
            ]
        });
        assert!(evaluate(passing, facts.clone()).unwrap());
        assert!(evaluate(json!({"any": [{"gt": {"path": "overallScore", "value": 100}}, {"gte": {"path": "overallScore", "value": 88}}]}), facts.clone()).unwrap());
        assert!(evaluate(json!({"not": {"gt": {"path": "overallScore", "value": 91}}}), facts.clone()).unwrap());
        assert!(matches!(
            evaluate(json!({"all": []}), facts.clone()),
            Err(RoutingError::InvalidPredicate(_))
        ));
        assert!(matches!(
            evaluate(json!({"and": {"path": "flag"}}), facts.clone()),
            Err(RoutingError::InvalidPredicate(_))
        ));
        // Nested depth is bounded deterministically.
        let mut deep = json!({"always": true});
        for _ in 0..=MAX_PREDICATE_DEPTH {
            deep = json!({"not": deep});
        }
        assert!(matches!(
            evaluate(deep, facts.clone()),
            Err(RoutingError::PredicateTooComplex)
        ));
    }

    #[test]
    fn route_selection_keeps_priority_then_route_id_order() {
        let node = StableId::parse("router").unwrap();
        let rules = vec![
            WorkerRouteRuleV1 {
                route_id: StableId::parse("route.b").unwrap(),
                node_id: node.clone(),
                priority: 1,
                predicate: json!({"exists": "blocked"}),
                destination_transition: StableId::parse("transition.b").unwrap(),
            },
            WorkerRouteRuleV1 {
                route_id: StableId::parse("route.a").unwrap(),
                node_id: node.clone(),
                priority: 1,
                predicate: json!({"gte": {"path": "overallScore", "value": 100}}),
                destination_transition: StableId::parse("transition.a").unwrap(),
            },
            WorkerRouteRuleV1 {
                route_id: StableId::parse("route.c").unwrap(),
                node_id: node.clone(),
                priority: 0,
                predicate: json!({"always": false}),
                destination_transition: StableId::parse("transition.c").unwrap(),
            },
        ];
        let decision = choose_route(
            &node,
            &rules,
            &json!({"overallScore": 90, "blocked": true}),
        )
        .unwrap();
        assert_eq!(decision.route_id.as_str(), "route.b");
        assert_eq!(decision.trace.len(), 3);
        assert_eq!(decision.trace[0].route_id.as_str(), "route.c");
        assert_eq!(decision.trace[1].route_id.as_str(), "route.a");
        assert_eq!(decision.trace[2].route_id.as_str(), "route.b");
        // A malformed rule fails deterministically instead of matching later.
        let malformed = vec![WorkerRouteRuleV1 {
            route_id: StableId::parse("route.bad").unwrap(),
            node_id: node.clone(),
            priority: 0,
            predicate: json!({"gt": {"path": "overallScore", "value": "88"}}),
            destination_transition: StableId::parse("transition.bad").unwrap(),
        }];
        assert!(matches!(
            choose_route(&node, &malformed, &json!({"overallScore": 90})),
            Err(RoutingError::InvalidPredicate(_))
        ));
    }
}
