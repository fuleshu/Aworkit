import type { RuntimeEvent } from "./corePort";
import {
  formatResidentCost,
  formatResidentDuration,
  formatResidentTime,
  residentOriginLabel,
  residentPauseReasonLabel,
} from "./resident";
import { todosFromFact } from "./todoProjection";
import { imageAttachmentsSchema } from "./images";
import type { TimelineItem, TimelineKind } from "./types";

type FactPayload = Record<string, unknown>;

/**
 * Delegation and child-control capabilities all belong to the subagent actor,
 * so forked, listed, messaged and cancelled children stay attributed to the
 * delegated scope rather than looking like ordinary parent tool calls.
 */
const SUBAGENT_CAPABILITIES = new Set([
  "tool.subagent",
  "tool.subagent_fork",
  "tool.subagent_list",
  "tool.subagent_message",
  "tool.subagent_cancel",
]);

function isSubagentCapability(capability: unknown): boolean {
  return typeof capability === "string" && SUBAGENT_CAPABILITIES.has(capability);
}

/**
 * The delegated child a committed fact belongs to, when the host committed it
 * on that child's detached stream. Such a fact is the child's own activity, so
 * it must never be shown as the main model's.
 */
function childId(fact: FactPayload): string | undefined {
  const value = fact.subagentChildId;
  return typeof value === "string" && value.length > 0 ? value : undefined;
}

interface SpanProjection {
  readonly spanId: string;
  parentSpanId?: string;
  spanKind: string;
  semanticRole: string;
  title: string;
  firstSequence: number;
  createdAt: string;
  status: string;
  input?: unknown;
  output?: unknown;
  hasInput: boolean;
  hasOutput: boolean;
  body: string;
  /** Streamed delta parts, joined into the fields below once per projection. */
  reasoningParts: string[];
  progressParts: string[];
  assistantOutputParts: string[];
  reasoning: string;
  progress: string;
  assistantOutput: string;
  reasoningCategory?: TimelineItem["reasoningCategory"];
  metadata: FactPayload;
  sourceEvents: RuntimeEvent[];
}

/**
 * The sole Chat timeline reducer. It consumes the exact canonical envelopes
 * for both live operation and replay, folds span deltas in place, and orders
 * cards by the first committed event they represent.
 */
export function projectSemanticTimeline(
  events: readonly RuntimeEvent[],
  firstSequence = 1,
): TimelineItem[] {
  const ordered = [...events].sort(
    (left, right) => left.sequence - right.sequence,
  );
  const spans = new Map<string, SpanProjection>();
  const facts: TimelineItem[] = [];
  const approvalResolutions = new Map<string, boolean>();
  const questionAnswers = new Map<string, FactPayload>();
  // A pass marker states its own duration, so the finish pairs with the start
  // of the same queue item. Reading the whole window is enough: a pass that
  // started before the loaded range has no duration and says so by omission.
  const residentStarts = new Map<string, number>();
  for (const event of ordered) {
    if (event.kind !== "chat.resident-pass-started") continue;
    const fact = payload(event);
    const itemId = string(fact.itemId);
    const startedAt = epochSeconds(fact.startedAt ?? fact.createdAt);
    if (itemId !== undefined && startedAt !== undefined)
      residentStarts.set(itemId, startedAt);
  }
  const terminalEvents = ordered.filter(
    (event) =>
      event.kind === "execution.failed" || event.kind === "chat.cancelled" || event.kind === "chat.turn_stopped" || event.kind === "context.compaction-ended",
  );

  for (const event of ordered) {
    if (event.kind !== "approval.resolved") continue;
    const fact = payload(event);
    const decisionId = string(fact.decisionId);
    if (decisionId !== undefined)
      approvalResolutions.set(decisionId, fact.approved === true);
  }
  for (const event of ordered) {
    if (event.kind !== "question.answered" && event.kind !== "question.cancelled")
      continue;
    const fact = payload(event);
    const questionId = string(fact.questionId);
    if (questionId !== undefined) questionAnswers.set(questionId, fact);
  }

  for (const event of ordered) {
    const fact = payload(event);
    if (event.kind.startsWith("span.")) {
      reduceSpan(spans, event, fact);
      continue;
    }
    const item = projectFact(
      event,
      fact,
      approvalResolutions,
      questionAnswers,
      terminalEvents,
      residentStarts,
    );
    if (item !== undefined) facts.push(item);
  }

  // Join the streamed delta parts once, after every span is complete.
  for (const span of spans.values()) {
    span.reasoning = span.reasoningParts.join("");
    span.progress = span.progressParts.join("");
    span.assistantOutput = span.assistantOutputParts.join("");
  }

  // One linear pass over the messages replaces a per-span rescan of every
  // event, which made this projection O(spans × events) on long Chats.
  const messageKinds: { sequence: number; assistant: boolean }[] = [];
  for (const event of ordered) {
    if (event.kind === "message.user")
      messageKinds.push({ sequence: event.sequence, assistant: false });
    else if (event.kind === "message.assistant")
      messageKinds.push({ sequence: event.sequence, assistant: true });
  }
  const hasFollowingAssistant = (afterSequence: number): boolean => {
    let low = 0;
    let high = messageKinds.length;
    while (low < high) {
      const mid = (low + high) >>> 1;
      if (messageKinds[mid].sequence > afterSequence) high = mid;
      else low = mid + 1;
    }
    return low < messageKinds.length ? messageKinds[low].assistant : false;
  };

  const belongsToWindow = (span: SpanProjection) => shouldRenderSpan(span) && span.sourceEvents.some(event => event.sequence >= firstSequence);
  const windowSpans = [...spans.values()].filter(belongsToWindow);
  const visibleSpanIds = new Set(windowSpans.map(span => span.spanId));
  const spanItems = windowSpans.map((span) =>
    spanItem(
      span,
      visibleDepth(span, spans, visibleSpanIds),
      hasFollowingAssistant(span.firstSequence),
      spanActor(span, spans),
      workflowNodeContext(span, spans),
    ),
  );
  return [...foldChildActivity(facts), ...spanItems].sort(
    (left, right) =>
      (left.sequence ?? Number.MAX_SAFE_INTEGER) -
      (right.sequence ?? Number.MAX_SAFE_INTEGER),
  );
}

/**
 * Reports whether the canonical stream contains a started span that has not
 * received a terminal fact yet. Snapshot refreshes are intentionally blocked
 * while a native command is running, so this live event-derived signal is the
 * authoritative way for the UI to expose Stop during that interval.
 */
export function hasOpenSemanticSpan(events: readonly RuntimeEvent[]): boolean {
  const started = new Set<string>();
  const terminal = new Set<string>();
  for (const event of events) {
    const fact = payload(event);
    // A detached child owns its own span lifetime. A still-running background
    // child must never make its parent Chat look like a live turn, or the
    // composer would offer Stop and refuse a new message until the child ends.
    if (typeof fact.subagentChildId === "string" && fact.subagentChildId.length > 0)
      continue;
    const spanId = event.spanId ?? string(fact.spanId);
    if (spanId === undefined) continue;
    if (event.kind === "span.started") started.add(spanId);
    if (
      event.kind === "span.completed" ||
      event.kind === "span.failed" ||
      event.kind === "span.cancelled"
    )
      terminal.add(spanId);
  }
  for (const spanId of started) if (!terminal.has(spanId)) return true;
  return false;
}

function reduceSpan(
  spans: Map<string, SpanProjection>,
  event: RuntimeEvent,
  fact: FactPayload,
): void {
  const spanId = event.spanId ?? string(fact.spanId);
  if (spanId === undefined) return;
  let span = spans.get(spanId);
  if (span === undefined) {
    span = {
      spanId,
      parentSpanId: string(fact.parentSpanId),
      spanKind: string(fact.spanKind) ?? "unknown",
      semanticRole: string(fact.semanticRole) ?? "unknown",
      title: string(fact.title) ?? "Activity",
      firstSequence: event.sequence,
      createdAt: string(fact.createdAt) ?? "",
      status: string(fact.status) ?? "running",
      input: fact.input,
      output: fact.output,
      hasInput: fact.hasInput === true,
      hasOutput: fact.hasOutput === true,
      body: string(fact.body) ?? "",
      reasoningParts: [],
      progressParts: [],
      assistantOutputParts: [],
      reasoning: "",
      progress: "",
      assistantOutput: "",
      metadata: { ...fact },
      sourceEvents: [],
    };
    spans.set(spanId, span);
  }
  span.sourceEvents.push(event);
  span.parentSpanId = string(fact.parentSpanId) ?? span.parentSpanId;
  span.spanKind = string(fact.spanKind) ?? span.spanKind;
  span.semanticRole = string(fact.semanticRole) ?? span.semanticRole;
  span.title = string(fact.title) ?? span.title;
  span.createdAt = string(fact.createdAt) ?? span.createdAt;
  span.status = string(fact.status) ?? span.status;
  span.hasInput = fact.hasInput === true || span.hasInput;
  span.hasOutput = fact.hasOutput === true || span.hasOutput;
  if (Object.hasOwn(fact, "input") && fact.input !== null)
    span.input = fact.input;
  if (Object.hasOwn(fact, "output") && fact.output !== null)
    span.output = fact.output;
  if (typeof fact.body === "string" && event.kind !== "span.content_delta")
    span.body = fact.body;
  Object.assign(span.metadata, fact);

  if (event.kind === "span.content_delta") {
    const append = string(fact.append) ?? string(fact.body) ?? "";
    const channel = string(fact.channel);
    if (channel === "reasoning") {
      // Collect parts. Repeated `+=` on a growing string is quadratic over a
      // long streamed reply; the parts are joined once after the event loop.
      span.reasoningParts.push(append);
      span.reasoningCategory = reasoningCategory(fact.sourceClassification);
    } else if (channel === "progress") {
      span.progressParts.push(append);
      span.reasoningCategory ??= "progress";
    } else if (channel === "assistant_output") {
      span.assistantOutputParts.push(append);
    }
  }
}

function shouldRenderSpan(span: SpanProjection): boolean {
  if (span.spanKind === "run") return false;
  if (span.spanKind !== "graph_node") return true;
  return !["input", "output", "wait", "completion"].includes(
    span.semanticRole,
  );
}

function visibleDepth(
  span: SpanProjection,
  spans: ReadonlyMap<string, SpanProjection>,
  visible: ReadonlySet<string>,
): number {
  let depth = 0;
  let parent = span.parentSpanId;
  const visited = new Set<string>();
  while (parent !== undefined && !visited.has(parent)) {
    visited.add(parent);
    if (visible.has(parent)) depth += 1;
    parent = spans.get(parent)?.parentSpanId;
  }
  return depth;
}

function spanItem(
  span: SpanProjection,
  depth: number,
  hasFinalAssistant: boolean,
  actor: TimelineItem["actor"],
  workflowNode: FactPayload | undefined,
): TimelineItem {
  const output =
    span.spanKind === "model_call"
      ? canonicalModelResultOutput(span.output)
      : span.output;
  const includeAssistantOutput =
    span.spanKind === "model_call" && !hasFinalAssistant;
  const streamedBody = [
    span.reasoning,
    span.progress,
    includeAssistantOutput ? span.assistantOutput : "",
  ]
    .filter((part) => part.length > 0)
    .join("\n");
  const body = streamedBody || span.body;
  const suppressRedundantOutput =
    hasFinalAssistant &&
    (span.spanKind === "agent_loop" ||
      (span.spanKind === "graph_node" &&
        ["agent", "model_call"].includes(span.semanticRole)));
  const metadata = {
    ...span.metadata,
    spanId: span.spanId,
    parentSpanId: span.parentSpanId,
    spanKind: span.spanKind,
    semanticRole: span.semanticRole,
    hasInput: span.hasInput,
    hasOutput: span.hasOutput && !suppressRedundantOutput,
    input: span.input,
    output: suppressRedundantOutput ? undefined : output,
    channels: {
      reasoning: span.reasoning,
      progress: span.progress,
      assistantOutput: span.assistantOutput,
    },
    actor,
    live: isBusy(span.status),
    workflowNode,
  };
  return {
    id: span.spanId,
    attachments: toolImageAttachments(span.metadata.capabilityId, output),
    sequence: span.firstSequence,
    spanId: span.spanId,
    parentSpanId: span.parentSpanId,
    depth,
    kind: spanTimelineKind(span),
    actor,
    title: span.title,
    body,
    reasoningCategory: span.reasoningCategory,
    createdAt: span.createdAt,
    status: normalizeStatus(span.status),
    input: span.hasInput ? span.input : undefined,
    output:
      span.hasOutput && !suppressRedundantOutput ? output : undefined,
    raw: span.sourceEvents,
    metadata,
  };
}

/** Only trusted native image tools provide previewable local image references. */
function toolImageAttachments(capabilityId: unknown, output: unknown): TimelineItem["attachments"] {
  if (!["tool.image.read", "tool.screenshot"].includes(String(capabilityId)) || !isRecord(output) || output.isError === true || !output.images) return undefined;
  const parsed = imageAttachmentsSchema.safeParse(output.images);
  return parsed.success ? parsed.data : undefined;
}

/**
 * Upgrades terminal arrays written before the canonical Rust result projector
 * existed. Raw source events remain unchanged on `TimelineItem.raw`; every
 * visible consumer receives the same compact result from this reducer.
 */
function canonicalModelResultOutput(value: unknown): unknown {
  if (!Array.isArray(value)) return value;
  const compacted: unknown[] = [];
  const textIndexes = new Map<string, number>();
  for (const entry of value) {
    if (!isRecord(entry) || typeof entry.kind !== "string") {
      compacted.push(entry);
      continue;
    }
    const text =
      typeof entry.text === "string"
        ? entry.text
        : typeof entry.data === "string"
          ? entry.data
          : undefined;
    if (text !== undefined) {
      const existing = textIndexes.get(entry.kind);
      if (existing !== undefined) {
        const prior = compacted[existing];
        if (isRecord(prior) && typeof prior.text === "string") {
          compacted[existing] = { ...prior, text: prior.text + text };
        }
        continue;
      }
      const canonical: FactPayload = { ...entry, text };
      delete canonical.data;
      textIndexes.set(entry.kind, compacted.length);
      compacted.push(canonical);
      continue;
    }
    if (entry.kind === "usage" && isRecord(entry.data)) {
      const canonical: FactPayload = { ...entry, ...entry.data };
      delete canonical.data;
      compacted.push(canonical);
      continue;
    }
    compacted.push(entry);
  }
  return compacted;
}

/** Nearest graph-node ancestor supplies the user-authored workflow context. */
function workflowNodeContext(
  span: SpanProjection,
  spans: ReadonlyMap<string, SpanProjection>,
): FactPayload | undefined {
  let current =
    span.parentSpanId === undefined ? undefined : spans.get(span.parentSpanId);
  const visited = new Set<string>();
  while (current !== undefined && !visited.has(current.spanId)) {
    visited.add(current.spanId);
    if (current.spanKind === "graph_node") {
      return {
        id: current.metadata.nodeId ?? current.spanId,
        name: current.metadata.label ?? current.title,
        type: current.metadata.nodeType ?? current.semanticRole,
      };
    }
    current =
      current.parentSpanId === undefined
        ? undefined
        : spans.get(current.parentSpanId);
  }
  return undefined;
}

function spanActor(
  span: SpanProjection,
  spans: ReadonlyMap<string, SpanProjection>,
): TimelineItem["actor"] {
  let current: SpanProjection | undefined = span;
  const visited = new Set<string>();
  while (current !== undefined && !visited.has(current.spanId)) {
    visited.add(current.spanId);
    if (
      current.spanKind === "subagent" ||
      current.spanKind === "external_agent" ||
      (current.spanKind === "tool_call" &&
        isSubagentCapability(current.metadata.capabilityId)) ||
      current.metadata.subagentChildId !== undefined
    ) return "subagent";
    current =
      current.parentSpanId === undefined
        ? undefined
        : spans.get(current.parentSpanId);
  }
  return "model";
}

function spanTimelineKind(span: SpanProjection): TimelineKind {
  if (span.spanKind === "model_call")
    return span.reasoning.length > 0 ? "thinking" : "model";
  if (span.spanKind === "agent_loop") return "step";
  if (span.spanKind === "subagent" || span.spanKind === "external_agent")
    return "subagent";
  if (span.spanKind === "tool_call") {
    const capability = string(span.metadata.capabilityId) ?? "";
    if (isSubagentCapability(capability)) return "subagent";
    if (capability.startsWith("mcp.")) return "mcp";
    return "tool";
  }
  if (span.spanKind === "graph_node") {
    if (span.semanticRole === "plan") return "step";
    if (["agent", "model_call"].includes(span.semanticRole)) return "model";
    if (span.semanticRole === "tool") return "tool";
    if (span.semanticRole === "condition") return "route";
    if (span.status === "failed") return "error";
    return "step";
  }
  return span.status === "failed" ? "error" : "unknown";
}

function projectFact(
  event: RuntimeEvent,
  fact: FactPayload,
  approvalResolutions: ReadonlyMap<string, boolean>,
  questionAnswers: ReadonlyMap<string, FactPayload>,
  terminalEvents: readonly RuntimeEvent[],
  residentStarts: ReadonlyMap<string, number>,
): TimelineItem | undefined {
  if (event.kind.startsWith("chat.resident-"))
    return residentItem(event, fact, residentStarts);
  if (event.kind === "context.edited") {
    return baseItem(event, fact, { kind: "step", title: "Context edited", status: "completed" });
  }
  if (event.kind === "context.compacted" && fact.strategy !== "summary") return baseItem(event, fact, { kind: "step", title: "Tool results compacted", status: "completed" });
  if (event.kind === "context.compaction-warning") return baseItem(event, fact, { kind: "step", title: "Context compaction", status: "warning" });
  if (event.kind === "context.selection-declined") return { ...baseItem(event, fact, { kind: "step", title: "Recorded context not restored", status: "warning" }), body: string(fact.body) ?? "" };
  if (event.kind === "context.compaction-started") {
    const ended = terminalEvents.find(e => e.kind === "context.compaction-ended" && record(e.payload).compactionId === fact.compactionId);
    const error = ended && string(record(ended.payload).error);
    return { ...baseItem(event, fact, { kind: "step", title: ended ? "Context compaction" : "Compacting context", status: error ? "failed" : ended ? "completed" : "running" }), body: error || (ended ? "Earlier context summarized; original history remains available." : "Compacting context…") };
  }
  if (event.kind === "message.user" || event.kind === "message.assistant") {
    return baseItem(event, fact, {
      kind: "message",
      title: event.kind === "message.user" ? "You" : "Aworkit",
      attachments: imageAttachmentsSchema.parse(fact.attachments ?? []),
      status: "completed",
    });
  }
  if (event.kind === "approval.reviewed") {
    return { ...baseItem(event, fact, { kind: "approval", title: "Automatic approval review", status: fact.decision === "approve" ? "approved" : fact.decision === "deny" ? "denied" : "needs review" }), body: string(fact.reason) ?? "" };
  }
  if (event.kind === "approval.requested") {
    const decisionId = string(fact.decisionId);
    const approved =
      decisionId === undefined
        ? undefined
        : approvalResolutions.get(decisionId);
    const terminal = terminalEvents.find(
      (candidate) => candidate.sequence > event.sequence,
    );
    const status = approvalStatus(approved, terminal?.kind);
    return {
      ...baseItem(event, fact, {
        kind: "approval",
        title: string(fact.title) ?? "Approval required",
        status,
      }),
      id: decisionId ?? event.eventId,
      action:
        approved === undefined && terminal === undefined
          ? "approve"
          : undefined,
    };
  }
  // Resolution updates the original approval card above instead of creating a
  // second card with stale action buttons.
  if (event.kind === "approval.resolved") return undefined;
  if (event.kind === "question.asked") {
    const questionId = string(fact.questionId);
    const answer =
      questionId === undefined ? undefined : questionAnswers.get(questionId);
    const terminal = terminalEvents.find(
      (candidate) => candidate.sequence > event.sequence,
    );
    return {
      ...baseItem(event, fact, {
        kind: "question",
        title: string(fact.title) ?? "Question",
        status: questionStatus(answer, terminal?.kind),
      }),
      id: questionId ?? event.eventId,
      // The card is the durable surface; only an unanswered question offers the
      // dialog again, and its answer is never inferred from anything else.
      action: answer === undefined && terminal === undefined ? "answer" : undefined,
    };
  }
  // The answer updates the question card above instead of adding a second one.
  if (event.kind === "question.answered" || event.kind === "question.cancelled")
    return undefined;
  if (event.kind === "execution.failed") {
    return baseItem(event, fact, {
      kind: "error",
      title: string(fact.title) ?? "Execution failed",
      status: "failed",
    });
  }
  if (event.kind === "tool.todo") return todoCard(event, fact);
  if (event.kind === "tool.goal") return goalCard(event, fact);
  return projectLegacyActivity(event, fact);
}

/** The waiting, answered or cancelled state of one model question. */
function questionStatus(
  answer: FactPayload | undefined,
  terminalKind: string | undefined,
): string {
  if (answer !== undefined) {
    if (answer.cancelled === true) return answer.reason === "Reply stopped." ? "cancelled" : "skipped";
    if (string(answer.path) !== undefined) return "answered";
    return "answered";
  }
  if (terminalKind === "chat.cancelled" || terminalKind === "chat.turn_stopped") return "cancelled";
  if (terminalKind === "execution.failed") return "failed";
  return "pending";
}

function approvalStatus(
  approved: boolean | undefined,
  terminalKind: string | undefined,
): string {
  if (approved !== undefined) return approved ? "approved" : "rejected";
  if (terminalKind === "chat.cancelled") return "cancelled";
  if (terminalKind === "execution.failed") return "failed";
  return "pending";
}

function projectLegacyActivity(
  event: RuntimeEvent,
  fact: FactPayload,
): TimelineItem | undefined {
  if (event.kind === "model.reasoning" || event.kind === "model.progress") {
    return baseItem(event, fact, {
      kind: "thinking",
      title: event.kind === "model.reasoning" ? "Thinking" : "Working",
      status: string(fact.status) ?? "completed",
    });
  }
  if (event.kind === "model.turn")
    return baseItem(event, fact, {
      kind: "model",
      title: string(fact.title) ?? "Model turn",
      status: string(fact.status) ?? "completed",
    });
  if (
    ["tool.completed", "tool.failed", "tool.waiting"].includes(event.kind)
  ) {
    return baseItem(event, fact, {
      kind: "tool",
      title: string(fact.title) ?? string(fact.capabilityId) ?? "Tool call",
      status: string(fact.status) ?? terminalStatus(event.kind),
    });
  }
  if (event.kind.startsWith("mcp."))
    return baseItem(event, fact, {
      kind: "mcp",
      title: string(fact.capabilityId) ?? "MCP call",
      status: terminalStatus(event.kind),
    });
  if (event.kind.startsWith("subagent."))
    return {
      ...baseItem(event, fact, {
        kind: "subagent",
        title: "Subagent run",
        status: terminalStatus(event.kind),
      }),
      actor: "subagent",
    };
  if (event.kind.startsWith("node.")) {
    const role = string(fact.nodeType) ?? "unknown";
    if (["input", "output", "wait", "completion"].includes(role))
      return undefined;
    return baseItem(event, fact, {
      kind: role === "condition" ? "route" : role === "tool" ? "tool" : "step",
      title: string(fact.label) ?? "Workflow node",
      status: string(fact.status) ?? terminalStatus(event.kind),
    });
  }
  return undefined;
}

/**
 * Resident events that become a compact marker in the transcript.
 *
 * A Resident pass is ordinary Chat activity between its two boundaries, so the
 * markers must not restate the answer or the pass prompt: they name the
 * boundary and its outcome, and the answer keeps its own message.
 */
const RESIDENT_MARKER_KINDS: ReadonlySet<string> = new Set([
  "chat.resident-pass-started",
  "chat.resident-pass-finished",
  "chat.resident-trigger-accepted",
  "chat.resident-queue-cleared",
  "chat.resident-state-changed",
  "chat.resident-restarted",
  "chat.resident-completed",
  "chat.resident-budget-warning",
]);

/**
 * Resident audit facts the panel already states, which add no transcript row.
 *
 * Creation and source edits are visible in the Resident panel; a dropped
 * trigger is visible as queue depth. Rendering them here would bury the pass
 * boundaries the timeline exists to show.
 */
const RESIDENT_QUIET_KINDS: ReadonlySet<string> = new Set([
  "chat.resident-created",
  "chat.resident-source-changed",
  "chat.resident-trigger-dropped",
]);

interface ResidentMarker {
  readonly kind: "pass-started" | "pass-finished" | "system";
  readonly title: string;
  readonly status: string;
  readonly body?: string;
  readonly createdAt: string;
}

/**
 * One `chat.resident-*` fact as a compact timeline entry.
 *
 * A kind this build does not know degrades to the existing unknown-item
 * renderer instead of vanishing, so a newer host event still reaches Run
 * details with its exact payload.
 */
function residentItem(
  event: RuntimeEvent,
  fact: FactPayload,
  residentStarts: ReadonlyMap<string, number>,
): TimelineItem | undefined {
  if (RESIDENT_QUIET_KINDS.has(event.kind)) return undefined;
  if (!RESIDENT_MARKER_KINDS.has(event.kind))
    return baseItem(event, fact, {
      kind: "unknown",
      title: event.kind,
      status: "completed",
    });
  const marker = residentMarker(event.kind, fact, residentStarts);
  return {
    ...baseItem(event, fact, {
      kind: "resident",
      title: marker.title,
      status: marker.status,
    }),
    body: marker.body,
    createdAt: marker.createdAt,
    metadata: {
      ...fact,
      residentKind: event.kind,
      residentMarker: marker.kind,
    },
  };
}

function residentMarker(
  kind: string,
  fact: FactPayload,
  residentStarts: ReadonlyMap<string, number>,
): ResidentMarker {
  const createdAt = residentClockLabel(fact.createdAt);
  if (kind === "chat.resident-pass-started") {
    const origin = string(fact.origin) ?? "interval";
    return {
      kind: "pass-started",
      title: `Pass started by ${residentOriginLabel(origin)}`,
      status: "running",
      createdAt: residentClockLabel(fact.startedAt ?? fact.createdAt),
    };
  }
  if (kind === "chat.resident-pass-finished") {
    const status = string(fact.status) ?? "completed";
    const itemId = string(fact.itemId);
    const startedSeconds = itemId === undefined ? undefined : residentStarts.get(itemId);
    const finishedSeconds = epochSeconds(fact.createdAt);
    const parts: string[] = [];
    if (
      startedSeconds !== undefined &&
      finishedSeconds !== undefined &&
      finishedSeconds >= startedSeconds
    )
      parts.push(formatResidentDuration(finishedSeconds - startedSeconds));
    const error = string(fact.error);
    if (status === "failed") {
      if (error !== undefined && error !== "") parts.push(error);
    } else if (fact.resultTruncated === true) parts.push("result truncated");
    else if (fact.hasResult === true) parts.push("result available");
    return {
      kind: "pass-finished",
      title:
        status === "failed"
          ? "Pass failed"
          : status === "cancelled"
            ? "Pass cancelled"
            : "Pass completed",
      status,
      ...(parts.length === 0 ? {} : { body: parts.join(" · ") }),
      createdAt,
    };
  }
  if (kind === "chat.resident-trigger-accepted") {
    const origin = string(fact.origin) ?? "interval";
    const coalesced = Array.isArray(fact.coalescedItemIds)
      ? fact.coalescedItemIds.length
      : 0;
    const missed =
      typeof fact.missedIntervals === "number" ? fact.missedIntervals : 0;
    const paths = typeof fact.paths === "number" ? fact.paths : undefined;
    const parts: string[] = [];
    if (coalesced > 0)
      parts.push(
        `${coalesced} earlier ${coalesced === 1 ? "prompt" : "prompts"} coalesced`,
      );
    if (paths !== undefined && paths > 0)
      parts.push(`${paths} changed ${paths === 1 ? "path" : "paths"}`);
    if (missed > 0)
      parts.push(
        `${missed} missed ${missed === 1 ? "boundary" : "boundaries"} collapsed`,
      );
    return {
      kind: "system",
      title: `Trigger accepted · ${residentOriginLabel(origin)}`,
      status: "completed",
      ...(parts.length === 0 ? {} : { body: parts.join(" · ") }),
      createdAt,
    };
  }
  if (kind === "chat.resident-queue-cleared") {
    const dropped = typeof fact.dropped === "number" ? fact.dropped : 0;
    const origin = string(fact.origin);
    return {
      kind: "system",
      title: "Queue cleared",
      status: "completed",
      body:
        dropped === 0
          ? "No pending prompt was waiting."
          : `${dropped} pending ${dropped === 1 ? "prompt" : "prompts"} dropped${
              origin === undefined ? "" : ` · ${residentOriginLabel(origin)}`
            }`,
      createdAt,
    };
  }
  if (kind === "chat.resident-restarted") {
    return {
      kind: "system",
      title: "Resident restarted",
      status: "completed",
      body: "A fresh Run continues with this Run's workflow and tools; this conversation stays as history.",
      createdAt,
    };
  }
  if (kind === "chat.resident-completed") {
    return {
      kind: "system",
      title: "Resident completed",
      status: "completed",
      body: "Reached its completion node; its trigger sources are stopped.",
      createdAt,
    };
  }
  if (kind === "chat.resident-budget-warning") {
    const spent = typeof fact.spentMicros === "number" ? fact.spentMicros : 0;
    const budget = typeof fact.budgetMicros === "number" ? fact.budgetMicros : 0;
    const percent = typeof fact.percent === "number" ? fact.percent : 0;
    return {
      kind: "system",
      title: `Budget warning · ${percent}%`,
      status: "warning",
      body: `${formatResidentCost(spent)} of ${formatResidentCost(budget)} used today${
        fact.unpriced === true
          ? " · unpriced model calls are not counted"
          : ""
      }`,
      createdAt,
    };
  }
  // `chat.resident-state-changed`.
  const state = string(fact.state) ?? "idle";
  const reason = string(fact.reason);
  const label = residentPauseReasonLabel(reason);
  const detail = string(fact.detail);
  const cause = string(fact.cause);
  return {
    kind: "system",
    title: label === null ? `Resident ${state}` : `Resident ${state} · ${label}`,
    status:
      state === "paused"
        ? reason === undefined || reason === "user"
          ? "paused"
          : reason === "budget"
            ? "warning"
            : "failed"
        : state,
    ...(detail !== undefined && detail !== ""
      ? { body: detail }
      : cause === undefined
        ? {}
        : { body: `Cause: ${cause.replaceAll("_", " ")}` }),
    createdAt,
  };
}

/** Resident facts carry epoch seconds as text; a label needs milliseconds. */
function epochSeconds(value: unknown): number | undefined {
  if (typeof value === "number")
    return Number.isFinite(value)
      ? value > 100_000_000_000
        ? Math.round(value / 1000)
        : value
      : undefined;
  if (typeof value === "string" && /^\d+$/u.test(value)) {
    const parsed = Number(value);
    return Number.isFinite(parsed) ? parsed : undefined;
  }
  return undefined;
}

function residentClockLabel(value: unknown): string {
  const seconds = epochSeconds(value);
  return seconds === undefined ? (string(value) ?? "") : formatResidentTime(seconds * 1000);
}

function baseItem(
  event: RuntimeEvent,
  fact: FactPayload,
  display: {
    readonly attachments?: TimelineItem["attachments"];
    readonly kind: TimelineKind;
    readonly title: string;
    readonly status: string;
  },
): TimelineItem {
  return {
    id: event.eventId,
    sequence: event.sequence,
    kind: display.kind,
    attachments: display.attachments,
    actor:
      childId(fact) !== undefined
        ? "subagent"
        : event.kind === "message.assistant" || event.kind.startsWith("model.")
          ? "model"
          : undefined,
    title: display.title,
    body: string(fact.body) ?? "",
    createdAt: string(fact.createdAt) ?? "",
    status: display.status,
    reasoningCategory: reasoningCategory(fact.reasoningCategory),
    input: fact.hasInput === true ? fact.input : undefined,
    output: fact.hasOutput === true ? fact.output : undefined,
    raw: event,
    metadata: fact,
  };
}

/**
 * One card per delegated agent instead of one card per note. Consecutive
 * activity notes committed on the same child's stream fold into a single
 * thinking card, and an exactly repeated note is counted rather than repeated,
 * so a long delegation cannot flood the Chat with identical cards.
 */
function foldChildActivity(items: readonly TimelineItem[]): TimelineItem[] {
  const folded: TimelineItem[] = [];
  for (const item of items) {
    const child = childId(record(item.metadata));
    const previous = folded[folded.length - 1];
    if (
      child === undefined ||
      item.kind !== "thinking" ||
      previous === undefined ||
      previous.kind !== "thinking" ||
      childId(record(previous.metadata)) !== child
    ) {
      folded.push(item);
      continue;
    }
    folded[folded.length - 1] = mergeActivityNote(previous, item);
  }
  return folded;
}

/** Folds one more note into a delegated agent's running activity card. */
function mergeActivityNote(
  previous: TimelineItem,
  item: TimelineItem,
): TimelineItem {
  const note = item.body ?? "";
  if (note.length === 0) return previous;
  const lines = (previous.body ?? "")
    .split("\n")
    .filter((line) => line.length > 0);
  const last = lines[lines.length - 1];
  const repeat = last === undefined ? null : /^(.*) \((\d+)×\)$/u.exec(last);
  if (last === note) lines[lines.length - 1] = `${note} (2×)`;
  else if (repeat !== null && repeat[1] === note)
    lines[lines.length - 1] = `${note} (${Number(repeat[2]) + 1}×)`;
  else lines.push(note);
  const metadata = record(previous.metadata);
  const count =
    typeof metadata.activityCount === "number" ? metadata.activityCount + 1 : 2;
  return {
    ...previous,
    body: lines.join("\n"),
    status: item.status ?? previous.status,
    metadata: { ...metadata, ...record(item.metadata), activityCount: count },
  };
}

function todoCard(event: RuntimeEvent, fact: FactPayload): TimelineItem {
  const todos = todosFromFact(fact);
  return {
    ...baseItem(event, fact, {
      kind: "todo",
      title: "Task list",
      status: "completed",
    }),
    body: todos.map((todo) => `[${todo.status}] ${todo.content}`).join("\n"),
  };
}

function goalCard(event: RuntimeEvent, fact: FactPayload): TimelineItem {
  const goal = record(fact.goal);
  const status = string(goal.status) ?? "active";
  const objective = string(goal.goal) ?? "";
  const note = string(goal.note);
  const title =
    status === "completed"
      ? "Goal completed"
      : status === "cleared"
        ? "Goal cleared"
        : "Chat goal";
  return {
    ...baseItem(event, fact, { kind: "goal", title, status }),
    body:
      objective.length === 0
        ? undefined
        : note !== undefined && note.length > 0
          ? `${objective}\nNote: ${note}`
          : objective,
  };
}

function payload(event: RuntimeEvent): FactPayload {
  return record(event.payload);
}

function record(value: unknown): FactPayload {
  return isRecord(value) ? value : {};
}

function isRecord(value: unknown): value is FactPayload {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function string(value: unknown): string | undefined {
  return typeof value === "string" ? value : undefined;
}

function reasoningCategory(
  value: unknown,
): TimelineItem["reasoningCategory"] {
  if (value === "summary") return "summary";
  if (value === "progress") return "progress";
  if (value === "source_provided" || value === "source-provided")
    return "source_provided";
  return undefined;
}

function terminalStatus(kind: string): string {
  if (kind.endsWith("failed")) return "failed";
  if (kind.endsWith("waiting") || kind.endsWith("started")) return "running";
  if (kind.endsWith("skipped")) return "skipped";
  return "completed";
}

function normalizeStatus(status: string): string {
  return status === "started" ? "running" : status;
}

function isBusy(status: string): boolean {
  return status === "running" || status === "started" || status === "waiting";
}
