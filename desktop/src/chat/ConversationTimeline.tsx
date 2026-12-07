import { useVirtualizer } from "@tanstack/react-virtual";
import { useEffect, useMemo, useRef } from "react";
import { ActorBubble } from "./ActorBubble";
import { ImageAttachments } from "./ImageAttachments";
import { ACTIVITY_ROW_RESIZE_EVENT, ToolCallCard } from "./ToolCallCard";
import { fileToolPath } from "./toolCallPresentation";
import { toConversationCard } from "./conversation";
import {
  isModelCallSpan,
  ModelCallBlock,
  modelCallAssistantOutput,
} from "./ModelCallBlock";
import { prettyJson } from "./jsonPresentation";
import { releasedPayloadOf } from "./releasedPayload";
import { todosFromFact } from "./todoProjection";
import type { TimelineItem } from "./types";
import { ApprovalActions } from "./ApprovalActions";
import { MarkdownContent } from "./MarkdownContent";
import { PathMenuTarget } from "./PathMenuTarget";
import { questionFromMetadata, type QuestionModel } from "./question";
import type { ApprovalActionDetails } from "./approvals";
import { useTimelineReturn } from "./useTimelineReturn";
import { useTimelineFollow } from "./useTimelineFollow";
import { useHistoryScroll } from "./useHistoryScroll";
import { ChatBusy } from "./ChatBusy";
import { externalAgentLabel } from "./externalAgent";
import { FeedStatus } from "./FeedStatus";

interface ConversationTimelineProps {
  readonly hasOlder?: boolean;
  readonly olderLoading?: boolean;
  readonly olderError?: string | null;
  readonly onLoadOlder?: () => Promise<void>;
  readonly active?: boolean;
  readonly items: readonly TimelineItem[];
  /** Hides provider/agent reasoning inside model-call cards; the answer stays. */
  readonly hideThinking?: boolean;
  readonly selectedId: string | null;
  readonly actionsDisabled?: boolean;
  readonly onSelect: (id: string) => void;
  readonly onAction: (
    action: NonNullable<TimelineItem["action"]>,
    id: string,
    details?: ApprovalActionDetails,
  ) => void;
  /** Resolves a delegating tool call to the child it spawned, if any. */
  readonly subagentForCall?: (callId: string) => string | undefined;
  /** Opens or activates one child's conversation tab. */
  readonly onOpenSubagent?: (childId: string) => void;
  /** Reveals the activity a Resident pass marker names as its result. */
  readonly onShowResult?: (sequence: number) => void;
}

/** Virtualized semantic transcript; the complete ordered item list stays outside widget state. */
export function ConversationTimeline({
  hasOlder = false, olderLoading = false, olderError, onLoadOlder,
  items,
  hideThinking = false,
  selectedId,
  actionsDisabled = false,
  active = true,
  onSelect,
  onAction,
  subagentForCall,
  onOpenSubagent,
  onShowResult,
}: ConversationTimelineProps): React.JSX.Element {
  const scrollRef = useRef<HTMLDivElement>(null);
  const pinnedToEnd = useRef(true);
  const measuredHeights = useRef(new Map<string, number>());
  const presentedItems = useMemo(() => presentTimelineItems(items), [items]);
  const presentedSelectedId = useMemo(
    () => presentedSelectionId(items, selectedId),
    [items, selectedId],
  );
  const layoutRevision = useMemo(
    () =>
      presentedItems
        .map(
          (item) =>
            `${item.id}\u0000${item.title.length}\u0000${item.body?.length ?? 0}\u0000${item.status ?? ""}\u0000${item.depth ?? 0}`,
        )
        .join("\u0001"),
    [presentedItems],
  );
  const virtualizer = useVirtualizer({
    count: presentedItems.length,
    getScrollElement: () => scrollRef.current,
    getItemKey: (index) => presentedItems[index]?.id ?? index,
    estimateSize: (index) => estimate(presentedItems[index]),
    overscan: 6,
    measureElement: (element, entry) => {
      const index = Number((element as HTMLElement).dataset.index);
      const id = presentedItems[index]?.id ?? String(index);
      const height = entry?.borderBoxSize?.[0]?.blockSize ?? element.getBoundingClientRect().height;
      if (active && height > 0) measuredHeights.current.set(id, height);
      return measuredHeights.current.get(id) ?? estimate(presentedItems[index]);
    },
  });
  const restoring = useTimelineReturn(active, scrollRef, presentedItems.map(item => item.id), pinnedToEnd,
    index => virtualizer.scrollToIndex(index, { align: "start" }));
  const follow = useTimelineFollow(active, scrollRef, pinnedToEnd, restoring);
  const loadOlder = useHistoryScroll(scrollRef, pinnedToEnd, presentedItems.map(item => item.id), virtualizer.getTotalSize(), hasOlder, olderLoading, onLoadOlder,
    index => virtualizer.scrollToIndex(index, { align: "start" }));
  useEffect(() => {
    if (!active) return;
    let scrollFrame: number | null = null;
    const measurementFrame = window.requestAnimationFrame(() => {
      const scroll = scrollRef.current;
      if (scroll === null) return;
      for (const row of scroll.querySelectorAll<HTMLElement>(".virtual-row")) {
        const index = Number.parseInt(row.dataset.index ?? "", 10);
        if (Number.isInteger(index)) {
          virtualizer.resizeItem(index, row.getBoundingClientRect().height);
        }
      }
      if (pinnedToEnd.current && presentedItems.length > 0) {
        scrollFrame = window.requestAnimationFrame(() => {
          follow.current();
        });
      }
    });
    return () => {
      window.cancelAnimationFrame(measurementFrame);
      if (scrollFrame !== null) window.cancelAnimationFrame(scrollFrame);
    };
  }, [active, presentedItems, layoutRevision, virtualizer, follow]);
  useEffect(() => {
    if (!active) return;
    const scroll = scrollRef.current;
    if (scroll === null) return;
    const pendingRows = new Set<HTMLElement>();
    let measurementFrame: number | null = null;
    let scrollFrame: number | null = null;
    const remeasureChangedRow = (event: Event) => {
      const target = event.target;
      if (event.type === "toggle" && !(target instanceof HTMLDetailsElement))
        return;
      const row =
        target instanceof Element
          ? target.closest<HTMLElement>(".virtual-row")
          : null;
      if (row === null || !scroll.contains(row)) return;
      pendingRows.add(row);
      if (measurementFrame !== null) return;
      // The disclosed content has already changed, but its layout can still be
      // pending. Measure on the next frame, then preserve bottom pin only after
      // the virtual extent has incorporated the exact new height.
      measurementFrame = window.requestAnimationFrame(() => {
        measurementFrame = null;
        for (const pendingRow of pendingRows) {
          const index = Number.parseInt(pendingRow.dataset.index ?? "", 10);
          if (pendingRow.isConnected && Number.isInteger(index)) {
            // resizeItem bypasses the normal measurement cache and the
            // virtualizer's active-scroll deferral. Both expansion and
            // collapse therefore move every following row in this frame.
            virtualizer.resizeItem(
              index,
              pendingRow.getBoundingClientRect().height,
            );
          }
        }
        pendingRows.clear();
        if (pinnedToEnd.current && presentedItems.length > 0) {
          scrollFrame = window.requestAnimationFrame(() => {
            scrollFrame = null;
            follow.current();
          });
        }
      });
    };
    scroll.addEventListener("toggle", remeasureChangedRow, true);
    scroll.addEventListener(ACTIVITY_ROW_RESIZE_EVENT, remeasureChangedRow);
    return () => {
      scroll.removeEventListener("toggle", remeasureChangedRow, true);
      scroll.removeEventListener(ACTIVITY_ROW_RESIZE_EVENT, remeasureChangedRow);
      if (measurementFrame !== null)
        window.cancelAnimationFrame(measurementFrame);
      if (scrollFrame !== null) window.cancelAnimationFrame(scrollFrame);
    };
  }, [active, presentedItems.length, virtualizer, follow]);
  return (
    <div
      aria-live={active ? "polite" : "off"}
      aria-relevant="additions text"
      className="timeline-scroll"
      ref={scrollRef}
      data-follow-latest={pinnedToEnd.current}
      role="log"
      tabIndex={0}
    >
      {hasOlder && <div className="chat-history-loader">
        {olderLoading ? <ChatBusy label="Loading earlier activity…" /> : <button type="button" title={olderError ? `Retry loading earlier activity. The last attempt failed: ${olderError}` : "Load earlier activity without moving your reading position"} onClick={() => void loadOlder()}>{olderError ? "Retry loading earlier activity" : "Load earlier activity"}</button>}
      </div>}
      {items.length === 0 ? (
        <p className="empty-state timeline-empty">
          No messages yet. Configure a provider in Settings, then send the
          first message.
        </p>
      ) : (
        <div className="timeline-date">TODAY</div>
      )}
      <div
        className="virtual-timeline"
        style={{ height: virtualizer.getTotalSize() }}
      >
        {virtualizer.getVirtualItems().map((row) => {
          const item = presentedItems[row.index];
          const card = toConversationCard(item);
          return (
            <div
              className="virtual-row"
              data-index={row.index}
              data-timeline-id={item.id}
              key={item.id}
              ref={virtualizer.measureElement}
              style={{
                transform: `translateY(${row.start}px)`,
                paddingInlineStart: `${Math.min(item.depth ?? 0, 5) * 14}px`,
              }}
            >
              <TimelineCard
                card={card}
                item={item}
                selected={presentedSelectedId === item.id}
                actionsDisabled={actionsDisabled}
                hideThinking={hideThinking}
                onSelect={onSelect}
                onAction={onAction}
                subagentChildId={subagentChildIdFor(item, subagentForCall)}
                onOpenSubagent={onOpenSubagent}
                onShowResult={onShowResult}
              />
            </div>
          );
        })}
      </div>
    </div>
  );
}

export function TimelineCard({
  card,
  item,
  selected,
  actionsDisabled = false,
  hideThinking = false,
  onSelect,
  onAction,
  subagentChildId,
  onOpenSubagent,
  onShowResult,
}: {
  readonly card: ReturnType<typeof toConversationCard>;
  readonly item: TimelineItem;
  readonly selected: boolean;
  readonly actionsDisabled?: boolean;
  readonly hideThinking?: boolean;
  readonly onSelect: (id: string) => void;
  readonly onAction: ConversationTimelineProps["onAction"];
  readonly subagentChildId?: string;
  readonly onOpenSubagent?: (childId: string) => void;
  readonly onShowResult?: (sequence: number) => void;
}): React.JSX.Element {
  if (metadataOf(item).feedStatus === true)
    return <FeedStatus item={item} selected={selected} onSelect={onSelect} />;
  if (item.kind === "resident")
    return (
      <ResidentMarker
        item={item}
        selected={selected}
        onSelect={onSelect}
        onShowResult={onShowResult}
      />
    );
  if (isModelCallSpan(item))
    return (
      <ModelCallBlock
        item={item}
        selected={selected}
        hideThinking={hideThinking}
        onSelect={onSelect}
      />
    );
  if (item.kind === "message")
    return item.title === "You" ? (
      <article
        className={`message-row from-user ${selected ? "selected" : ""}`}
        aria-label={`${item.title} message`}
      >
        <div className="message-body user-speech-bubble">
          <ImageAttachments images={item.attachments ?? []} />
          <p>{item.body}</p>
          <div className="message-byline">
            <small>{item.title} · {item.createdAt}</small>
            <button
              title="Show Run details for this message"
              type="button"
              onClick={() => onSelect(item.id)}
            >
              Details
            </button>
          </div>
        </div>
      </article>
    ) : (
      <ActorBubble
        actor="model"
        ariaLabel={`${item.title} message`}
        body={item.body ?? ""}
        createdAt={item.createdAt}
        onSelect={() => onSelect(item.id)}
        selected={selected}
        variant="speech"
      />
    );
  if (item.kind === "plan") {
    const busy = isBusy(item.status);
    const progress =
      typeof item.metadata === "object" &&
      item.metadata !== null &&
      "completed" in item.metadata
        ? Number(item.metadata.completed)
        : 0;
    const total =
      typeof item.metadata === "object" &&
      item.metadata !== null &&
      "total" in item.metadata
        ? Number(item.metadata.total)
        : 4;
    return (
      <article
        aria-busy={busy || undefined}
        className={`activity-card plan-card ${selected ? "selected" : ""}`}
      >
        <button
          className="activity-heading activity-select-heading"
          title={`Show Run details for ${item.title}`}
          type="button"
          onClick={() => onSelect(item.id)}
        >
          <span className="activity-icon">{busy ? "" : statusIcon(item)}</span>
          <strong>{item.title}</strong>
          <span>{item.status}</span>
        </button>
        <div
          aria-label="Plan progress"
          aria-valuemax={total}
          aria-valuemin={0}
          aria-valuenow={progress}
          className="progress-track"
          role="progressbar"
        >
          <span
            style={{
              width: `${Math.min(100, (progress / Math.max(1, total)) * 100)}%`,
            }}
          />
        </div>
        <ol>
          {item.body?.split("\n").map((line, index) => (
            <li className={index < progress ? "done" : ""} key={line}>
              {line}
            </li>
          ))}
        </ol>
      </article>
    );
  }
  if (isPlanCall(item))
    return (
      <article className={`activity-card plan-call-card ${selected ? "selected" : ""}`} aria-label={`Plan: ${item.title}`}>
        <button
          className="activity-heading activity-select-heading"
          title={`Show Run details for ${item.title}`}
          type="button"
          onClick={() => onSelect(item.id)}
        >
          <span className="activity-icon">◇</span>
          <strong>{item.title}</strong>
          <span>{item.status}</span>
        </button>
        <p className="plan-call-body">{item.body}</p>
      </article>
    );
  if (isWebResult(item))
    return (
      <article className={`activity-card web-result-card ${selected ? "selected" : ""}`} aria-label={`${webTitle(item)}: ${item.title}`}>
        <button className="activity-main" type="button" title={`Show Run details for ${item.title}`} onClick={() => onSelect(item.id)}>
          <span className="activity-icon">⌕</span>
          <span>
            <strong>{webTitle(item)}</strong>
            <code>{item.body}</code>
          </span>
          <span className={`status ${item.status ?? ""}`}>{item.status ?? "result"}</span>
        </button>
        {card.inspectable && (
          <details className="activity-raw">
            <summary>Inspect source record</summary>
            <pre>{safeJson(item.raw ?? item.metadata ?? item)}</pre>
          </details>
        )}
      </article>
    );
  if (item.kind === "todo")
    return (
      <article className={`activity-card todo-card ${selected ? "selected" : ""}`} aria-label={`Task list: ${item.title}`}>
        <button
          className="activity-heading activity-select-heading"
          title={`Show Run details for ${item.title}`}
          type="button"
          onClick={() => onSelect(item.id)}
        >
          <span className="activity-icon">☑</span>
          <strong>{item.title}</strong>
          <span>{todoCount(item)}</span>
        </button>
        <ul className="todo-list">
          {todosOf(item).map((todo, index) => (
            <li
              className={todo.done ? "done" : todo.active ? "active" : ""}
              key={`${index}-${todo.content}`}
            >
              {todo.content}
            </li>
          ))}
        </ul>
      </article>
    );
  if (item.kind === "goal")
    return (
      <article
        className={`activity-card goal-card ${selected ? "selected" : ""}`}
        aria-label={`Chat goal: ${item.title}`}
      >
        <button
          className="activity-heading activity-select-heading"
          title={`Show Run details for ${item.title}`}
          type="button"
          onClick={() => onSelect(item.id)}
        >
          <span className="activity-icon">◎</span>
          <strong>{item.title}</strong>
          <span className={`status ${item.status ?? ""}`}>{item.status ?? "active"}</span>
        </button>
        {item.body !== undefined && item.body.length > 0 && (
          <p className="goal-objective">{item.body}</p>
        )}
      </article>
    );
  if (item.kind === "question") {
    // The card is the durable question surface, so it carries the question's own
    // wording. `body` is only a fallback for an event without a parseable
    // question; the committed fact carries the prompt the model submitted.
    const question = questionFromMetadata(item.metadata, item.id);
    return (
      <article
        className={`activity-card question-card ${selected ? "selected" : ""}`}
        aria-label={`Question: ${item.title}`}
      >
        <button
          className="activity-heading activity-select-heading"
          title={`Show Run details for ${item.title}`}
          type="button"
          onClick={() => onSelect(item.id)}
        >
          <span className="activity-icon">?</span>
          <strong>{item.title}</strong>
          <span className={`status ${item.status ?? ""}`}>{item.status ?? "pending"}</span>
        </button>
        <div className="question-prompt">
          <MarkdownContent>{question?.prompt ?? item.body ?? ""}</MarkdownContent>
        </div>
        <QuestionCardActions
          question={question}
          actionsDisabled={actionsDisabled}
          item={item}
          onAction={onAction}
        />
        {card.inspectable && (
          <details className="activity-raw">
            <summary>Inspect source record</summary>
            <pre>{safeJson(item.raw ?? item.metadata ?? item)}</pre>
          </details>
        )}
      </article>
    );
  }
  if (item.kind === "subagent") {
    const speech = subagentFinalText(item);
    return (
      <ActorBubble
        actor="subagent"
        actorLabel={externalAgentLabel(itemProduct(item))}
        ariaLabel={`Subagent: ${item.title}`}
        body={speech ?? item.body ?? "Delegated work is in progress."}
        busy={isBusy(item.status)}
        createdAt={speech === undefined ? undefined : item.createdAt}
        onSelect={() => onSelect(item.id)}
        selected={selected}
        status={item.status}
        title={speech === undefined ? item.title : undefined}
        variant={speech === undefined ? "thinking" : "speech"}
      >
        {speech === undefined && <ActivityData collapsed item={item} />}
        {subagentChildId !== undefined && onOpenSubagent !== undefined && (
          <button
            className="subagent-open"
            type="button"
            title="Open this subagent's conversation tab"
            onClick={() => onOpenSubagent(subagentChildId)}
          >
            Open subagent
          </button>
        )}
        {card.inspectable && (
          <details className="activity-raw">
            <summary>Inspect source record</summary>
            <pre>{safeJson(item.raw ?? item.metadata ?? item)}</pre>
          </details>
        )}
      </ActorBubble>
    );
  }
  if (item.kind === "thinking")
    return (
      <ActorBubble
        actor={item.actor ?? "model"}
        actorLabel={externalAgentLabel(itemProduct(item))}
        ariaLabel={`${card.label}: ${item.title}`}
        body={card.content}
        busy={isBusy(item.status)}
        onSelect={() => onSelect(item.id)}
        reasoningLabel={card.reasoningLabel}
        selected={selected}
        status={item.status}
        title={item.title}
        variant="thinking"
      >
        <ActivityData collapsed item={item} />
        {card.inspectable && (
          <details className="activity-raw">
            <summary>Inspect source record</summary>
            <pre>{safeJson(item.raw ?? item.metadata ?? item)}</pre>
          </details>
        )}
      </ActorBubble>
    );
  if (item.kind === "tool")
    return (
      <ToolCallCard
        card={card}
        item={item}
        selected={selected}
        onSelect={onSelect}
      />
    );
  if (metadataOf(item).live === true)
    return (
      <article
        aria-busy={isBusy(item.status) || undefined}
        className={`activity-card live-activity-card ${selected ? "selected" : ""}`}
        aria-label={`${card.label}: ${item.title}`}
      >
        <div className="activity-main">
          <span className="activity-icon">
            {isBusy(item.status) ? "" : icon(item.kind, item.status)}
          </span>
          <span>
            <strong>{item.title}</strong>
            {card.reasoningLabel !== undefined && (
              <small className="reasoning-label">{card.reasoningLabel}</small>
            )}
            <ToolPathCode content={card.content} item={item} />
            <ActivityData item={item} />
          </span>
          <span className={`status ${item.status ?? ""}`}>
            {item.status ?? card.label}
          </span>
        </div>
        <button
          className="activity-details-button"
          title={`Show Run details for ${item.title}`}
          type="button"
          onClick={() => onSelect(item.id)}
        >
          Details
        </button>
      </article>
    );
  return (
    <article
      aria-busy={isBusy(item.status) || undefined}
      className={`activity-card ${item.kind === "approval" ? "approval-card" : ""} ${
        selected ? "selected" : ""
      }`}
      aria-label={`${card.label}: ${item.title}`}
    >
      <button
        className="activity-main"
        type="button"
        title={`Show Run details for ${item.title}`}
        onClick={() => onSelect(item.id)}
      >
        <span className="activity-icon">
          {isBusy(item.status) ? "" : icon(item.kind, item.status)}
        </span>
        <span>
          <strong>{item.title}</strong>
          {card.reasoningLabel !== undefined && (
            <small className="reasoning-label">{card.reasoningLabel}</small>
          )}
          <ToolPathCode content={card.content} item={item} />
        </span>
        <span className={`status ${item.status ?? ""}`}>
          {item.status ?? card.label}
        </span>
      </button>
      <ActivityData item={item} />
      <ImageAttachments images={item.attachments ?? []} />
      {item.kind === "approval" && item.action === "approve" ? (
        <ApprovalActions disabled={actionsDisabled}
          filesystem={metadataOf(item).filesystem}
          projectScope={typeof metadataOf(item).projectScope === "string" ? metadataOf(item).projectScope as string : undefined}
          onDecision={details => onAction(details.choice === "deny" ? "reject" : "approve", item.id, details)} />
      ) : card.action !== undefined ? (
        <button
          type="button"
          title={`${card.action} this activity`}
          onClick={() => onAction(card.action!, item.id)}
        >
          {card.action}
        </button>
      ) : null}
      {card.inspectable && (
        <details className="activity-raw">
          <summary>Inspect source record</summary>
          <pre>{safeJson(item.raw ?? item.metadata ?? item)}</pre>
        </details>
      )}
    </article>
  );
}

/**
 * One Resident pass boundary or system fact, drawn as a compact row.
 *
 * It is a divider, not a card: the pass's own messages, tool calls and answer
 * stay the transcript's content. Every marker is still selectable, so its
 * exact committed payload is one click away in Run details, and a finished
 * pass links the activity range its result occupies.
 */
function ResidentMarker({
  item,
  selected,
  onSelect,
  onShowResult,
}: {
  readonly item: TimelineItem;
  readonly selected: boolean;
  readonly onSelect: (id: string) => void;
  readonly onShowResult?: (sequence: number) => void;
}): React.JSX.Element {
  const fact = metadataOf(item);
  const marker =
    fact.residentMarker === "pass-started"
      ? "start"
      : fact.residentMarker === "pass-finished"
        ? "finish"
        : "system";
  const resultSequence =
    typeof fact.resultSequenceStart === "number"
      ? fact.resultSequenceStart
      : undefined;
  const body = item.body ?? "";
  return (
    <div
      aria-label={`${item.title}${body === "" ? "" : `: ${body}`}`}
      className={`resident-marker resident-marker--${marker}${selected ? " selected" : ""}`}
      role="group"
    >
      <span className="resident-marker-time">{item.createdAt}</span>
      <strong className="resident-marker-title">{item.title}</strong>
      {body !== "" && <span className="resident-marker-body">{body}</span>}
      <span className={`status ${item.status ?? ""}`}>{item.status}</span>
      <span className="resident-marker-actions">
        {resultSequence !== undefined && onShowResult !== undefined && (
          <button
            type="button"
            title="Open the activity this pass produced in Run details"
            onClick={() => onShowResult(resultSequence)}
          >
            Show result
          </button>
        )}
        <button
          type="button"
          title={`Show Run details for ${item.title}`}
          onClick={() => onSelect(item.id)}
        >
          Details
        </button>
      </span>
    </div>
  );
}

function estimate(item: TimelineItem | undefined): number {
  if (item?.kind === "plan" || item?.kind === "todo" || item?.kind === "goal") return 168;
  if (item?.kind === "resident") return item.body === undefined || item.body === "" ? 34 : 52;
  if (item !== undefined && isModelCallSpan(item)) return 220;
  if (item?.kind === "message") return 92;
  if (item?.kind === "subagent") return 96;
  return item !== undefined && toConversationCard(item).inspectable ? 132 : 92;
}

/** Removes only an assistant message already rendered from its exact stream. */
export function presentTimelineItems(
  items: readonly TimelineItem[],
): readonly TimelineItem[] {
  return items.filter((item, index) => {
    if (item.kind !== "message" || item.title === "You") return true;
    return mirroredModelCall(items, index, item.body ?? "") === undefined;
  });
}

function presentedSelectionId(
  items: readonly TimelineItem[],
  selectedId: string | null,
): string | null {
  if (selectedId === null) return null;
  const index = items.findIndex(({ id }) => id === selectedId);
  if (index < 0) return selectedId;
  const item = items[index];
  if (item.kind !== "message" || item.title === "You") return selectedId;
  return mirroredModelCall(items, index, item.body ?? "")?.id ?? selectedId;
}

function mirroredModelCall(
  items: readonly TimelineItem[],
  assistantIndex: number,
  assistantBody: string,
): TimelineItem | undefined {
  const expected = assistantBody.trim();
  if (expected.length === 0) return undefined;
  for (let index = assistantIndex - 1; index >= 0; index -= 1) {
    const candidate = items[index];
    if (candidate.kind === "message" && candidate.title === "You") break;
    if (
      isModelCallSpan(candidate) &&
      modelCallAssistantOutput(candidate).trim() === expected
    ) {
      return candidate;
    }
  }
  return undefined;
}

function safeJson(value: unknown): string {
  return prettyJson(value, "Source record is not serializable.");
}

function ActivityData({
  collapsed = false,
  item,
}: {
  readonly collapsed?: boolean;
  readonly item: TimelineItem;
}): React.JSX.Element | null {
  const metadata = metadataOf(item);
  const nodeType = typeof metadata.nodeType === "string" ? metadata.nodeType : undefined;
  // Pass-through control nodes retain exact data in their source record, but
  // repeating the same value as both input and output obscures the useful flow.
  if (nodeType === "output" || nodeType === "wait" || nodeType === "completion")
    return null;
  const hasInput =
    item.input !== undefined ||
    metadata.hasInput === true ||
    (metadata.live === true && Object.hasOwn(metadata, "input"));
  const hasOutput =
    item.output !== undefined ||
    metadata.hasOutput === true ||
    (metadata.live === true && Object.hasOwn(metadata, "output"));
  if (!hasInput && !hasOutput) return null;
  const input = item.input !== undefined ? item.input : metadata.input;
  const output = item.output !== undefined ? item.output : metadata.output;
  // A released body is a stated omission, never a null: this generic path is not
  // where a model call normally lands (ModelCallBlock owns those), but a payload
  // whose bytes retention released must not print "null" here either. An intact
  // payload carries no marker, so nothing about it changes.
  const releasedInput =
    hasInput && input === undefined ? releasedPayloadOf(metadata) : undefined;
  const data = (
    <dl className="activity-data" aria-label={`${item.title} data flow`}>
      {hasInput && releasedInput === undefined && (
        <div>
          <dt>Input</dt>
          <dd><pre>{formatActivityData(input)}</pre></dd>
        </div>
      )}
      {hasOutput && (
        <div>
          <dt>Output</dt>
          <dd><pre>{formatActivityData(output)}</pre></dd>
        </div>
      )}
    </dl>
  );
  return collapsed ? (
    <details className="bubble-data-details">
      <summary>Input &amp; output</summary>
      {data}
    </details>
  ) : (
    data
  );
}

function formatActivityData(value: unknown): string {
  return typeof value === "string" ? value : safeJson(value);
}
function icon(kind: TimelineItem["kind"], status?: string): string {
  return kind === "thinking"
    ? status === "completed"
      ? "✓"
      : ""
    : kind === "tool"
    ? ">_"
    : kind === "approval"
      ? "!"
      : kind === "error"
        ? "×"
        : kind === "verification"
          ? "✓"
          : "◇";
}

function statusIcon(item: TimelineItem): string {
  if (item.status === "failed") return "×";
  if (item.status === "completed") return "✓";
  return icon(item.kind, item.status);
}

function isBusy(status: string | undefined): boolean {
  return status === "running" || status === "started" || status === "queued";
}

/**
 * The durable question card's offered options and answer. The prompt is rendered
 * by the card itself; this part keeps the options that were offered — label and
 * the model's own consequence detail — and the answer once there is one, so the
 * card stays inspectable after it is answered or skipped.
 */
function QuestionCardActions({
  item,
  question,
  actionsDisabled,
  onAction,
}: {
  readonly item: TimelineItem;
  readonly question: QuestionModel | undefined;
  readonly actionsDisabled: boolean;
  readonly onAction: ConversationTimelineProps["onAction"];
}): React.JSX.Element {
  const fact = metadataOf(item);
  const answered =
    typeof fact.optionId === "string"
      ? fact.optionId
      : typeof fact.path === "string"
        ? fact.path
        : typeof fact.freeText === "string"
          ? fact.freeText
          : null;
  return (
    <div className="question-card-actions">
      {question !== undefined && question.options.length > 0 && (
        <ul className="question-card-options">
          {question.options.map((option) => (
            <li key={option.id}>
              <strong>{option.label}</strong>
              {option.description !== undefined && (
                <small>{option.description}</small>
              )}
            </li>
          ))}
        </ul>
      )}
      {item.action === "answer" ? (
        <div className="activity-actions">
          <button
            type="button"
            disabled={actionsDisabled}
            title="Open the question dialog and answer the agent"
            onClick={() => onAction("answer", item.id)}
          >
            Answer
          </button>
        </div>
      ) : (
        <p className="question-card-answer">
          {item.status === "skipped"
            ? "Skipped: the agent continued without this answer."
            : answered === null
              ? "Answered."
              : `Answered: ${answered}`}
        </p>
      )}
    </div>
  );
}

function metadataOf(item: TimelineItem): Record<string, unknown> {
  const value = item.metadata;
  return typeof value === "object" && value !== null && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

/**
 * The location a file tool card shows. A path tool names the file it touched
 * instead of repeating its own identifier, and that name is the element a user
 * can right-click to open, edit or reveal it.
 */
function ToolPathCode({
  content,
  item,
}: {
  readonly content: string;
  readonly item: TimelineItem;
}): React.JSX.Element {
  const path = fileToolPath(item);
  if (path === undefined) return <code>{content}</code>;
  return (
    <PathMenuTarget path={path}>
      <code title={`Workspace path: ${path}. Right-click to open, edit or reveal it.`}>
        {path}
      </code>
    </PathMenuTarget>
  );
}

/**
 * The child a delegating tool block spawned, resolved from the exact tool call
 * that created it. Unknown children (another Chat's, or unloaded frames) simply
 * have no open action.
 */
export function subagentChildIdFor(
  item: TimelineItem,
  resolve?: (callId: string) => string | undefined,
): string | undefined {
  if (resolve === undefined || item.kind !== "subagent") return undefined;
  const callId = metadataOf(item).callId;
  return typeof callId === "string" && callId.length > 0
    ? resolve(callId)
    : undefined;
}

/**
 * The product a delegated agent's committed activity came from. It names the
 * child's cards, so its own progress never reads as the main model's.
 */
function itemProduct(item: TimelineItem): unknown {
  return metadataOf(item).product;
}

/** A plan card is the output of a model_call node committed as node.completed. */
function isPlanCall(item: TimelineItem): boolean {
  return item.kind === "model" && metadataOf(item).nodeType === "model_call";
}

/** A web-result card is a tool call settled by the built-in web capabilities. */
function isWebResult(item: TimelineItem): boolean {
  if (item.kind !== "tool") return false;
  const capabilityId = metadataOf(item).capabilityId;
  return (
    capabilityId === "tool.web_search" ||
    capabilityId === "tool.web_fetch" ||
    capabilityId === "tool.web_extract"
  );
}

function webTitle(item: TimelineItem): string {
  const capabilityId = metadataOf(item).capabilityId;
  if (capabilityId === "tool.web_extract") return "Web extract";
  return capabilityId === "tool.web_fetch" ? "Web fetch" : "Web search";
}

/** The card's view of the shared task-list projection. */
function todosOf(item: TimelineItem): readonly {
  readonly content: string;
  readonly done: boolean;
  readonly active: boolean;
}[] {
  return todosFromFact(metadataOf(item)).map((todo) => ({
    content: todo.content,
    done: todo.status === "completed",
    active: todo.status === "in_progress",
  }));
}

function todoCount(item: TimelineItem): string {
  const todos = todosOf(item);
  const done = todos.filter((todo) => todo.done).length;
  return `${done}/${todos.length}`;
}

function subagentFinalText(item: TimelineItem): string | undefined {
  for (const value of [item.output, metadataOf(item).output]) {
    if (typeof value !== "object" || value === null || Array.isArray(value))
      continue;
    const finalText = (value as Record<string, unknown>).finalText;
    if (typeof finalText === "string" && finalText.trim().length > 0)
      return finalText;
  }
  return undefined;
}
