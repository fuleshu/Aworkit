/**
 * Resident test fixtures.
 *
 * One Resident read model, with overrides only for the field a test is about,
 * so a protocol shape change breaks here once instead of in every test file.
 */
import type {
  ResidentChatSummary,
  ResidentQueueItem,
  ResidentSnapshot,
  ResidentSource,
  ResidentSourceKind,
  ResidentState,
  ResidentPauseReason,
} from "../../chat/resident";

export function residentSource(
  overrides: Partial<ResidentSource> = {},
): ResidentSource {
  const kind: ResidentSourceKind = overrides.kind ?? "interval";
  return {
    sourceId: "source.1",
    kind,
    enabled: true,
    config: kind === "interval" ? { intervalSeconds: 900, jitterSeconds: 0 } : {},
    prompt: null,
    nextDueAtEpochMs: Date.now() + 15 * 60_000,
    lastFiredAtEpochMs: null,
    watchingSinceEpochMs: null,
    ...overrides,
  };
}

export function queueItem(
  overrides: Partial<ResidentQueueItem> = {},
): ResidentQueueItem {
  return {
    itemId: "item.1",
    sourceId: "source.1",
    origin: "interval",
    groupKey: "tick:source.1",
    prompt: "Check the inbox",
    promptPreview: "Check the inbox",
    payload: {},
    status: "pending",
    promptId: null,
    createdAtEpochMs: Date.now(),
    startedAtEpochMs: null,
    ...overrides,
  };
}

export function residentSnapshot(options: {
  readonly state?: ResidentState;
  readonly pauseReason?: ResidentPauseReason | null;
  readonly pauseDetail?: string | null;
  readonly queueDepth?: number;
  readonly sources?: readonly ResidentSource[];
  readonly unpriced?: boolean;
  readonly totalMicros?: number;
  readonly budgetMicros?: number;
  readonly dailyBudgetUsdPerDay?: number | null;
  readonly providerFailureStreak?: number;
  /** The Resident's standing prompt, or null when it has none. */
  readonly prompt?: string | null;
  readonly chatId?: string;
  /** The bound loopback address, or null while no listener is up. */
  readonly apiAddress?: string | null;
} = {}): ResidentSnapshot {
  const state = options.state ?? "idle";
  const queueDepth = options.queueDepth ?? 0;
  return {
    resident: {
      chatId: options.chatId ?? "chat.resident",
      runId: "run.resident",
      title: "Nightly audit",
      workflowId: "workflow.audit",
      projectId: null,
      state,
      pauseReason: options.pauseReason ?? null,
      pauseDetail: options.pauseDetail ?? null,
      providerFailureStreak: options.providerFailureStreak ?? 0,
      providerRetryLimit: 10,
      dailyBudgetUsdPerDay:
        options.dailyBudgetUsdPerDay ??
        (options.budgetMicros == null ? null : options.budgetMicros / 1_000_000),
      prompt: options.prompt ?? null,
      createdAtEpochMs: 1_700_000_000_000,
      updatedAtEpochMs: 1_700_000_000_000,
      lastPassStartedAtEpochMs: null,
      lastPassFinishedAtEpochMs: null,
      lastPassOutcome: null,
    },
    sources: [...(options.sources ?? [residentSource()])],
    queue: {
      pendingCount: queueDepth,
      running:
        state === "running"
          ? queueItem({ itemId: "item.running", status: "running" })
          : null,
      pending: Array.from({ length: queueDepth }, (_, index) =>
        queueItem({ itemId: `item.${index + 1}` }),
      ),
    },
    usageToday: {
      localDay: "2026-12-06",
      modelMicros: options.totalMicros ?? 0,
      toolMicros: 0,
      totalMicros: options.totalMicros ?? 0,
      passes: 0,
      budgetMicros: options.budgetMicros ?? null,
      remainingMicros:
        options.budgetMicros == null
          ? null
          : options.budgetMicros - (options.totalMicros ?? 0),
    },
    apiAddress: options.apiAddress ?? null,
    unpriced: options.unpriced ?? false,
  };
}

export function residentSummary(
  overrides: Partial<ResidentChatSummary> = {},
): ResidentChatSummary {
  return {
    state: "idle",
    pauseReason: null,
    queueDepth: 0,
    nextDueAtEpochMs: null,
    ...overrides,
  };
}
