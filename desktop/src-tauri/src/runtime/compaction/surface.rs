use super::*;

/// Exchanges are indivisible closed units, including all parallel results and
/// opaque provider signatures. Every other unit is one positioned message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub(crate) enum Unit {
    Message(ModelToolContextV1),
    Exchange(ModelToolExchangeV1),
}
impl Unit {
    pub(crate) fn tokens(&self) -> u64 {
        match self {
            Self::Message(m) => {
                text_tokens(&m.content)
                    + 8
                    + m.images.iter().map(|v| json_tokens(v) + 4).sum::<u64>()
            }
            Self::Exchange(e) => {
                let assistant: u64 = e
                    .assistant_content
                    .iter()
                    .map(|p| match p {
                        ModelAssistantContentV1::Text { text } => text_tokens(text) + 4,
                        // Replayed chain of thought occupies the provider's
                        // prompt like any other assistant text, so pressure
                        // accounting has to count it too.
                        ModelAssistantContentV1::Reasoning { text } => text_tokens(text) + 4,
                        ModelAssistantContentV1::ToolCall { call } => {
                            text_tokens(&call.name) + json_tokens(&call.arguments) + 4
                        }
                    })
                    .sum();
                assistant
                    + 4
                    + e.results
                        .iter()
                        .map(|r| {
                            result_tokens(&r.content)
                                + 8
                                + r.images
                                    .iter()
                                    .map(|i| json_tokens(&json!(i)) + 4)
                                    .sum::<u64>()
                        })
                        .sum::<u64>()
            }
        }
    }
}
fn result_tokens(value: &Value) -> u64 {
    if let Some(blocks) = rich_blocks(value) {
        return blocks
            .iter()
            .map(|block| match block["type"].as_str() {
                Some("text" | "reasoning") => {
                    text_tokens(block["text"].as_str().unwrap_or_default()) + 4
                }
                Some("tool-result") => result_tokens(&block["content"]) + 4,
                Some("tool-call") => {
                    text_tokens(block["name"].as_str().unwrap_or_default())
                        + json_tokens(&block["arguments"])
                        + 4
                }
                _ => json_tokens(block) + 4,
            })
            .sum();
    }
    match value {
        Value::String(s) => text_tokens(s) + 4,
        _ => json_tokens(value) + 4,
    }
}
fn rich_blocks(value: &Value) -> Option<&Vec<Value>> {
    value
        .as_array()
        .or_else(|| value.get("content").and_then(Value::as_array))
        .filter(|blocks| {
            blocks
                .iter()
                .all(|b| b.get("type").and_then(Value::as_str).is_some())
        })
}
pub(crate) fn units(request: &ModelToolRequestV1) -> Result<Vec<Unit>, String> {
    let input = request.input["messages"]
        .as_array()
        .ok_or("Context requires input.messages")?;
    let mut result = Vec::new();
    for i in 0..=input.len() {
        for c in request
            .context_messages
            .iter()
            .filter(|c| c.after_input_messages == Some(i))
        {
            result.push(Unit::Message(c.clone()));
        }
        if let Some(m) = input.get(i).filter(|m| m["role"] != "system") {
            result.push(Unit::Message(ModelToolContextV1 {
                content: m["content"]
                    .as_str()
                    .ok_or("Invalid context message")?
                    .into(),
                role: Some(m["role"].as_str().ok_or("Invalid context role")?.into()),
                images: m["images"].as_array().cloned().unwrap_or_default(),
                ..Default::default()
            }));
        }
    }
    for i in 0..=request.exchanges.len() {
        for c in request
            .context_messages
            .iter()
            .filter(|c| c.after_input_messages.is_none() && c.after_exchanges == i)
        {
            result.push(Unit::Message(c.clone()));
        }
        if let Some(e) = request.exchanges.get(i) {
            result.push(Unit::Exchange(e.clone()));
        }
    }
    Ok(result)
}

/// Rebase positions while retaining message boundaries and authentic metadata.
/// The base input ends at its first ordinary user message; later messages stay
/// in the positioned context so the shared provider validator sees a user tail.
pub(crate) fn replace_units(
    request: &mut ModelToolRequestV1,
    selected: &[Unit],
) -> Result<(), String> {
    let mut input: Vec<_> = request.input["messages"]
        .as_array()
        .ok_or("Context requires messages")?
        .iter()
        .take_while(|m| m["role"] == "system")
        .cloned()
        .collect();
    let mut contexts = Vec::new();
    let mut exchanges = Vec::new();
    let mut base = false;
    for unit in selected {
        match unit {
            Unit::Message(m)
                if !base
                    && m.instruction_event_id.is_none()
                    && m.role.as_deref().unwrap_or("user") == "user" =>
            {
                input.push(m.message());
                base = true;
                // Earlier context belongs before this base user message.
            }
            Unit::Message(m) => {
                let mut m = m.clone();
                m.after_exchanges = exchanges.len();
                m.after_input_messages = (!base).then_some(input.len());
                contexts.push(m);
            }
            Unit::Exchange(e) => {
                exchanges.push(e.clone());
            }
        }
    }
    if !base {
        return Err("Context selection has no ordinary user message".into());
    }
    request.input = json!({"messages": input});
    request.exchanges = exchanges;
    request.context_messages = contexts;
    Ok(())
}
pub(crate) fn estimate(request: &ModelToolRequestV1) -> Result<u64, String> {
    Ok(fixed_tokens(request)? + units(request)?.iter().map(Unit::tokens).sum::<u64>())
}

/// Price of everything a request carries besides the compactable surface:
/// system messages, tool schemas and the retry notice. Compaction budgets are
/// spent on top of this, so the headroom check needs it separately from units.
///
/// It deliberately excludes the user message and the regenerated context block,
/// because those are part of what a compaction replaces. Measured, this is what
/// makes a small window marginal: the recorded 32k Chat reported 12,426 input
/// tokens on its third turn, of which about 12,300 was fixed - the workspace
/// and per-tool instructions plus 31 advertised tool schemas. That is why the
/// derived floor lands near 72,000 tokens for that Chat (fixed / (target -
/// floor), i.e. fixed / 0.17) rather than at the 64,000 constant it replaced,
/// and why the honest advice for a 32k window is a smaller tool selection as
/// much as a smaller replacement budget.
pub(crate) fn fixed_tokens(request: &ModelToolRequestV1) -> Result<u64, String> {
    let system: u64 = request.input["messages"]
        .as_array()
        .ok_or("Context requires messages")?
        .iter()
        .filter(|m| m["role"] == "system")
        .map(|m| text_tokens(m["content"].as_str().unwrap_or_default()) + 4)
        .sum();
    Ok(system
        + if request.tools.is_empty() {
            0
        } else {
            json_tokens(&request.tools) + 4
        }
        + request
            .retry_notice
            .as_deref()
            .map_or(0, |n| text_tokens(n) + 8))
}
pub(crate) fn select_prefix(surface: &[Unit], retain_tokens: u64) -> Option<usize> {
    let mut tail = 0;
    for index in (0..surface.len()).rev() {
        tail += surface[index].tokens();
        if tail >= retain_tokens {
            return (index > 0).then_some(index);
        }
    }
    None
}

/// A Resident's retained-tail cut, moved back to the boundary of its pass.
///
/// A Resident pass begins at an ordinary user message — the trigger's prompt or
/// the steering message that opened it — and every unit after it belongs to that
/// pass. Summarising across that line would hand the model a tail that starts in
/// the middle of a pass, or between an assistant tool call and its result, which
/// is exactly the history a running Agent is still working with. So `cut` (the
/// first retained unit) is extended backwards to the user message that started
/// the pass containing it.
///
/// Two cases keep a pass whole by dropping it instead of splitting it:
///
/// * there is no earlier pass (`start == 0`), so no prefix could be summarised
///   without cutting into the only pass;
/// * the whole pass does not fit `budget`, the tokens the window leaves for a
///   retained tail. Retaining part of it is the split this rule forbids, so the
///   partial pass is dropped whole and this attempt keeps the history it has.
///
/// A whole pass is therefore always on one side of the boundary. Chats never
/// call this: their policy is unchanged.
pub(crate) fn resident_pass_boundary(
    surface: &[Unit],
    cut: usize,
    budget: u64,
) -> Option<usize> {
    let last = surface.len().saturating_sub(1);
    let start = (0..=cut.min(last)).rev().find(|index| {
        matches!(&surface[*index], Unit::Message(message)
            if message.instruction_event_id.is_none()
                && message.role.as_deref().unwrap_or("user") == "user"
                && !is_checkpoint(&message.content)
                && !is_generated_state(&message.content))
    })?;
    if start == 0 {
        return None;
    }
    let tail: u64 = surface[start..].iter().map(Unit::tokens).sum();
    (tail <= budget).then_some(start)
}

/// Real user turns from the shadowed span that a replacement keeps verbatim.
///
/// Pricing every unit by tokens alone would summarise the user's own direction
/// together with bulk tool output. These units are carried across the boundary
/// instead: workspace instructions have their own restoration path, a prior
/// checkpoint is what this compaction replaces, and every other user-role
/// message is the user speaking and outranks tool spam of the same size.
///
/// The first user turn is kept unconditionally. Later ones are kept newest-first
/// while they fit `budget`, the `U = R/2` share of the effective window; the
/// returned units stay in their original order so the provider prefix survives
/// to the first dropped unit.
pub(crate) fn pinned_user_units(surface: &[Unit], cut: usize, budget: u64) -> Vec<Unit> {
    let users: Vec<&Unit> = surface[..cut]
        .iter()
        .filter(|unit| match unit {
            Unit::Message(message) => {
                message.instruction_event_id.is_none()
                    && message.role.as_deref().unwrap_or("user") == "user"
                    && !is_checkpoint(&message.content)
                    && !is_generated_state(&message.content)
            }
            Unit::Exchange(_) => false,
        })
        .collect();
    let Some(first) = users.first() else {
        return Vec::new();
    };
    let mut remaining = budget.saturating_sub(first.tokens());
    let mut keep = vec![false; users.len()];
    keep[0] = true;
    for index in (1..users.len()).rev() {
        let cost = users[index].tokens();
        if cost > remaining {
            continue;
        }
        remaining -= cost;
        keep[index] = true;
    }
    users
        .into_iter()
        .enumerate()
        .filter(|(index, _)| keep[*index])
        .map(|(_, unit)| unit.clone())
        .collect()
}

/// What fitting a summary prompt to its window did.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct SummaryFit {
    pub dropped_units: usize,
    pub dropped_tokens: u64,
    /// Whether the prompt now fits. False means nothing was dropped, because
    /// dropping could not make it fit either.
    pub fits: bool,
}

/// Drops the oldest whole units a summary prompt can spare so that it fits the
/// window it will be sent in.
///
/// All or nothing: a span that cannot fit even after every unit it can spare is
/// gone is sent as it is, because dropping units would lose history and still
/// not fit - and the untrimmed prompt is the one that extends the acting
/// request's prefix. When the trim does reach the budget it happens before the
/// call, so an oversized prefix costs one fitting call instead of one failed
/// round trip per dropped unit.
pub(crate) fn fit_summary(surface: &mut Vec<Unit>, budget: u64) -> SummaryFit {
    let mut probe = surface.clone();
    let mut dropped_units = 0;
    let mut dropped_tokens = 0;
    while probe.iter().map(Unit::tokens).sum::<u64>() > budget {
        let before: u64 = probe.iter().map(Unit::tokens).sum();
        if !shrink_summary(&mut probe) {
            break;
        }
        dropped_units += 1;
        dropped_tokens += before - probe.iter().map(Unit::tokens).sum::<u64>();
    }
    let fits = probe.iter().map(Unit::tokens).sum::<u64>() <= budget;
    if fits {
        *surface = probe;
    }
    SummaryFit {
        dropped_units: if fits { dropped_units } else { 0 },
        dropped_tokens: if fits { dropped_tokens } else { 0 },
        fits,
    }
}

/// Index of the largest suffix of `surface` whose tokens fit `budget`.
///
/// The last unit is always kept even when it alone exceeds the budget: a
/// replacement with nothing in it cannot be sent, and the caller's strict-shrink
/// check still refuses a reduction that grew. Whole units only, so no tool
/// boundary is ever split.
pub(crate) fn fitting_suffix(surface: &[Unit], budget: u64) -> usize {
    let last = surface.len().saturating_sub(1);
    let mut total = 0;
    for index in (0..surface.len()).rev() {
        total += surface[index].tokens();
        if total > budget {
            return (index + 1).min(last);
        }
    }
    0
}

/// Removes the oldest unit a summary prompt can spare.
///
/// Used when an auxiliary summary failed and the same span is retried against a
/// smaller prompt. The trailing directive is never a candidate, and neither is
/// the first ordinary user message: `replace_units` needs one to build the
/// prompt. Units are whole messages or whole exchanges, so no tool boundary is
/// ever split. Returns whether anything was removed.
pub(crate) fn shrink_summary(surface: &mut Vec<Unit>) -> bool {
    let base = surface.iter().position(|unit| {
        matches!(unit, Unit::Message(message)
            if message.instruction_event_id.is_none()
                && message.role.as_deref().unwrap_or("user") == "user")
    });
    let limit = surface.len().saturating_sub(1);
    for index in 0..limit {
        if Some(index) == base {
            continue;
        }
        surface.remove(index);
        return true;
    }
    false
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Pruned {
    pub exchange: usize,
    pub call_id: String,
    pub before_hash: String,
    pub chars_before: usize,
    pub chars_after: usize,
    /// The payload priced exactly as [`Unit::tokens`] prices it, so the recorded
    /// reduction is the same quantity the pressure estimate drops by.
    pub tokens_before: u64,
    pub tokens_after: u64,
}

/// Textual tool results are protocol-neutral JSON values. Native/MCP rich
/// blocks are retained in their original order; only their text fields shrink.
///
/// Compaction-side pruning is an age-and-size gate, not a blanket rewrite. Only
/// the oldest exchanges are candidates: `retained` names how many newest
/// exchanges stay whole, because the model is still working with those results.
/// A failed result is never reduced either, so its diagnostic text survives a
/// compaction verbatim; image and other non-text blocks are never rewritten.
pub(crate) fn prune(
    request: &mut ModelToolRequestV1,
    policy: &Policy,
    retained: usize,
) -> Vec<Pruned> {
    let mut changes = Vec::new();
    let candidates = request.exchanges.len().saturating_sub(retained);
    for (index, exchange) in request.exchanges.iter_mut().enumerate() {
        if index >= candidates {
            break;
        }
        for result in &mut exchange.results {
            if result.is_error {
                continue;
            }
            let original = result.content.clone();
            let (before, after) = prune_value(&mut result.content, policy);
            if after < before {
                changes.push(Pruned {
                    exchange: index,
                    call_id: result.call_id.clone(),
                    before_hash: hash(&original),
                    chars_before: before,
                    chars_after: after,
                    tokens_before: result_tokens(&original),
                    tokens_after: result_tokens(&result.content),
                });
            }
        }
    }
    changes
}
fn prune_value(value: &mut Value, policy: &Policy) -> (usize, usize) {
    // Structured MCP content arrays are rich; ordinary structured results are
    // rendered as JSON by the providers, so prune that exact rendered text.
    let rich = rich_blocks(value).is_some();
    if rich {
        let blocks = if value.is_array() {
            value.as_array_mut()
        } else {
            value["content"].as_array_mut()
        }
        .expect("rich content");
        let before = blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .map(|s| s.chars().count())
            .sum();
        if before <= policy.threshold_chars {
            return (before, before);
        }
        let mut consumed = 0;
        let mut marker: Option<String> = None;
        for block in blocks.iter_mut().filter(|b| b["type"] == "text") {
            let Some(text) = block["text"].as_str() else {
                continue;
            };
            let points: Vec<_> = text.chars().collect();
            let head = policy.head_chars.saturating_sub(consumed).min(points.len());
            let tail = before
                .saturating_sub(policy.tail_chars)
                .saturating_sub(consumed)
                .min(points.len());
            let intersects = consumed < before - policy.tail_chars
                && consumed + points.len() > policy.head_chars;
            let mut kept: String = points[..head].iter().collect();
            if intersects && marker.is_none() {
                let notice = prune_marker(
                    before
                        .saturating_sub(policy.head_chars)
                        .saturating_sub(policy.tail_chars),
                );
                kept.push_str(&notice);
                marker = Some(notice);
            }
            kept.extend(points[tail..].iter());
            consumed += points.len();
            block["text"] = json!(kept);
        }
        return (
            before,
            policy.head_chars
                + policy.tail_chars
                + marker.map_or(0, |notice| notice.chars().count()),
        );
    }
    let text = value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string());
    let count = text.chars().count();
    if count <= policy.threshold_chars {
        return (count, count);
    }
    let points: Vec<_> = text.chars().collect();
    let removed = count
        .saturating_sub(policy.head_chars)
        .saturating_sub(policy.tail_chars);
    let reduced = format!(
        "{}{}{}",
        points[..policy.head_chars].iter().collect::<String>(),
        prune_marker(removed),
        points[count - policy.tail_chars..]
            .iter()
            .collect::<String>()
    );
    let after = reduced.chars().count();
    *value = json!(reduced);
    (count, after)
}
