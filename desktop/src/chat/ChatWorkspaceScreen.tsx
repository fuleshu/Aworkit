import { useCallback, useEffect, useId, useLayoutEffect, useMemo, useRef, useState } from "react";
import { ChatBusy } from "./ChatBusy";
import { ChatNoticeCard } from "./ChatNoticeCard";
import { ChatMcpDialog } from "./ChatMcpDialog";
import { ChatRecoveryCard } from "./ChatRecoveryCard";
import { conversationFeed } from "./conversationFeed";
import "./chatLoading.css";
import "./subagents.css";
import { PaneSplitter } from "../shell/PaneSplitter";
import { usePaneWidth } from "../shell/usePaneWidth";
import { useProjectedNotification } from "../notifications/NotificationContext";
import {
  hasOpenSemanticSpan,
  projectSemanticTimeline,
} from "./activityProjection";
import type { ChatCorePort, RuntimeSnapshot } from "./corePort";
import {
  ChatComposer,
  type WorkflowOption,
} from "./ChatComposer";
import { ConversationTimeline } from "./ConversationTimeline";
import { ApprovalModeSelect } from "./ApprovalModeSelect";
import { ContextUsage } from "./ContextUsage";
import { GoalControl } from "./GoalControl";
import { TodoControl } from "./TodoControl";
import { ChatOutputFilter } from "./ChatOutputFilterControl";
import {
  defaultChatOutputFilter,
  filterTimelineItems,
  type ChatOutputFilterState,
} from "./chatOutputFilter";
import { FILTERED_OLDER_TARGET } from "./useOlderChatEvents";
import { QuestionDialog } from "./QuestionDialog";
import { SubagentConversation } from "./SubagentConversation";
import { questionFromMetadata, type QuestionAnswerInput } from "./question";
import { SubagentDialog } from "./SubagentDialog";
import { SubagentTabs } from "./SubagentTabs";
import {
  chatSubagentCatalog,
  subagentEntry,
  type SubagentCatalogEntry,
} from "./subagentCatalog";
import {
  autoCloseSubagentTab,
  activateSubagentTab,
  closeSubagentTab,
  openSubagentTab,
  openSubagentTabInBackground,
  SubagentTabMemory,
  type SubagentTabState,
} from "./subagentTabState";
import { useSubagentFeed } from "./useSubagentFeed";
import {
  DEFAULT_SUBAGENT_VIEW,
  type SubagentViewPreference,
} from "./subagentViewPreference";
import { withEventSupport } from "./eventWindow";
import { useContextModel } from "./useContextModel";
import type { ApprovalActionDetails } from "./approvals";
import { controlsFor } from "./composer";
import { RunDetailsInspector } from "./RunDetailsInspector";
import { ChatWorkspaceController } from "./workspace";
import { useChatRuntime } from "./useChatRuntime";
import { useResidentSnapshot } from "./useResidentSnapshot";
import { useResidentNotifications } from "./useResidentNotifications";
import { ResidentControlStrip, ResidentHeader } from "./ResidentControls";
import { ResidentPanel } from "./ResidentPanel";
import { NewResidentDialog } from "./NewResidentDialog";
import {
  residentComposerGate,
  type NewResidentPayload,
  type ResidentSettingsPayload,
  type ResidentSourceInput,
  type ResidentTelegramPayload,
} from "./resident";
import { createDurableCommandId } from "../commandId";
import { ComposerDrafts } from "./composerDrafts";
import {
  projectFromDraft,
  saveProject,
  type ProjectDraft,
} from "./createProject";
import { useChatErrorNotices } from "./useChatErrorNotices";
import { useCapabilityWarningNotices } from "./useCapabilityWarningNotices";
import type { ChatIntent, ChatProjectChoice, TimelineItem } from "./types";
import { chatHeaderContext } from "./chatHeader";
import {
  createWorkflowLibraryPort,
  TauriWorkflowCorePort,
  type WorkflowCorePort,
  type WorkflowLibraryPort,
} from "../workbench/corePort";

/**
 * The Chat input field opens at this height in logical pixels; the horizontal
 * separator above it grows or shrinks the field itself. The panel around it
 * (workflow/project row, attachment strip, footer) takes the height it needs.
 */
const DEFAULT_COMPOSER_HEIGHT = 160;
/**
 * The field stays usable even when the separator is dragged to the floor: below
 * roughly this height the toolbar would stop fitting under the text.
 */
const MINIMUM_COMPOSER_HEIGHT = 104;
/**
 * Space the conversation always keeps above the panel. The field may grow to
 * most of the Chat column, but never so far that the timeline disappears —
 * the reserve also covers the panel's own rows and a full attachment strip.
 */
const COMPOSER_TIMELINE_RESERVE = 260;

interface ChatWorkspaceScreenProps {
  readonly corePort?: ChatCorePort;
  readonly pollIntervalMs?: number;
  readonly newChatRequest?: number;
  /** Bumped by the Residents group header to open New Resident. */
  readonly newResidentRequest?: number;
  /** Bumped by the Residents group header to Stop all Residents. */
  readonly stopAllResidentsRequest?: number;
  /** Native confirmation for destructive Resident actions. */
  readonly confirm?: (title: string, body: string) => Promise<boolean>;
  /**
   * Raises an operating-system notification through the native presentation
   * adapter. A Resident that stops itself while the window is not focused is
   * exactly what this exists for.
   */
  readonly notify?: (title: string, body: string) => void;
  readonly historyActionRequest?: ChatHistoryActionRequest | null;
  readonly active?: boolean;
  readonly onReveal?: (after: () => void) => void;
  readonly workflowPort?: Pick<WorkflowCorePort, "snapshot">;
  readonly libraryPort?: WorkflowLibraryPort;
  /** Bumped by any surface that changed the stored workflow library. */
  readonly libraryRevision?: number;
  readonly onRecoveryPendingChange?: (pending: boolean) => void;
  readonly onRuntimeSnapshotChange?: (
    snapshot: RuntimeSnapshot,
    state: { readonly stale: boolean; readonly pending: boolean },
  ) => void;
  /** Persisted Run-details separator position, applied once when it arrives. */
  readonly storedInspectorWidth?: number;
  readonly onInspectorWidthChange?: (width: number) => void;
  /** Global delegated-subagent tab presentation preference. */
  readonly subagentView?: SubagentViewPreference;
  /**
   * The operating system's own file and folder choosers. A browse question
   * opens them while its dialog is up; without them the dialog says so.
   */
  readonly pickPath?: (
    kind: "file" | "folder",
    extensions: readonly string[],
  ) => Promise<string | null>;
}

export interface ChatHistoryActionRequest {
  readonly requestId: number;
  readonly type: "select_chat" | "set_chat_pinned" | "delete_chat" | "fork";
  readonly targetId: string;
  readonly pinned?: boolean;
}

/** Complete projected Chat surface connected to the native trusted-core adapter. */
export function ChatWorkspaceScreen({
  corePort,
  pollIntervalMs,
  newChatRequest = 0,
  newResidentRequest = 0,
  stopAllResidentsRequest = 0,
  confirm,
  notify,
  historyActionRequest = null,
  active = true,
  onReveal,
  workflowPort,
  libraryPort,
  libraryRevision = 0,
  onRecoveryPendingChange,
  onRuntimeSnapshotChange,
  storedInspectorWidth,
  onInspectorWidthChange,
  subagentView = DEFAULT_SUBAGENT_VIEW,
  pickPath,
}: ChatWorkspaceScreenProps): React.JSX.Element {
  // Which optional transcript entries are shown. Presentation-only and
  // session-scoped; the Run records the same evidence either way. The same
  // predicate is handed to the runtime so its older-page loader keeps fetching
  // until the *shown* transcript actually grows, instead of stopping on a page
  // the filter hides.
  const [outputFilter, setOutputFilter] =
    useState<ChatOutputFilterState>(defaultChatOutputFilter);
  const filterFeed = useCallback(
    (items: readonly TimelineItem[]) =>
      filterTimelineItems(items, outputFilter),
    [outputFilter],
  );
  // With the transcript filtered, one older read must reveal several shown
  // entries so fast scrolling does not advance them one at a time; the
  // unfiltered path keeps the single-entry target and its current behaviour.
  const olderPageTarget =
    outputFilter.thinking && outputFilter.tools ? 1 : FILTERED_OLDER_TARGET;
  const runtime = useChatRuntime(
    corePort,
    pollIntervalMs,
    filterFeed,
    olderPageTarget,
  );
  const commandIds = useMemo(() => new ChatWorkspaceController(), []);
  // Resident facts are operational, not canonical timeline: they are read while
  // this workspace is visible and only for a selected Resident.
  const residentMode = (runtime.snapshot?.chat.mode ?? "chat") === "resident";
  const resident = useResidentSnapshot(
    runtime.port,
    runtime.snapshot?.chat.chatId ?? null,
    active && residentMode,
    // Production leaves this undefined and keeps the 2 s Resident poll; a test
    // states its own cadence instead of waiting two seconds per read.
    pollIntervalMs,
  );
  const [newResidentOpen, setNewResidentOpen] = useState(false);
  const [residentPanelOpen, setResidentPanelOpen] = useState(false);
  // A Resident that stops itself while the user is elsewhere is announced once
  // per transition; the 2 s poll never raises a second notice.
  useResidentNotifications(resident.snapshot, notify);
  const handledNewResidentRequest = useRef(0);
  const handledStopAllRequest = useRef(0);
  const composerDrafts = useMemo(() => new ComposerDrafts(), []);
  const contextSave = useRef<{ fingerprint: string; intent: ChatIntent; version: number } | null>(null);
  const [inspectorOpen, setInspectorOpen] = useState(true);
  const inspector = usePaneWidth(320, 280, 420, storedInspectorWidth);
  const { width: inspectorWidth, setWidth: setInspectorWidth } = inspector;
  // The Chat input panel's height is set by the horizontal separator at its
  // top. It opens at a comfortable default and can grow to nearly the whole
  // Chat column; the timeline always keeps a usable strip above it.
  const [chatMainElement, setChatMainElement] = useState<HTMLElement | null>(null);
  const [chatMainHeight, setChatMainHeight] = useState(0);
  useLayoutEffect(() => {
    if (chatMainElement === null) return;
    const measure = () => setChatMainHeight(chatMainElement.clientHeight);
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(chatMainElement);
    return () => observer.disconnect();
  }, [chatMainElement]);
  const [composerHeight, setComposerHeight] = useState(DEFAULT_COMPOSER_HEIGHT);
  const composerMaxHeight = Math.max(
    MINIMUM_COMPOSER_HEIGHT,
    chatMainHeight - COMPOSER_TIMELINE_RESERVE,
  );
  const effectiveComposerHeight = Math.min(composerHeight, composerMaxHeight);
  // A project created from the composer's Project dropdown is saved through the
  // same settings document Settings edits; the projection is then refreshed so
  // the dropdown carries the new project before the composer selects it.
  const createProjectFromComposer = useCallback(
    async (draft: ProjectDraft): Promise<ChatProjectChoice> => {
      const project = await saveProject(projectFromDraft(draft));
      await runtime.resynchronize();
      return {
        projectId: project.id,
        name: project.name,
        workspaceKind: project.workspace.kind,
      };
    },
    [runtime],
  );
  const chatLayoutRef = useRef<HTMLElement>(null);
  const inspectorRef = inspector.ref;
  const attachChatLayout = useCallback((element: HTMLElement | null) => {
    chatLayoutRef.current = element;
    inspectorRef(element);
  }, [inspectorRef]);
  const previewInspectorWidth = useCallback((width: number) => {
    chatLayoutRef.current?.style.setProperty(
      "--aw-inspector-width",
      `${width}px`,
    );
  }, []);
  const [selectedTimelineId, setSelectedTimelineId] = useState<string | null>(null);
  // A stopped Run is reported persistently in the workspace, not only as a
  // transient notice the user can miss. The banner clears when a later turn
  // succeeds or the user dismisses it, never silently.
  const [dismissedRunFailure, setDismissedRunFailure] = useState<string | null>(null);
  const nativeWorkflowPort = useMemo(
    () =>
      workflowPort ??
      ("__TAURI_INTERNALS__" in window ? new TauriWorkflowCorePort() : null),
    [workflowPort],
  );
  const [workflows, setWorkflows] = useState<readonly WorkflowOption[]>([]);
  const [defaultWorkflowId, setDefaultWorkflowId] = useState<string | null>(null);
  const [selectedWorkflowId, setSelectedWorkflowId] = useState<string | null>(
    null,
  );
  const [workflowReadinessError, setWorkflowReadinessError] = useState<
    string | null
  >(null);
  const [stopPending, setStopPending] = useState(false);
  const [reloadToolsPending, setReloadToolsPending] = useState(false);
  const [toolsReloadNotice, setToolsReloadNotice] = useState<string | null>(null);
  const [mcpDialogOpen, setMcpDialogOpen] = useState(false);
  // The question dialog is a focused surface over the durable question card:
  // dismissing it never answers the question and never hides the card.
  const [openQuestionId, setOpenQuestionId] = useState<string | null>(null);
  // Why a submitted answer was not sent. The question stays the answerable
  // surface until the core commits the answer, so a dropped or refused answer
  // must never look like a submitted one.
  const [answerNotAccepted, setAnswerNotAccepted] = useState<string | null>(null);
  const [dismissedQuestions, setDismissedQuestions] = useState<
    ReadonlySet<string>
  >(() => new Set());
  const autoOpenedQuestion = useRef<string | null>(null);
  const handledNewChatRequest = useRef(0);
  const handledHistoryActionRequest = useRef(0);
  const wasActive = useRef(active);
  const chatPanelId = useId();
  const snapshot = runtime.snapshot;
  const projectedRecoveryPending = snapshot?.chat.recoveryPending;
  const projectedChatId = snapshot?.chat.chatId;
  const resolvedContextModel = useContextModel(runtime.contextModel, projectedChatId,
    snapshot?.chat.workflowId ?? selectedWorkflowId, snapshot?.contextModel, active);
  const timelineItems = useMemo(
    () => projectSemanticTimeline(runtime.events),
    [runtime.events],
  );
  const feedItems = useMemo(() => conversationFeed(timelineItems, runtime.firstSequence), [timelineItems, runtime.firstSequence]);
  // The transcript copy the filter controls. Run details and the question
  // dialog keep reading the unfiltered `timelineItems`.
  const displayItems = useMemo(
    () => filterTimelineItems(feedItems, outputFilter),
    [feedItems, outputFilter],
  );
  // Delegated children: the durable frame catalog merged with the live facts,
  // and the per-Chat tab set that filters the same Run history for one child.
  const subagentTabs = useMemo(() => new SubagentTabMemory(), []);
  const [, setSubagentTabRevision] = useState(0);
  const tabChatId = projectedChatId ?? "";
  const tabState = subagentTabs.state(tabChatId);
  const updateTabs = useCallback(
    (update: (state: SubagentTabState) => SubagentTabState) => {
      if (tabChatId === "") return;
      subagentTabs.set(tabChatId, update(subagentTabs.state(tabChatId)));
      setSubagentTabRevision((revision) => revision + 1);
    },
    [subagentTabs, tabChatId],
  );
  const subagentEntries = useMemo(
    () => chatSubagentCatalog(snapshot?.subagents, runtime.events),
    [snapshot?.subagents, runtime.events],
  );
  const activeChild =
    tabState.active === null
      ? null
      : (subagentEntry(subagentEntries, tabState.active) ?? null);
  const observedChildren = useRef<{ chatId: string; seen: Set<string> }>({
    chatId: "",
    seen: new Set(),
  });
  const childStatuses = useRef<{ chatId: string; statuses: Map<string, string> }>({
    chatId: "",
    statuses: new Map(),
  });
  useEffect(() => {
    if (tabChatId === "") return;
    if (observedChildren.current.chatId !== tabChatId) {
      // Returning to a Chat rebuilds its remembered tab set; only children
      // created while this workspace observes the Chat may auto-open.
      observedChildren.current = {
        chatId: tabChatId,
        seen: new Set(subagentEntries.map((entry) => entry.childId)),
      };
      return;
    }
    const seen = observedChildren.current.seen;
    const created = subagentEntries.filter((entry) => !seen.has(entry.childId));
    for (const entry of created) seen.add(entry.childId);
    if (!subagentView.autoOpen || created.length === 0) return;
    updateTabs((state) =>
      created.reduce(
        (current, entry) => openSubagentTabInBackground(current, entry.childId),
        state,
      ),
    );
  }, [subagentEntries, subagentView.autoOpen, tabChatId, updateTabs]);
  useEffect(() => {
    if (tabChatId === "") return;
    if (childStatuses.current.chatId !== tabChatId) {
      childStatuses.current = {
        chatId: tabChatId,
        statuses: new Map(
          subagentEntries.map((entry) => [entry.childId, entry.status]),
        ),
      };
      return;
    }
    const statuses = childStatuses.current.statuses;
    const terminal: string[] = [];
    for (const entry of subagentEntries) {
      const previous = statuses.get(entry.childId);
      statuses.set(entry.childId, entry.status);
      if (
        subagentView.autoClose &&
        previous === "running" &&
        entry.status !== "running"
      ) {
        terminal.push(entry.childId);
      }
    }
    if (terminal.length === 0) return;
    updateTabs((state) =>
      terminal.reduce(
        (current, childId) => autoCloseSubagentTab(current, childId),
        state,
      ),
    );
  }, [subagentEntries, subagentView.autoClose, tabChatId, updateTabs]);
  const childFeed = useSubagentFeed(
    runtime.port,
    tabChatId,
    activeChild?.childId ?? "",
    snapshot?.throughSequence ?? 0,
    runtime.events,
    active && activeChild !== null,
  );
  const childItems = useMemo(
    () =>
      activeChild === null
        ? []
        : conversationFeed(
            projectSemanticTimeline(
              withEventSupport(childFeed.events, childFeed.support),
            ),
            childFeed.firstSequence,
          ),
    [activeChild, childFeed.events, childFeed.firstSequence, childFeed.support],
  );
  const pendingQuestion = useMemo(() => {
    // The newest unanswered question drives the dialog: it is the one the Run
    // is waiting on. An earlier question that is still pending stays answerable
    // from its own card instead of hiding the new one, which would leave the
    // Run parked with a dialog the user is never shown.
    for (let index = timelineItems.length - 1; index >= 0; index -= 1) {
      const item = timelineItems[index];
      if (item !== undefined && item.kind === "question" && item.status === "pending")
        return item;
    }
    return null;
  }, [timelineItems]);
  useEffect(() => {
    const id = pendingQuestion?.id ?? null;
    if (id === null || dismissedQuestions.has(id) || autoOpenedQuestion.current === id)
      return;
    // A newly asked question raises its dialog once. A question the user closed
    // stays on its card and is never raised again on its own.
    autoOpenedQuestion.current = id;
    setAnswerNotAccepted(null);
    setOpenQuestionId(id);
  }, [dismissedQuestions, pendingQuestion]);
  const dialogQuestion = useMemo(() => {
    if (openQuestionId === null) return null;
    const item = timelineItems.find(
      (candidate) => candidate.id === openQuestionId && candidate.kind === "question",
    );
    if (item === undefined || item.status !== "pending") return null;
    return questionFromMetadata(item.metadata, item.id) ?? null;
  }, [openQuestionId, timelineItems]);
  useEffect(() => {
    // An answered or cancelled question closes its dialog by itself.
    if (openQuestionId !== null && dialogQuestion === null)
      setOpenQuestionId(null);
  }, [dialogQuestion, openQuestionId]);
  const answerQuestion = useCallback(
    async (
      questionId: string,
      answer: QuestionAnswerInput,
    ): Promise<boolean> =>
      // The answer is delivered with whatever version this projection holds: the
      // core treats the durable question as the authority for an answer, so a
      // resynchronization is neither required nor allowed to block the decision.
      runtime.dispatch({
        type: "question",
        commandId: commandIds.createIntent("enqueue").commandId,
        targetId: projectedChatId ?? "",
        questionId,
        ...answer,
      }),
    [commandIds, projectedChatId, runtime],
  );
  const dismissQuestion = useCallback((questionId: string) => {
    setDismissedQuestions((current) => new Set(current).add(questionId));
    setAnswerNotAccepted(null);
    setOpenQuestionId(null);
  }, []);
  const openChildTab = useCallback(
    (childId: string) => updateTabs((state) => openSubagentTab(state, childId)),
    [updateTabs],
  );
  const childForCall = useCallback(
    (callId: string) =>
      subagentEntries.find((entry) => entry.parentCallId === callId)?.childId,
    [subagentEntries],
  );
  // A tab switch is a different conversation scope; the Run-details selection
  // belongs to the tab it was made in.
  useEffect(() => {
    setSelectedTimelineId(null);
  }, [tabState.active]);
  const liveTurnRunning = useMemo(
    () => snapshot !== null && (snapshot.activeChatIds?.includes(snapshot.chat.chatId) === true
      || (hasOpenSemanticSpan(runtime.events)
        && (snapshot.chat.phase !== "awaiting_approval" || runtime.pendingCommandIds.size > 0))),
    [runtime.events, snapshot, runtime.pendingCommandIds.size],
  );
  const inspect = () => {
    const reveal = () => { setSelectedTimelineId(null); setInspectorOpen(true); };
    if (onReveal) onReveal(reveal); else reveal();
  };
  useChatErrorNotices(
    runtime.events,
    snapshot !== null,
    projectedChatId ?? null,
    runtime.stale || projectedRecoveryPending ? null : runtime.error,
    runtime.pendingCommandIds.size > 0,
    inspect,
  );
  useCapabilityWarningNotices(runtime.events, snapshot !== null, projectedChatId ?? null);
  useProjectedNotification("Chat", "chat-connection", "connection", !runtime.stale ? null : {
    route: "chat", summary: "Projection disconnected.", detail: runtime.error?.message ?? "The last known state remains visible. Changes are disabled until resynchronized.", severity: "warning", lifetime: { kind: "condition", conditionId: "chat-projection" },
    action: { label: "Resync", disabled: runtime.pendingCommandIds.size > 0, run: () => void runtime.resynchronize() },
  });
  useProjectedNotification("Chat", "chat-answer", "answer", answerNotAccepted === null ? null : {
    route: "chat", summary: answerNotAccepted, severity: "error", lifetime: { kind: "condition", conditionId: "chat-answer" },
  });
  useProjectedNotification("Chat", "chat-recovery", "recovery", !projectedRecoveryPending ? null : {
    route: "chat", summary: "Your reply was interrupted.", severity: "action", lifetime: { kind: "condition", conditionId: `chat-recovery:${projectedChatId}` },
    action: { label: "Review", run: () => { const reveal = () => chatLayoutRef.current?.querySelector<HTMLButtonElement>(".chat-notice-card--decision .chat-notice-actions button")?.focus(); if (onReveal) onReveal(reveal); else reveal(); } },
  });
  useProjectedNotification("Chat", `chat:${projectedChatId ?? "startup"}`, "command", runtime.stale || runtime.pendingCommandIds.size === 0 ? null : {
    route: "chat", summary: "Working on your request…", severity: "progress", lifetime: { kind: "operation", operationId: [...runtime.pendingCommandIds].join(":") },
  });

  // The saved-workflow library is re-read whenever this surface becomes active
  // or another surface reports a change. A workflow created or renamed after
  // this Chat mounted must still appear in the composer's Workflow list.
  useEffect(() => {
    if (!active) return;
    const port: WorkflowLibraryPort =
      libraryPort ?? createWorkflowLibraryPort();
    let current = true;
    void port
      .snapshot()
      .then((library) => {
        if (!current) return;
        const entries = library.entries.map((entry) => ({
          id: entry.id,
          name: entry.name,
        }));
        setWorkflows(entries);
        setDefaultWorkflowId(library.defaultWorkflowId);
        setSelectedWorkflowId((currentId) =>
          currentId !== null &&
          entries.some((entry) => entry.id === currentId)
            ? currentId
            : library.defaultWorkflowId,
        );
      })
      .catch((failure: unknown) => {
        if (current)
          // Keep the last known entries usable; the failure is reported instead
          // of blanking a projectable list.
          setWorkflowReadinessError(
            failure instanceof Error
              ? `Could not load the workflow library: ${failure.message}`
              : "Could not load the workflow library.",
          );
      });
    return () => {
      current = false;
    };
  }, [libraryPort, libraryRevision, active]);
  useEffect(() => {
    const reentered = active && !wasActive.current;
    wasActive.current = active;
    if (reentered) void runtime.resynchronize();
  }, [active, runtime.resynchronize]);
  useEffect(() => {
    if (!active) return;
    // A locked Chat runs the workflow it froze; the library entry that id may
    // point at now (renamed, edited, or deleted) cannot make that Chat
    // unrunnable, so readiness is a first-input concern only.
    if (snapshot?.chat.lockedWorkflow) {
      setWorkflowReadinessError(null);
      return;
    }
    if (nativeWorkflowPort === null || selectedWorkflowId === null) {
      setWorkflowReadinessError(null);
      return;
    }
    let current = true;
    setWorkflowReadinessError(null);
    void nativeWorkflowPort
      .snapshot(selectedWorkflowId)
      .then(({ editable, executionVerdict }) => {
        if (!current) return;
        if (!editable) {
          setWorkflowReadinessError(
            "The selected workflow uses a read-only schema and cannot run.",
          );
          return;
        }
        // The notice names the core's verdict for the workflow the user
        // selected, never the library default: an unrelated broken default
        // workflow must not warn about this Chat. Send stays enabled and the
        // core still refuses a start with the same rule and remedy.
        if (executionVerdict != null && !executionVerdict.executable) {
          const rule = executionVerdict.rule ?? "this workflow cannot run";
          setWorkflowReadinessError(
            executionVerdict.remedy != null && executionVerdict.remedy !== ""
              ? `${rule} — ${executionVerdict.remedy}`
              : rule,
          );
          return;
        }
      })
      .catch(() => {
        if (current) {
          setWorkflowReadinessError(
            "The selected workflow could not be checked; resynchronize before sending.",
          );
        }
      });
    return () => {
      current = false;
    };
  }, [active, nativeWorkflowPort, selectedWorkflowId, snapshot?.chat.lockedWorkflow]);
  useEffect(() => {
    if (projectedRecoveryPending !== undefined)
      onRecoveryPendingChange?.(projectedRecoveryPending);
  }, [onRecoveryPendingChange, projectedRecoveryPending]);
  useEffect(() => {
    setSelectedTimelineId(null);
    setStopPending(false);
    // The panel edits the Resident it was opened for; a Chat switch can never
    // retarget it at another one.
    setResidentPanelOpen(false);
  }, [projectedChatId]);
  useEffect(() => {
    if (!liveTurnRunning) setStopPending(false);
  }, [liveTurnRunning]);
  useEffect(() => {
    if (
      newChatRequest <= handledNewChatRequest.current ||
      runtime.snapshot === null
    )
      return;
    handledNewChatRequest.current = newChatRequest;
    setSelectedTimelineId(null);
    void runtime.dispatch(commandIds.createIntent("new_chat"));
  }, [commandIds, newChatRequest, runtime]);
  useEffect(() => {
    if (
      newResidentRequest <= handledNewResidentRequest.current ||
      runtime.snapshot === null
    )
      return;
    handledNewResidentRequest.current = newResidentRequest;
    setNewResidentOpen(true);
  }, [newResidentRequest, runtime]);
  useEffect(() => {
    if (
      stopAllResidentsRequest <= handledStopAllRequest.current ||
      runtime.snapshot === null
    )
      return;
    handledStopAllRequest.current = stopAllResidentsRequest;
    // The natives confirm this action before it reaches the Chat surface.
    void runtime
      .dispatch(commandIds.createIntent("resident_stop_all"))
      .then((accepted) => {
        if (accepted) void resident.refresh();
      });
  }, [commandIds, resident.refresh, runtime, stopAllResidentsRequest]);
  useEffect(() => {
    if (
      historyActionRequest === null ||
      historyActionRequest.requestId <= handledHistoryActionRequest.current ||
      runtime.snapshot === null
    )
      return;
    handledHistoryActionRequest.current = historyActionRequest.requestId;
    const created = commandIds.createIntent(
      historyActionRequest.type,
      historyActionRequest.targetId,
    );
    const intent: ChatIntent =
      created.type === "set_chat_pinned"
        ? { ...created, pinned: historyActionRequest.pinned ?? false }
        : created;
    void runtime.dispatch(intent);
  }, [commandIds, historyActionRequest, runtime]);
  useEffect(() => {
    if (runtime.snapshot !== null)
      onRuntimeSnapshotChange?.(runtime.snapshot, {
        stale: runtime.stale,
        pending: runtime.pendingCommandIds.size > 0,
      });
  }, [
    onRuntimeSnapshotChange,
    runtime.pendingCommandIds.size,
    runtime.snapshot,
    runtime.stale,
  ]);
  if (runtime.loading && snapshot === null)
    return (
      <>
        <section className="chat-layout"><main className="chat-main"><ChatBusy label="Opening your chats…" /></main></section>
      </>
    );
  if (snapshot === null)
    return (
      <>
        <section className="route-error" role="alert">
          <h2>Chat projection unavailable</h2>
          <button
            type="button"
            title="Retry the trusted-core projection query"
            onClick={() => void runtime.resynchronize()}
          >
            Retry
          </button>
        </section>
      </>
    );
  const chat = snapshot.chat;
  const isResident = chat.mode === "resident";
  // A completed Resident, and a pause the user did not ask for, cannot take a
  // message; `paused(user)` can, because the core resumes it as part of the
  // command. The composer shows this before Send instead of after a refusal.
  const residentGate = isResident ? residentComposerGate(resident.snapshot) : null;
  const residentPending = runtime.pendingCommandIds.size > 0;
  const dispatchResident = (
    type: "resident_pause" | "resident_resume" | "resident_stop_pass",
  ) => {
    void runtime
      .dispatch(commandIds.createIntent(type, chat.chatId))
      .then((accepted) => {
        if (accepted) void resident.refresh();
      });
  };
  const clearResidentQueue = () => {
    const intent: ChatIntent = {
      type: "resident_clear_queue",
      commandId: createDurableCommandId("chat"),
      targetId: chat.chatId,
    };
    void runtime.dispatch(intent).then((accepted) => {
      if (accepted) void resident.refresh();
    });
  };
  // Run now is an ordinary admitted queue item: the core renders the prompt
  // when the UI supplies none, and the supervisor dispatches it on its next
  // tick. It is never a second execution path.
  const startResidentNow = async (prompt?: string): Promise<boolean> => {
    const accepted = await runtime.dispatch({
      type: "resident_run_now",
      commandId: createDurableCommandId("chat"),
      targetId: chat.chatId,
      ...(prompt === undefined ? {} : { prompt }),
    });
    if (accepted) await resident.refresh();
    return accepted;
  };
  // Restart is one confirmed action: the core stops the current pass, creates a
  // fresh Run from the current configuration and selects it in the navigation
  // index. The workspace then follows that selection; it never refreshes or
  // navigates by itself.
  const restartResident = async (): Promise<void> => {
    if (confirm !== undefined) {
      const accepted = await confirm(
        "Restart Resident?",
        "Stop the current pass, start a fresh Run with the current workflow and tools, and keep the previous conversation as restarted history.",
      );
      if (!accepted) return;
    }
    await runtime.dispatch(
      commandIds.createIntent("resident_restart", chat.chatId),
    );
  };
  // A superseded Run records its successor on its own stream. The link is
  // offered only when that fact is inside the loaded window: an absent event
  // means the successor is unknown, never a guessed Chat.
  const residentSuccessorChatId = (() => {
    for (let index = runtime.events.length - 1; index >= 0; index -= 1) {
      const event = runtime.events[index];
      if (event === undefined || event.kind !== "chat.resident-restarted")
        continue;
      const newChatId = (event.payload as { newChatId?: unknown } | null)
        ?.newChatId;
      return typeof newChatId === "string" && newChatId !== ""
        ? newChatId
        : null;
    }
    return null;
  })();
  const openResidentSuccessor = (chatId: string) => {
    void runtime.dispatch(commandIds.createIntent("select_chat", chatId));
  };
  // Source and settings edits cross the same ordinary command surface as every
  // other Resident action. The panel reports a refusal and keeps its values,
  // and a committed write is re-read before the next poll would show it.
  const updateResidentSource = async (
    source: ResidentSourceInput,
  ): Promise<boolean> => {
    const accepted = await runtime.dispatch({
      type: "resident_source_upsert",
      commandId: createDurableCommandId("chat"),
      targetId: chat.chatId,
      source,
    });
    if (accepted) await resident.refresh();
    return accepted;
  };
  const deleteResidentSource = async (
    sourceId: string,
  ): Promise<boolean> => {
    const accepted = await runtime.dispatch({
      type: "resident_source_delete",
      commandId: createDurableCommandId("chat"),
      targetId: chat.chatId,
      sourceId,
    });
    if (accepted) await resident.refresh();
    return accepted;
  };
  const updateResidentSettings = async (
    settings: ResidentSettingsPayload,
  ): Promise<boolean> => {
    const accepted = await runtime.dispatch({
      type: "resident_settings_update",
      commandId: createDurableCommandId("chat"),
      targetId: chat.chatId,
      settings,
    });
    if (accepted) await resident.refresh();
    return accepted;
  };
  // The Resident's Telegram bot is its own command: a token stays in the
  // credential vault, and the panel sends only the verified reference.
  const updateResidentTelegram = async (
    telegram: ResidentTelegramPayload,
  ): Promise<boolean> => {
    const accepted = await runtime.dispatch({
      type: "resident_telegram_update",
      commandId: createDurableCommandId("chat"),
      targetId: chat.chatId,
      telegram,
    });
    if (accepted) await resident.refresh();
    return accepted;
  };
  // Deletion reuses the ordinary Chat command; the Resident store is removed
  // before the stream head by the existing delete path.
  const deleteResident = () => {
    void runtime.dispatch(commandIds.createIntent("delete_chat", chat.chatId));
  };
  const createResident = async (payload: NewResidentPayload): Promise<void> => {
    const accepted = await runtime.dispatch({
      type: "new_resident",
      commandId: createDurableCommandId("chat"),
      resident: payload,
    });
    if (!accepted)
      throw new Error(
        "The Resident was not created; the core's reason is reported in the status bar.",
      );
  };
  const runFailure = (() => {
    const failed = runtime.events.filter(
      (event) => event.kind === "execution.failed" && event.eventId !== dismissedRunFailure,
    );
    const latest = failed.at(-1);
    if (latest === undefined) return null;
    const payload = latest.payload as { title?: unknown; body?: unknown; recoveryAbandoned?: boolean };
    if (payload.recoveryAbandoned) return null;
    return {
      id: latest.eventId,
      title: typeof payload.title === "string" ? payload.title : "The Run stopped.",
      body:
        typeof payload.body === "string"
          ? payload.body
          : "The trusted core recorded this failure. Inspect Run details for the exact record.",
    };
  })();
  const dismissRunFailure = (id: string) => setDismissedRunFailure(id);
  const visibleChat = liveTurnRunning && !chat.recoveryPending
    ? { ...chat, phase: "running" as const }
    : chat;
  const canStop = controlsFor(visibleChat).includes("cancel") && !chat.recoveryPending;
  const stop = () => {
    if (stopPending) return;
    setStopPending(true);
    void runtime.dispatch(commandIds.createIntent("cancel", chat.chatId)).finally(() => setStopPending(false));
  };
  const reloadTools = async () => {
    if (reloadToolsPending || runtime.port.reloadTools === undefined) return;
    setReloadToolsPending(true);
    setToolsReloadNotice(null);
    try {
      const message = await runtime.port.reloadTools(chat.chatId);
      await runtime.resynchronize();
      setToolsReloadNotice(message);
    } catch (failure) {
      setToolsReloadNotice(
        `Could not reload tools: ${failure instanceof Error ? failure.message : String(failure)}`,
      );
    } finally {
      setReloadToolsPending(false);
    }
  };
  const cardAction = (
    action: NonNullable<TimelineItem["action"]>,
    targetId: string,
    details?: ApprovalActionDetails,
  ) => {
    if (action === "answer") {
      // Answering a question opens its dialog; the answer itself is a typed
      // intent the dialog sends once the user confirms it.
      setOpenQuestionId(targetId);
      setDismissedQuestions((current) => {
        const next = new Set(current);
        next.delete(targetId);
        return next;
      });
      return;
    }
    const intent = timelineActionIntent(
      action,
      targetId,
      commandIds.createIntent(
        action === "approve" || action === "reject" ? "approval" : action,
      ).commandId,
      details,
    );
    void runtime.dispatch(intent);
  };
  const selectTimelineItem = (id: string | null) => {
    setSelectedTimelineId(id);
    setInspectorOpen(true);
  };
  // A pass marker's "Show result" opens the activity its range starts at. A
  // result outside the loaded window clears the selection, which is the
  // whole-Run summary rather than a stale activity.
  const revealResult = (sequence: number) => {
    const match = [...timelineItems]
      .reverse()
      .find(
        (item) => item.sequence !== undefined && item.sequence <= sequence,
      );
    setSelectedTimelineId(match?.id ?? null);
    setInspectorOpen(true);
  };
  const chatContext = chatHeaderContext(chat);
  return (
    <section
      ref={attachChatLayout}
      className={`chat-layout ${inspectorOpen ? "with-inspector" : ""}`}
      style={
        inspectorOpen
          ? ({
              "--aw-inspector-width": `${inspectorWidth}px`,
            } as React.CSSProperties)
          : undefined
      }
    >
      <main className="chat-main" ref={setChatMainElement}>
        <header className="chat-view-header">
          <div>
            <p className="eyebrow">{chat.scope.toUpperCase()}</p>
            <div className="chat-title-line">
              <h1>{chat.title}</h1>
              {chatContext.length > 0 && <span>{chatContext.join(" · ")}</span>}
            </div>
          </div>
          <div className="run-actions">
            {activeChild !== null && canStop && (
              <button type="button" title="Stop the current Chat response and its work" onClick={stop}>
                {stopPending ? "Stopping response" : "Stop response"}
              </button>
            )}
            <ChatOutputFilter value={outputFilter} onChange={setOutputFilter} />
            <button
              type="button"
              title="Add or change MCP servers and enable them directly in this Chat"
              onClick={() => setMcpDialogOpen(true)}
            >
              MCP servers
            </button>
            <button
              type="button"
              disabled={reloadToolsPending || runtime.stale || runtime.port.reloadTools === undefined}
              title="Reload MCP tools and server state from current Settings and workflow for this Chat"
              onClick={() => void reloadTools()}
            >
              {reloadToolsPending ? "Reloading tools…" : "Reload tools"}
            </button>
            <button
              aria-pressed={inspectorOpen}
              title="Show or hide Run details"
              type="button"
              onClick={() => setInspectorOpen((open) => !open)}
            >
              Run details
            </button>
          </div>
        </header>
        {toolsReloadNotice !== null && (
          <div className="chat-tool-reload-status" role="status">
            <span>{toolsReloadNotice}</span>
            <button type="button" onClick={() => setToolsReloadNotice(null)}>Dismiss</button>
          </div>
        )}
        {mcpDialogOpen && (
          <ChatMcpDialog
            pickCommand={pickPath ? () => pickPath("file", []) : undefined}
            onCancel={() => setMcpDialogOpen(false)}
            onSaved={async () => {
              try {
                const message = await runtime.port.reloadTools?.(chat.chatId);
                await runtime.resynchronize();
                setToolsReloadNotice(
                  message ?? "MCP servers saved and enabled for this Chat.",
                );
              } catch (failure) {
                setToolsReloadNotice(
                  `MCP servers saved, but tools could not be reloaded: ${
                    failure instanceof Error ? failure.message : String(failure)
                  }`,
                );
              }
            }}
          />
        )}
        {isResident && (
          <ResidentHeader
            confirm={confirm}
            error={resident.error}
            loading={resident.loading}
            pending={residentPending}
            snapshot={resident.snapshot}
            successorChatId={
              resident.snapshot?.resident.state === "superseded"
                ? residentSuccessorChatId
                : null
            }
            visible={active !== false}
            onDelete={deleteResident}
            onOpenPanel={() => setResidentPanelOpen(true)}
            onOpenSuccessor={openResidentSuccessor}
            onRestart={restartResident}
            onStartNow={() => startResidentNow()}
          />
        )}
        {runFailure !== null ? (
          <ChatNoticeCard
            label="Run stopped"
            severity="failure"
            title={runFailure.title}
            body={runFailure.body}
            actions={
              <>
                <button type="button" onClick={inspect}>
                  Run details
                </button>
                <button type="button" onClick={() => dismissRunFailure(runFailure.id)}>
                  Dismiss
                </button>
              </>
            }
          />
        ) : null}
        {(subagentEntries.length > 0 || activeChild !== null) && (
          <SubagentTabs
            entries={subagentEntries}
            state={tabState}
            panelId={chatPanelId}
            onActivate={(childId) =>
              updateTabs((state) => activateSubagentTab(state, childId))
            }
            onClose={(childId) =>
              updateTabs((state) => closeSubagentTab(state, childId))
            }
          />
        )}
        <div
          className="chat-tabpanel"
          id={chatPanelId}
          role="tabpanel"
          tabIndex={-1}
          aria-labelledby={
            activeChild === null
              ? `${chatPanelId}-tab-chat`
              : `${chatPanelId}-tab-${activeChild.childId}`
          }
        >
          {runtime.loading ? (
            <ChatBusy />
          ) : activeChild !== null ? (
            <SubagentConversation
              entry={activeChild}
              items={childItems}
              selectedId={null}
              onSelect={noopSelect}
              hasOlder={childFeed.hasOlder}
              olderLoading={childFeed.olderLoading}
              olderError={childFeed.olderError}
              loading={childFeed.loading}
              onLoadOlder={childFeed.loadOlder}
              active={active}
            />
          ) : (
            <ConversationTimeline
              key={chat.chatId}
              active={active}
              items={displayItems}
              hideThinking={!outputFilter.thinking}
              selectedId={selectedTimelineId}
              actionsDisabled={runtime.pendingCommandIds.size > 0}
              onSelect={selectTimelineItem}
              onAction={cardAction}
              subagentForCall={childForCall}
              onOpenSubagent={openChildTab}
              onShowResult={revealResult}
              hasOlder={runtime.hasOlderEvents}
              olderLoading={runtime.olderLoading}
              olderError={runtime.olderError}
              onLoadOlder={runtime.loadOlder}
            />
          )}
        </div>
        <div
          className="chat-compose-area"
          style={
            {
              "--aw-composer-height": `${effectiveComposerHeight}px`,
            } as React.CSSProperties
          }
        >
          {isResident && resident.snapshot !== null && (
            <ResidentControlStrip
              confirm={confirm}
              pending={residentPending}
              queueDepth={resident.snapshot.queue.pendingCount}
              state={resident.snapshot.resident.state}
              onClearQueue={clearResidentQueue}
              onPause={() => dispatchResident("resident_pause")}
              onResume={() => dispatchResident("resident_resume")}
              onStopPass={() => dispatchResident("resident_stop_pass")}
            />
          )}
          <PaneSplitter
            className="composer-splitter"
            label="Resize chat input"
            max={composerMaxHeight}
            min={MINIMUM_COMPOSER_HEIGHT}
            orientation="horizontal"
            value={effectiveComposerHeight}
            onChange={setComposerHeight}
          />
          <ChatRecoveryCard key={chat.chatId} chatId={chat.chatId} recoveryPending={chat.recoveryPending}
            runtime={runtime} nextCommandId={() => commandIds.createIntent("resume").commandId} />
        {activeChild === null && (
          <ChatComposer
            drafts={composerDrafts}
            committedEvents={runtime.events}
            key={chat.chatId + (defaultWorkflowId ?? "")}
            subagentsControl={
              <SubagentDialog
                entries={subagentEntries}
                onOpenChild={openChildTab}
              />
            }
            approvalControl={<ApprovalModeSelect compact value={chat.approvalMode ?? "ask_for_approval"}
            disabled={runtime.stale || runtime.pendingCommandIds.size > 0 || liveTurnRunning || chat.recoveryPending}
            onChange={mode => void runtime.dispatch({ type: "approval_mode", commandId: commandIds.createIntent("approval_mode").commandId, targetId: chat.chatId, mode })} />}
          status={<span role="status" className={`run-status ${visibleChat.phase}`}><i />{chat.recoveryPending ? "Reply interrupted" : label(visibleChat.phase)}</span>}
          onStop={controlsFor(visibleChat).includes("cancel") ? stop : undefined}
          stopDisabled={chat.recoveryPending}
          stopRequested={stopPending}
            chat={{...chat,queuedInputs:[...chat.queuedInputs,...runtime.queuedMaintenanceInputs]}}
          todoControl={<TodoControl events={runtime.events} />}
          goalControl={<GoalControl events={runtime.events}
            disabledReason={runtime.stale ? "Resynchronize before changing the goal."
              : chat.recoveryPending ? "Resume or abandon the interrupted turn before changing the goal."
              : null}
            onSubmit={goal => runtime.dispatch({
              type: "set_goal", commandId: commandIds.createIntent("set_goal").commandId, targetId: chat.chatId, goal,
            })} />}
          contextUsage={<ContextUsage events={runtime.events} model={resolvedContextModel}
            onCompact={selection => runtime.dispatch({type:"compact_context", commandId:commandIds.createIntent("enqueue").commandId,targetId:chat.chatId,nodeId:selection.nodeId,baseSequence:selection.sequence})}
            editDisabledReason={runtime.stale ? "Resynchronize before editing context."
              : chat.recoveryPending ? "Resume or abandon the interrupted turn before editing context."
              : runtime.pendingCommandIds.size > 0 || liveTurnRunning || chat.phase === "awaiting_approval"
                ? "Finish or stop the current turn to enable editing." : null}
            onSave={(selection, document) => {
              const fingerprint = JSON.stringify([chat.chatId, selection.nodeId, selection.sequence, document]);
              if (contextSave.current?.fingerprint !== fingerprint) contextSave.current = {
                fingerprint, version: snapshot.version, intent: {
                  type: "edit_context", commandId: commandIds.createIntent("enqueue").commandId, targetId: chat.chatId,
                  nodeId: selection.nodeId, baseSequence: selection.sequence, document,
                },
              };
              return runtime.dispatch(contextSave.current.intent, contextSave.current.version);
            }} />}
          projects={snapshot.projects}
          stale={runtime.stale}
            pending={runtime.loading || ((runtime.pendingCommandIds.size > 0 || snapshot.activeChatIds?.includes(chat.chatId) === true) && !runtime.maintenancePending && runtime.queuedMaintenanceInputs.length === 0)}
          workflows={workflows}
          defaultWorkflowId={defaultWorkflowId}
          workflowReadinessError={workflowReadinessError}
          nextCommandId={() => commandIds.createIntent("enqueue").commandId}
          onWorkflowChange={setSelectedWorkflowId}
          residentBinding={
            isResident && !chat.lockedWorkflow
              ? {
                  workflowId: resident.snapshot?.resident.workflowId ?? null,
                  projectId: resident.snapshot?.resident.projectId ?? null,
                }
              : undefined
          }
          residentPauseGate={residentGate}
          onCreateProject={createProjectFromComposer}
          pickFolder={
            pickPath === undefined
              ? undefined
              : async () => await pickPath("folder", [])
          }
          onSubmit={runtime.dispatch}
        />
        )}
        </div>
      </main>
      {inspectorOpen && (
        <PaneSplitter
          className="inspector-splitter"
          direction={-1}
          label="Resize Run details"
          max={inspector.max}
          min={280}
          value={inspectorWidth}
          onPreview={previewInspectorWidth}
          onChange={(width) => {
            setInspectorWidth(width);
            onInspectorWidthChange?.(width);
          }}
        />
      )}
      {isResident && residentPanelOpen && resident.snapshot !== null && (
        <ResidentPanel
          confirm={confirm}
          pickFolder={
            pickPath === undefined
              ? undefined
              : async () => await pickPath("folder", [])
          }
          pending={residentPending}
          refusal={runtime.error?.message ?? null}
          snapshot={resident.snapshot}
          successorChatId={
            resident.snapshot.resident.state === "superseded"
              ? residentSuccessorChatId
              : null
          }
          onClose={() => setResidentPanelOpen(false)}
          onDelete={deleteResident}
          onDeleteSource={deleteResidentSource}
          onOpenSuccessor={openResidentSuccessor}
          onRestart={restartResident}
          onStartNow={() => startResidentNow()}
          onUpdateSettings={updateResidentSettings}
          onUpdateTelegram={updateResidentTelegram}
          onUpsertSource={updateResidentSource}
        />
      )}
      {newResidentOpen && (
        <NewResidentDialog
          defaultWorkflowId={defaultWorkflowId}
          projects={snapshot.projects}
          workflows={workflows}
          create={createResident}
          onCancel={() => setNewResidentOpen(false)}
          onCreated={() => setNewResidentOpen(false)}
        />
      )}
      {dialogQuestion !== null && (
        <QuestionDialog
          key={dialogQuestion.questionId}
          question={dialogQuestion}
          busy={runtime.pendingCommandIds.size > 0}
          error={
            runtime.stale
              ? "The projection is stale. Resynchronize before answering."
              : null
          }
          pickPath={pickPath}
          onAnswer={(answer) => {
            // A submitted answer closes the dialog immediately: the dialog is a
            // transient surface, and the durable card plus the committed phase
            // remain the source of truth. Delivery is made reliable where the
            // answer is sent, never by holding the dialog open.
            setOpenQuestionId(null);
            void answerQuestion(dialogQuestion.questionId, answer).then(
              (accepted) => {
                if (!accepted)
                  setAnswerNotAccepted(
                    "The answer was not accepted by the core. Resynchronize and answer the question again from its card.",
                  );
              },
            );
          }}
          onDismiss={() => dismissQuestion(dialogQuestion.questionId)}
        />
      )}
      {inspectorOpen && (
        <RunDetailsInspector
          partial={runtime.hasOlderEvents}
          chat={visibleChat}
          events={runtime.events}
          items={timelineItems}
          records={snapshot.evidence}
          selectedId={selectedTimelineId}
          onSelect={selectTimelineItem}
          onClose={() => setInspectorOpen(false)}
        />
      )}
    </section>
  );
}

export function timelineActionIntent(
  action: Exclude<NonNullable<TimelineItem["action"]>, "answer">,
  targetId: string,
  commandId: string,
  details?: import("./approvals").ApprovalActionDetails,
): ChatIntent {
  return action === "approve" || action === "reject"
    ? {
        type: "approval",
        commandId,
        decisionId: targetId,
        approved: action === "approve",
        ...(details ?? {}),
      }
    : { type: action, commandId, targetId };
}

/** A child tab is read-only: it never selects parent Run details. */
function noopSelect(): void {}

function label(phase: string): string {
  if (phase === "waiting_input" || phase === "draft") return "Waiting for input";
  return phase
    .replaceAll("_", " ")
    .replace(/^./, (value) => value.toUpperCase());
}
