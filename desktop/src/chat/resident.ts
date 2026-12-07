import { z } from "zod";

/**
 * Resident protocol types and presentation rules.
 *
 * Every shape here mirrors the Rust camelCase DTO in
 * `desktop/src-tauri/src/runtime/resident/types.rs`; the zod schemas are the
 * only place an IPC payload is allowed to be trusted. Presentation rules live
 * beside them so the navigation row, the header and the control strip cannot
 * disagree about what a Resident state means.
 */

export type ChatMode = "chat" | "resident";

export type ResidentState =
  | "idle"
  | "running"
  | "paused"
  | "completed"
  /**
   * Terminal, replaced by a Restart. The old Run keeps its history and its
   * evidence, but it accepts no trigger and no manual input; its successor is
   * recorded on the same stream by `chat.resident-restarted`.
   */
  | "superseded";

export type ResidentPauseReason =
  | "user"
  | "provider_failure"
  | "configuration"
  | "budget"
  | "dependency"
  | "interrupted";

export type ResidentSourceKind = "interval" | "watch" | "api";

export type ResidentQueueOrigin = "interval" | "watch" | "api" | "manual";

const RESIDENT_STATES = [
  "idle",
  "running",
  "paused",
  "completed",
  "superseded",
] as const satisfies readonly ResidentState[];

const RESIDENT_PAUSE_REASONS = [
  "user",
  "provider_failure",
  "configuration",
  "budget",
  "dependency",
  "interrupted",
] as const satisfies readonly ResidentPauseReason[];

const RESIDENT_SOURCE_KINDS = [
  "interval",
  "watch",
  "api",
] as const satisfies readonly ResidentSourceKind[];

export const residentStateSchema = z.enum(RESIDENT_STATES);
export const residentPauseReasonSchema = z.enum(RESIDENT_PAUSE_REASONS);
export const residentSourceKindSchema = z.enum(RESIDENT_SOURCE_KINDS);

/** Compact per-Resident part of the existing sidebar row. */
export const residentChatSummarySchema = z.object({
  state: residentStateSchema,
  pauseReason: residentPauseReasonSchema.nullable(),
  queueDepth: z.number().int().nonnegative(),
  nextDueAtEpochMs: z.number().int().nullable(),
});

export type ResidentChatSummary = z.infer<typeof residentChatSummarySchema>;

/** One Resident row as the panel and header render it. */
export const residentViewSchema = z.object({
  chatId: z.string().min(1),
  runId: z.string().min(1),
  title: z.string(),
  workflowId: z.string(),
  projectId: z.string().nullable(),
  state: residentStateSchema,
  pauseReason: residentPauseReasonSchema.nullable(),
  pauseDetail: z.string().nullable(),
  providerFailureStreak: z.number().int().nonnegative(),
  providerRetryLimit: z.number().int().nonnegative(),
  dailyBudgetUsdPerDay: z.number().nullable(),
  /**
   * The Resident's standing prompt, or null when it has none.
   *
   * Every trigger uses it unless that source carries a template of its own.
   * Mirrors `ResidentViewDto.prompt`; the core stores blank text as null.
   */
  prompt: z.string().nullable(),
  createdAtEpochMs: z.number().int(),
  updatedAtEpochMs: z.number().int(),
  lastPassStartedAtEpochMs: z.number().int().nullable(),
  lastPassFinishedAtEpochMs: z.number().int().nullable(),
  lastPassOutcome: z.string().nullable(),
});

export type ResidentView = z.infer<typeof residentViewSchema>;

/** One instance-level trigger source. `config` stays a raw JSON value. */
export const residentSourceSchema = z.object({
  sourceId: z.string().min(1),
  kind: residentSourceKindSchema,
  enabled: z.boolean(),
  config: z.unknown(),
  prompt: z.string().nullable(),
  nextDueAtEpochMs: z.number().int().nullable(),
  lastFiredAtEpochMs: z.number().int().nullable(),
  /**
   * When the running filesystem watcher started, in the host's epoch
   * milliseconds. In-memory only: a restart begins a new watching window, and
   * events missed while the application was closed are never replayed. `null`
   * for every source that keeps no watcher, and for a watch source that is not
   * currently armed.
   */
  watchingSinceEpochMs: z.number().int().nullable(),
});

export type ResidentSource = z.infer<typeof residentSourceSchema>;

export const residentQueueItemSchema = z.object({
  itemId: z.string().min(1),
  sourceId: z.string().nullable(),
  origin: z.enum(["interval", "watch", "api", "manual"]),
  groupKey: z.string().nullable(),
  prompt: z.string(),
  promptPreview: z.string(),
  payload: z.unknown(),
  status: z.enum([
    "pending",
    "running",
    "completed",
    "failed",
    "superseded",
    "dropped",
    "cancelled",
  ]),
  promptId: z.string().nullable(),
  createdAtEpochMs: z.number().int(),
  startedAtEpochMs: z.number().int().nullable(),
});

export type ResidentQueueItem = z.infer<typeof residentQueueItemSchema>;

export const residentQueueSchema = z.object({
  pendingCount: z.number().int().nonnegative(),
  running: residentQueueItemSchema.nullable(),
  pending: z.array(residentQueueItemSchema),
});

export type ResidentQueue = z.infer<typeof residentQueueSchema>;

export const residentUsageSchema = z.object({
  localDay: z.string(),
  modelMicros: z.number().int(),
  toolMicros: z.number().int(),
  totalMicros: z.number().int(),
  passes: z.number().int().nonnegative(),
  /** The daily ceiling, absent when the Resident has no budget. */
  budgetMicros: z.number().int().nullable(),
  /** What is left before dispatch pauses, absent without a budget. */
  remainingMicros: z.number().int().nullable(),
});

export type ResidentUsage = z.infer<typeof residentUsageSchema>;

/** The full read model behind `desktop_resident_snapshot`. */
export const residentSnapshotSchema = z.object({
  resident: residentViewSchema,
  sources: z.array(residentSourceSchema),
  queue: residentQueueSchema,
  usageToday: residentUsageSchema,
  apiAddress: z.string().nullable(),
  unpriced: z.boolean(),
});

export type ResidentSnapshot = z.infer<typeof residentSnapshotSchema>;

/* ------------------------------------------------------- schedule model -- */

/**
 * The v2 interval schedule, mirroring the store's `interval_schedule` parser.
 *
 * `every` is a fixed rate expressed in a unit, `daily` a local wall-clock time.
 * The legacy `{ intervalSeconds }` shape still reads as `every n seconds`; it is
 * never written again.
 */
export type ScheduleUnit = "seconds" | "minutes" | "hours" | "days";

export const scheduleUnitSchema = z.enum([
  "seconds",
  "minutes",
  "hours",
  "days",
]);

export const everyScheduleSchema = z.object({
  kind: z.literal("every"),
  value: z.number().int().min(1),
  unit: scheduleUnitSchema,
});

export const dailyScheduleSchema = z.object({
  kind: z.literal("daily"),
  at: z.string().regex(/^([01]\d|2[0-3]):[0-5]\d$/u),
});

export const residentScheduleSchema = z.discriminatedUnion("kind", [
  everyScheduleSchema,
  dailyScheduleSchema,
]);

export type EverySchedule = z.infer<typeof everyScheduleSchema>;
export type DailySchedule = z.infer<typeof dailyScheduleSchema>;
export type ResidentSchedule = z.infer<typeof residentScheduleSchema>;

/** The store's v2 bounds: one period from 30 seconds to 30 days. */
export const MIN_EVERY_MILLIS = 30_000;
export const MAX_EVERY_MILLIS = 30 * 24 * 60 * 60 * 1_000;
/** The legacy bounds the store still accepts on read. */
export const MIN_LEGACY_INTERVAL_SECONDS = 30;
export const MAX_LEGACY_INTERVAL_SECONDS = 604_800;
export const MAX_JITTER_SECONDS = 30;

export const SCHEDULE_UNITS: readonly ScheduleUnit[] = [
  "seconds",
  "minutes",
  "hours",
  "days",
];

const UNIT_MILLIS: Readonly<Record<ScheduleUnit, number>> = {
  seconds: 1_000,
  minutes: 60_000,
  hours: 3_600_000,
  days: 86_400_000,
};

const UNIT_NAMES: Readonly<
  Record<ScheduleUnit, { readonly one: string; readonly many: string }>
> = {
  seconds: { one: "second", many: "seconds" },
  minutes: { one: "minute", many: "minutes" },
  hours: { one: "hour", many: "hours" },
  days: { one: "day", many: "days" },
};

/** One unit as the editor spells it: `minute`, `minutes`. */
export function scheduleUnitLabel(
  unit: ScheduleUnit,
  value: number,
): string {
  return value === 1 ? UNIT_NAMES[unit].one : UNIT_NAMES[unit].many;
}

/** The total period an `every` schedule names, or null for `daily`. */
export function scheduleMillis(schedule: ResidentSchedule): number | null {
  return schedule.kind === "every"
    ? schedule.value * UNIT_MILLIS[schedule.unit]
    : null;
}

/** The period in whole seconds for an `every` schedule, or null for `daily`. */
export function scheduleSeconds(schedule: ResidentSchedule): number | null {
  const millis = scheduleMillis(schedule);
  return millis === null ? null : Math.round(millis / 1_000);
}

/** The largest unit that divides a period, so `900 s` reads as `15 minutes`. */
export function largestScheduleUnit(millis: number): {
  readonly value: number;
  readonly unit: ScheduleUnit;
} {
  for (const unit of ["days", "hours", "minutes"] as const) {
    if (millis % UNIT_MILLIS[unit] === 0)
      return { value: millis / UNIT_MILLIS[unit], unit };
  }
  return { value: Math.round(millis / 1_000), unit: "seconds" };
}

/** The stored schedule of one interval source, legacy rows included. */
export function residentSchedule(config: unknown): ResidentSchedule | null {
  if (typeof config !== "object" || config === null) return null;
  const record = config as Record<string, unknown>;
  const parsed = residentScheduleSchema.safeParse(record.schedule);
  if (parsed.success) return parsed.data;
  const legacy = z
    .number()
    .int()
    .min(MIN_LEGACY_INTERVAL_SECONDS)
    .max(MAX_LEGACY_INTERVAL_SECONDS)
    .safeParse(record.intervalSeconds);
  return legacy.success
    ? { kind: "every", value: legacy.data, unit: "seconds" }
    : null;
}

/** The stored startup jitter of an interval source, or 0. */
export function sourceJitter(config: unknown): number {
  if (typeof config !== "object" || config === null) return 0;
  const parsed = z
    .number()
    .int()
    .min(0)
    .max(MAX_JITTER_SECONDS)
    .safeParse((config as Record<string, unknown>).jitterSeconds);
  return parsed.success ? parsed.data : 0;
}

/** A human schedule: `Every 15 minutes`, `Daily at 15:30`. */
export function residentScheduleLabel(schedule: ResidentSchedule): string {
  if (schedule.kind === "daily") return `Daily at ${schedule.at}`;
  return `Every ${schedule.value} ${scheduleUnitLabel(
    schedule.unit,
    schedule.value,
  )}`;
}

/**
 * The card's schedule label, expressed in the largest unit that divides it.
 *
 * A legacy `intervalSeconds: 900` row is a real stored shape, so it must read
 * as `Every 15 minutes` rather than as 900 seconds.
 */
export function normalizedScheduleLabel(schedule: ResidentSchedule): string {
  if (schedule.kind === "daily") return residentScheduleLabel(schedule);
  const millis = scheduleMillis(schedule) ?? MIN_EVERY_MILLIS;
  return residentScheduleLabel({ kind: "every", ...largestScheduleUnit(millis) });
}

/** Source config for the filesystem watch kind (spec §6). */
export const watchConfigSchema = z.object({
  root: z.string().min(1),
  recursive: z.boolean().optional(),
  ignoreGlobs: z.array(z.string()).optional(),
  settleMs: z.number().int().min(100).max(10_000).optional(),
});

export interface WatchSourceConfig {
  readonly root: string;
  readonly recursive: boolean;
  readonly ignoreGlobs: readonly string[];
  readonly settleMs: number;
}

/** The watch part of a source config, or null for another kind. */
export function watchConfig(source: ResidentSource): WatchSourceConfig | null {
  if (source.kind !== "watch") return null;
  const parsed = watchConfigSchema.safeParse(source.config);
  if (!parsed.success) return null;
  return {
    root: parsed.data.root,
    recursive: parsed.data.recursive ?? true,
    ignoreGlobs: parsed.data.ignoreGlobs ?? [],
    settleMs: parsed.data.settleMs ?? 800,
  };
}

/** The store's default ignore list, so the editor states the real default. */
export const DEFAULT_WATCH_IGNORE_GLOBS: readonly string[] = [
  ".git/**",
  "node_modules/**",
  "*.tmp",
  ".DS_Store",
];

export interface IntervalSourceConfig {
  readonly schedule: ResidentSchedule;
  readonly jitterSeconds: number;
}

/** The interval part of a source config, or null for another kind. */
export function intervalConfig(
  source: ResidentSource,
): IntervalSourceConfig | null {
  if (source.kind !== "interval") return null;
  const schedule = residentSchedule(source.config);
  return schedule === null
    ? null
    : { schedule, jitterSeconds: sourceJitter(source.config) };
}

/* ---------------------------------------------------------------- badges -- */

export type ResidentBadgeTone =
  | "idle"
  | "running"
  | "queued"
  | "paused"
  | "budget"
  | "failure"
  | "completed"
  /** A Restart replaced this Run; the badge is neutral, never a failure. */
  | "superseded";

export interface ResidentBadge {
  readonly tone: ResidentBadgeTone;
  readonly label: string;
  /** A queued Resident is idle with work behind the pass, drawn as an outline. */
  readonly outline: boolean;
}

const PAUSE_LABELS: Readonly<Record<ResidentPauseReason, string>> = {
  user: "Paused",
  provider_failure: "Provider failure",
  configuration: "Configuration",
  budget: "Budget",
  dependency: "Dependency",
  interrupted: "Interrupted",
};

const FAILURE_REASONS: ReadonlySet<ResidentPauseReason> = new Set([
  "provider_failure",
  "configuration",
  "dependency",
  "interrupted",
]);

/**
 * The single mapping from Resident facts to a badge.
 *
 * Nothing else branches on a state: the navigation row, the header and any
 * later surface read this one function, so a state can never be coloured one
 * way in the sidebar and another in the workspace.
 */
export function residentBadge(
  state: ResidentState,
  pauseReason: ResidentPauseReason | null,
  queueDepth: number,
): ResidentBadge {
  if (state === "superseded")
    return { tone: "superseded", label: "Restarted", outline: false };
  if (state === "completed")
    return { tone: "completed", label: "Completed", outline: false };
  if (state === "running")
    return { tone: "running", label: "Running", outline: false };
  if (state === "paused") {
    if (pauseReason === null)
      return { tone: "paused", label: "Paused", outline: false };
    if (pauseReason === "user")
      return { tone: "paused", label: PAUSE_LABELS.user, outline: false };
    if (pauseReason === "budget")
      return { tone: "budget", label: PAUSE_LABELS.budget, outline: false };
    return {
      tone: FAILURE_REASONS.has(pauseReason) ? "failure" : "paused",
      label: PAUSE_LABELS[pauseReason],
      outline: false,
    };
  }
  return queueDepth > 0
    ? { tone: "queued", label: "Queued", outline: true }
    : { tone: "idle", label: "Idle", outline: false };
}

/** The badge for one sidebar row. */
export function residentSummaryBadge(
  summary: ResidentChatSummary,
): ResidentBadge {
  return residentBadge(summary.state, summary.pauseReason, summary.queueDepth);
}

/* ------------------------------------------------------------ formatting -- */

/** `900` -> `15 min`, `7200` -> `2 h`, `45` -> `45 s`. */
export function humanInterval(seconds: number): string {
  if (seconds % 3600 === 0 && seconds >= 3600) return `${seconds / 3600} h`;
  if (seconds % 60 === 0 && seconds >= 60) return `${seconds / 60} min`;
  return `${seconds} s`;
}

/**
 * The one-line source summary, e.g. `every 15 min · folder watch`.
 *
 * Each kind says what wakes the Resident in its own terms, so a watch or API
 * source is never described as a timer.
 */
export function residentSourceSummary(
  sources: readonly ResidentSource[],
): string {
  const enabled = sources.filter((source) => source.enabled);
  if (enabled.length === 0)
    return sources.length === 0
      ? "No trigger sources"
      : "No enabled trigger sources";
  const parts = enabled.map((source) => {
    const interval = intervalConfig(source);
    if (interval !== null) {
      if (interval.schedule.kind === "daily")
        return `daily at ${interval.schedule.at}`;
      const seconds = scheduleSeconds(interval.schedule);
      return seconds === null ? "daily" : `every ${humanInterval(seconds)}`;
    }
    return source.kind === "watch" ? "folder watch" : "local API";
  });
  return parts.join(" · ");
}

/** The heading a source row uses for its kind. */
export function residentSourceTitle(kind: ResidentSourceKind): string {
  if (kind === "interval") return "Timer";
  if (kind === "watch") return "Folder watch";
  return "HTTP API";
}

/**
 * The durable facts of one source, without the values a form edits.
 *
 * A watch source states the folder it observes and its settle window; an API
 * source owns no per-source address because one loopback listener serves every
 * Resident.
 */
export function residentSourceDetail(source: ResidentSource): string {
  const interval = intervalConfig(source);
  if (interval !== null) {
    const jitter =
      interval.jitterSeconds > 0 ? ` · ${interval.jitterSeconds} s jitter` : "";
    return `${normalizedScheduleLabel(interval.schedule)}${jitter}`;
  }
  const watch = watchConfig(source);
  if (watch !== null) {
    const scope = watch.recursive ? "recursive" : "top level only";
    return `${watch.root} · ${scope} · settles after ${watch.settleMs} ms`;
  }
  return source.kind === "api"
    ? "Loopback listener shared by every API source"
    : source.kind;
}

/** The first enabled API source, if the Resident wants the listener. */
export function apiSource(
  sources: readonly ResidentSource[],
): ResidentSource | undefined {
  return sources.find((source) => source.kind === "api" && source.enabled);
}

/** A human label for the origin a trigger or pass came from. */
export function residentOriginLabel(origin: string): string {
  if (origin === "interval") return "interval source";
  if (origin === "watch") return "folder watch";
  if (origin === "api") return "local API";
  if (origin === "manual") return "manual input";
  return origin;
}

/** The earliest armed wake among enabled sources, or null. */
export function nextResidentRun(
  sources: readonly ResidentSource[],
): number | null {
  let next: number | null = null;
  for (const source of sources) {
    if (!source.enabled || source.nextDueAtEpochMs === null) continue;
    if (next === null || source.nextDueAtEpochMs < next)
      next = source.nextDueAtEpochMs;
  }
  return next;
}

/**
 * A remaining time as the header's human countdown.
 *
 * The granularity changes with the distance, so a day away is never spelled in
 * seconds and the last minute still moves: `in 2 d 4 h`, `in 3 h 12 min`,
 * `in 14 min`, `in 42 s`, and `due now` once the boundary has passed.
 */
export function formatCountdown(remainingMs: number): string {
  if (remainingMs <= 0) return "due now";
  const seconds = Math.ceil(remainingMs / 1_000);
  const days = Math.floor(seconds / 86_400);
  if (days >= 1) {
    const hours = Math.floor((seconds % 86_400) / 3_600);
    return hours === 0 ? `in ${days} d` : `in ${days} d ${hours} h`;
  }
  const hours = Math.floor(seconds / 3_600);
  if (hours >= 1) {
    const minutes = Math.floor((seconds % 3_600) / 60);
    return minutes === 0 ? `in ${hours} h` : `in ${hours} h ${minutes} min`;
  }
  const minutes = Math.floor(seconds / 60);
  if (minutes >= 1) return `in ${minutes} min`;
  return `in ${seconds} s`;
}

/** The countdown plus the absolute local boundary a tooltip carries. */
export interface ResidentCountdown {
  readonly dueAtEpochMs: number;
  readonly label: string;
  readonly absolute: string;
}

export function residentCountdown(
  dueAtEpochMs: number,
  now: number = Date.now(),
): ResidentCountdown {
  return {
    dueAtEpochMs,
    label: formatCountdown(dueAtEpochMs - now),
    absolute: formatResidentTime(dueAtEpochMs, now),
  };
}

/**
 * What the Resident header says about the next wake-up.
 *
 * One sentence for each lifecycle fact, so the header can never show a
 * countdown to a timer a paused or completed Resident will not run.
 */
export interface ResidentRunCue {
  readonly label: string;
  /** The same fact without the header's "Next run:" prefix, for a labelled row. */
  readonly short: string;
  readonly title: string;
}

export function residentRunCue(
  state: ResidentState,
  nextDueAtEpochMs: number | null,
  now: number = Date.now(),
): ResidentRunCue {
  const next =
    nextDueAtEpochMs === null ? null : residentCountdown(nextDueAtEpochMs, now);
  if (state === "superseded")
    return {
      label: "Restarted",
      short: "Restarted",
      title:
        "This run was restarted; it will not run again, and the new run continues from its own configuration",
    };
  if (state === "completed")
    return {
      label: "Completed",
      short: "Completed",
      title: "A completed Resident will not run again",
    };
  if (state === "running")
    return {
      label: "Running now",
      short: "Running now",
      title:
        next === null
          ? "A pass is running"
          : `A pass is running; the next boundary is ${next.absolute}`,
    };
  if (state === "paused")
    return {
      label: "Paused",
      short: "Paused",
      title:
        next === null
          ? "A paused Resident runs nothing until it is resumed"
          : `A paused Resident runs nothing until it is resumed; the stored boundary was ${next.absolute}`,
    };
  if (next === null)
    return {
      label: "Manual",
      short: "Manual",
      title: "No timer is armed; start a pass by hand or add a trigger source",
    };
  return {
    label: `Next run: ${next.label}`,
    short: next.label,
    title: `Next scheduled run at ${next.absolute} (${next.label})`,
  };
}

function pad(value: number): string {
  return String(value).padStart(2, "0");
}

/**
 * A local clock label: `14:05` today, `2026-12-07 14:05` otherwise.
 *
 * The format is built from the host's local calendar parts instead of a locale
 * string, so a test can predict it exactly and the desktop never depends on
 * the webview's locale data.
 */
export function formatResidentTime(
  epochMs: number,
  now: number = Date.now(),
): string {
  const value = new Date(epochMs);
  const current = new Date(now);
  const clock = `${pad(value.getHours())}:${pad(value.getMinutes())}`;
  if (
    value.getFullYear() === current.getFullYear() &&
    value.getMonth() === current.getMonth() &&
    value.getDate() === current.getDate()
  )
    return clock;
  return `${value.getFullYear()}-${pad(value.getMonth() + 1)}-${pad(
    value.getDate(),
  )} ${clock}`;
}

/** Today's accrual as a money label; micro-dollars in, dollars out. */
export function formatResidentCost(micros: number): string {
  const amount = micros / 1_000_000;
  if (amount === 0) return "$0.00";
  // Fixed decimals instead of a locale string: a cost label must not change
  // shape with the webview's locale data.
  if (Math.abs(amount) < 0.01) return `$${amount.toFixed(4)}`;
  return `$${amount.toFixed(2)}`;
}

/** What a sidebar row says under its title. */
export function residentRowHint(
  summary: ResidentChatSummary,
  now: number = Date.now(),
): string {
  if (summary.state === "superseded") return "history";
  if (summary.state === "paused") {
    const reason = summary.pauseReason;
    if (reason === null || reason === "user") return "Paused";
    return `Paused · ${PAUSE_LABELS[reason].toLowerCase()}`;
  }
  if (summary.state === "completed") return "Completed";
  if (summary.queueDepth > 0) return `${summary.queueDepth} queued`;
  if (summary.state === "running") return "Pass running";
  if (summary.nextDueAtEpochMs === null) return "No timer armed";
  return `Next ${formatResidentTime(summary.nextDueAtEpochMs, now)}`;
}

/** The pause explanation the header shows when a Resident is not running. */
export function residentPauseLabel(
  reason: ResidentPauseReason | null,
): string | null {
  return reason === null ? null : PAUSE_LABELS[reason];
}

/**
 * The label for a pause reason that arrived as a raw event string.
 *
 * An unvalidated payload names a reason this build may not know; it is shown
 * as written rather than dropped. A `user` pause has no failure label: it is
 * the pause the user chose, so a marker says only that the Resident paused.
 */
export function residentPauseReasonLabel(
  reason: string | null | undefined,
): string | null {
  if (reason === null || reason === undefined || reason === "user") return null;
  return Object.hasOwn(PAUSE_LABELS, reason)
    ? PAUSE_LABELS[reason as ResidentPauseReason]
    : reason;
}

/* ------------------------------------------------------------- controls -- */
export interface ResidentControlAvailability {
  readonly pause: boolean;
  readonly resume: boolean;
  readonly stopPass: boolean;
  readonly clearQueue: boolean;
}

/**
 * Why a superseded Run refuses an action, before the button is pressed.
 *
 * The same sentence is used by the header, the control strip, the composer and
 * the panel, so a replaced Run can never explain itself two different ways.
 */
export const RESIDENT_SUPERSEDED_REASON =
  "This run was restarted; use the new run";

/**
 * Which lifecycle controls apply to one Resident right now.
 *
 * A control that cannot change anything is disabled rather than hidden, so the
 * strip keeps one shape and every disabled button explains itself; a command in
 * flight disables all of them so two mutations never race on one row.
 */
export function residentControlAvailability(
  state: ResidentState,
  queueDepth: number,
  busy: boolean,
): ResidentControlAvailability {
  if (state === "superseded" || busy)
    return { pause: false, resume: false, stopPass: false, clearQueue: false };
  return {
    pause: state === "idle" || state === "running",
    resume: state === "paused",
    stopPass: state === "running",
    clearQueue: state !== "completed" && queueDepth > 0,
  };
}

/**
 * Whether Restart can run, and the exact reason when it cannot.
 *
 * Restart is allowed from idle, running, paused and completed: it stops the
 * current pass, creates a fresh Run from the current configuration and keeps
 * the old conversation as history. A superseded Run is not restartable again —
 * its successor is the one to use — and a command in flight waits for its
 * receipt so two restarts never race on one row.
 */
export function residentRestartAvailability(
  state: ResidentState,
  pending: boolean,
): ResidentStartNowAvailability {
  if (state === "superseded")
    return { enabled: false, reason: RESIDENT_SUPERSEDED_REASON };
  if (pending)
    return { enabled: false, reason: "Wait for the Resident command to settle" };
  return { enabled: true, reason: null };
}

/** Whether Start now can do anything, and the exact reason when it cannot. */
export interface ResidentStartNowAvailability {
  readonly enabled: boolean;
  readonly reason: string | null;
}

/**
 * The Run-now gate, stated before the button is pressed.
 *
 * It mirrors the core's target gate: a completed Resident refuses, a pause the
 * user did not ask for refuses with its reason, `paused(user)` is allowed
 * because the core resumes and then enqueues, and idle or running simply
 * enqueue. A command in flight disables the button so two admissions never
 * race on one row.
 */
export function residentStartNowAvailability(
  snapshot: ResidentSnapshot,
  pending: boolean,
): ResidentStartNowAvailability {
  if (pending)
    return { enabled: false, reason: "Wait for the Resident command to settle" };
  const resident = snapshot.resident;
  if (resident.state === "superseded")
    return { enabled: false, reason: RESIDENT_SUPERSEDED_REASON };
  if (resident.state === "completed")
    return {
      enabled: false,
      reason: "A completed Resident cannot start another pass",
    };
  if (resident.state !== "paused") return { enabled: true, reason: null };
  const reason = resident.pauseReason;
  if (reason === null || reason === "user") return { enabled: true, reason: null };
  const detail = resident.pauseDetail?.trim() ?? "";
  return {
    enabled: false,
    reason:
      detail === ""
        ? `Paused (${PAUSE_LABELS[reason].toLowerCase()}); resume before starting a pass`
        : `Paused (${PAUSE_LABELS[reason].toLowerCase()}: ${detail.replace(
            /\.$/u,
            "",
          )}); resume before starting a pass`,
  };
}

/* ------------------------------------------------------- creation draft -- */

export interface ResidentSourceDraft {
  readonly kind: "interval";
  readonly config: {
    readonly schedule: EverySchedule;
    readonly jitterSeconds: number;
  };
  readonly prompt?: string;
}

/** The exact `new_resident` payload the native command parses. */
export interface NewResidentPayload {
  readonly title: string;
  readonly workflowId: string;
  readonly projectId: string | null;
  readonly dailyBudgetUsdPerDay?: number;
  readonly providerRetryLimit: number;
  /** The Resident's standing prompt, when the user supplied one. */
  readonly prompt?: string;
  readonly sources: readonly ResidentSourceDraft[];
}

export interface ResidentDraft {
  readonly title: string;
  readonly workflowId: string;
  readonly projectId: string | null;
  /** Free text so an empty field means "no ceiling" instead of `0`. */
  readonly dailyBudgetUsd: string;
  readonly providerRetryLimit: string;
  readonly intervalEnabled: boolean;
  readonly intervalSeconds: string;
  /** What every trigger asks for unless a source overrides it. */
  readonly residentPrompt: string;
  /** The timer source's own override; empty leaves the Resident prompt. */
  readonly sourcePrompt: string;
}

export type ResidentDraftField =
  | "title"
  | "workflowId"
  | "dailyBudgetUsd"
  | "providerRetryLimit"
  | "intervalSeconds"
  | "residentPrompt";

export interface ResidentDraftValidation {
  readonly errors: Partial<Record<ResidentDraftField, string>>;
  readonly payload: NewResidentPayload | null;
}

const MIN_INTERVAL_SECONDS = 30;
const MAX_INTERVAL_SECONDS = 604_800;
const MAX_RETRY_LIMIT = 100;

/**
 * The store's bound for a Resident's standing prompt, in UTF-8 bytes.
 *
 * A source template has its own, larger bound; this one belongs to the
 * Resident-level prompt every trigger falls back to.
 */
export const MAX_RESIDENT_PROMPT_BYTES = 8 * 1024;

/** A UTF-8 byte count, so the form measures what the store measures. */
export function promptBytes(text: string): number {
  return new TextEncoder().encode(text).length;
}

/**
 * Why a prompt cannot be stored, or null.
 *
 * The store trims before it measures, so a field of trailing whitespace is not
 * an error; oversized text is named beside the input instead of being cut.
 */
export function residentPromptError(text: string): string | null {
  if (promptBytes(text.trim()) > MAX_RESIDENT_PROMPT_BYTES)
    return `A Resident prompt is at most ${MAX_RESIDENT_PROMPT_BYTES} bytes (8 KiB).`;
  return null;
}

export const emptyResidentDraft: ResidentDraft = {
  title: "",
  workflowId: "",
  projectId: null,
  dailyBudgetUsd: "",
  providerRetryLimit: "10",
  intervalEnabled: false,
  intervalSeconds: "900",
  residentPrompt: "",
  sourcePrompt: "",
};

/**
 * Validates the dialog before anything is dispatched.
 *
 * The native command refuses the same values; this check exists so the user
 * sees which field is wrong instead of one refusal string after a round trip.
 */
export function validateResidentDraft(
  draft: ResidentDraft,
): ResidentDraftValidation {
  const errors: Partial<Record<ResidentDraftField, string>> = {};
  const title = draft.title.trim();
  if (title === "") errors.title = "A Resident needs a title.";
  else if (Array.from(title).length > 200)
    errors.title = "A title is at most 200 characters.";
  const workflowId = draft.workflowId.trim();
  if (workflowId === "") errors.workflowId = "Choose the workflow to run.";

  let budget: number | undefined;
  const budgetText = draft.dailyBudgetUsd.trim();
  if (budgetText !== "") {
    const parsed = Number(budgetText);
    if (!Number.isFinite(parsed) || parsed < 0)
      errors.dailyBudgetUsd = "Enter a non-negative amount, or leave it empty.";
    else budget = parsed;
  }

  const retryText = draft.providerRetryLimit.trim();
  const retry = retryText === "" ? 10 : Number(retryText);
  if (
    !Number.isInteger(retry) ||
    retry < 1 ||
    retry > MAX_RETRY_LIMIT
  )
    errors.providerRetryLimit = `Use a whole number from 1 to ${MAX_RETRY_LIMIT}.`;

  let intervalSeconds = 0;
  if (draft.intervalEnabled) {
    const text = draft.intervalSeconds.trim();
    const parsed = Number(text);
    if (
      text === "" ||
      !Number.isInteger(parsed) ||
      parsed < MIN_INTERVAL_SECONDS ||
      parsed > MAX_INTERVAL_SECONDS
    )
      errors.intervalSeconds = `Use whole seconds from ${MIN_INTERVAL_SECONDS} to ${MAX_INTERVAL_SECONDS}.`;
    else intervalSeconds = parsed;
  }

  const promptFailure = residentPromptError(draft.residentPrompt);
  if (promptFailure !== null) errors.residentPrompt = promptFailure;

  if (Object.keys(errors).length > 0) return { errors, payload: null };
  const residentPrompt = draft.residentPrompt.trim();
  const sourcePrompt = draft.sourcePrompt.trim();
  return {
    errors,
    payload: {
      title,
      workflowId,
      projectId: draft.projectId,
      ...(budget === undefined ? {} : { dailyBudgetUsdPerDay: budget }),
      providerRetryLimit: retry,
      ...(residentPrompt === "" ? {} : { prompt: residentPrompt }),
      sources: draft.intervalEnabled
        ? [
            {
              kind: "interval",
              config: {
                schedule: {
                  kind: "every",
                  ...largestScheduleUnit(intervalSeconds * 1_000),
                },
                jitterSeconds: 0,
              },
              ...(sourcePrompt === "" ? {} : { prompt: sourcePrompt }),
            },
          ]
        : [],
    },
  };
}

/* ------------------------------------------------------------ health -- */

/** A duration in the compact workbench style: `12 s`, `3 min 05 s`, `2 h`. */
export function formatResidentDuration(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds < 0) return "unknown";
  if (seconds < 1) return "<1 s";
  const whole = Math.round(seconds);
  if (whole < 60) return `${whole} s`;
  const minutes = Math.floor(whole / 60);
  const rest = whole % 60;
  if (minutes < 60)
    return rest === 0 ? `${minutes} min` : `${minutes} min ${rest} s`;
  const hours = Math.floor(minutes / 60);
  const remainder = minutes % 60;
  return remainder === 0 ? `${hours} h` : `${hours} h ${remainder} min`;
}

/** Today's spend against the daily ceiling, or null without a ceiling. */
export interface ResidentBudgetProgress {
  readonly spentMicros: number;
  readonly budgetMicros: number;
  readonly remainingMicros: number;
  /** Whole percent, clamped to 0..100 so a bar never overflows. */
  readonly percent: number;
}

/**
 * The budget bar's numbers.
 *
 * The snapshot already carries the ceiling and the remainder, so the panel
 * never recomputes a price: it renders the accrual the core stored. A Resident
 * without a ceiling has no progress to show at all.
 */
export function residentBudgetProgress(
  snapshot: ResidentSnapshot,
): ResidentBudgetProgress | null {
  const budget =
    snapshot.usageToday.budgetMicros ??
    (snapshot.resident.dailyBudgetUsdPerDay === null
      ? null
      : Math.round(snapshot.resident.dailyBudgetUsdPerDay * 1_000_000));
  if (budget === null || budget <= 0) return null;
  const spent = Math.max(0, snapshot.usageToday.totalMicros);
  return {
    spentMicros: spent,
    budgetMicros: budget,
    remainingMicros: snapshot.usageToday.remainingMicros ?? budget - spent,
    percent: Math.min(100, Math.max(0, Math.round((spent / budget) * 100))),
  };
}

/** The last pass as one line: what started, what finished and how it ended. */
export function residentLastPassLabel(
  resident: ResidentView,
  now: number = Date.now(),
): string {
  const parts: string[] = [];
  if (resident.lastPassStartedAtEpochMs !== null)
    parts.push(`started ${formatResidentTime(resident.lastPassStartedAtEpochMs, now)}`);
  if (resident.lastPassFinishedAtEpochMs !== null)
    parts.push(`finished ${formatResidentTime(resident.lastPassFinishedAtEpochMs, now)}`);
  if (resident.lastPassOutcome !== null)
    parts.push(resident.lastPassOutcome);
  return parts.length === 0 ? "No pass yet" : parts.join(" · ");
}

/* --------------------------------------------------------- composer -- */

/**
 * Why the composer must not send to this Resident, or null.
 *
 * The core already refuses a message to a completed Resident and to every
 * pause the user did not ask for. This is the same rule stated before the
 * button is pressed, so the reason is visible instead of arriving as a
 * refusal after a round trip. `paused(user)` stays sendable: manual input is
 * the one pause the core lifts by itself, and the UI never resumes twice.
 */
export function residentComposerGate(
  snapshot: ResidentSnapshot | null,
): string | null {
  if (snapshot === null) return null;
  const resident = snapshot.resident;
  if (resident.state === "superseded")
    return "This run was restarted; continue in the new Run.";
  if (resident.state === "completed")
    return "This Resident is complete. Create a new Resident to run it again.";
  if (resident.state !== "paused") return null;
  const reason = resident.pauseReason;
  if (reason === null || reason === "user") return null;
  const label = PAUSE_LABELS[reason].toLowerCase();
  const detail = resident.pauseDetail?.trim() ?? "";
  if (detail === "")
    return `Paused (${label}). Resume the Resident explicitly to send a message.`;
  return `Paused (${label}): ${detail.replace(/\.$/u, "")}. Resume the Resident explicitly to send a message.`;
}

/* ------------------------------------------------------ notification -- */

/** What a notification compares: the state, never the whole poll result. */
export interface ResidentNoticeState {
  readonly chatId: string;
  readonly state: ResidentState;
  readonly pauseReason: ResidentPauseReason | null;
}

export function residentNoticeState(
  snapshot: ResidentSnapshot,
): ResidentNoticeState {
  return {
    chatId: snapshot.resident.chatId,
    state: snapshot.resident.state,
    pauseReason: snapshot.resident.pauseReason,
  };
}

export interface ResidentNotice {
  readonly title: string;
  readonly body: string;
}

/**
 * The one notification a state transition deserves, or null.
 *
 * The 2 s poll re-reads the same row every tick, so a notice is emitted only
 * when the state or its pause reason actually changed. An unattended Resident
 * that stops itself is worth an operating-system notification; a pause the
 * user asked for is not, and neither is the first read of a newly selected
 * Resident (there is no previous state to have transitioned from).
 */
export function residentTransitionNotice(
  previous: ResidentNoticeState | null,
  snapshot: ResidentSnapshot,
): ResidentNotice | null {
  if (previous === null || previous.chatId !== snapshot.resident.chatId)
    return null;
  const resident = snapshot.resident;
  if (
    previous.state === resident.state &&
    previous.pauseReason === resident.pauseReason
  )
    return null;
  const title = resident.title.trim() === "" ? "A Resident" : resident.title;
  if (resident.state === "completed")
    return {
      title: "Resident completed",
      body: `${title} reached its completion node and will not run again.`,
    };
  if (resident.state !== "paused") return null;
  const reason = resident.pauseReason;
  if (reason === null || reason === "user") return null;
  const detail = resident.pauseDetail?.trim() ?? "";
  return {
    title: "Resident paused",
    body:
      detail === ""
        ? `${title} paused (${PAUSE_LABELS[reason].toLowerCase()}).`
        : `${title} — ${detail}`,
  };
}

/* -------------------------------------------------- source editing -- */

/** One `resident_source_upsert` source payload. */
export interface ResidentSourceInput {
  readonly sourceId?: string;
  readonly kind: ResidentSourceKind;
  readonly config: Readonly<Record<string, unknown>>;
  readonly prompt?: string;
  readonly enabled: boolean;
}

export interface SourceDraft {
  /** The stored source being edited, or null when this creates one. */
  readonly sourceId: string | null;
  readonly kind: ResidentSourceKind;
  readonly enabled: boolean;
  readonly prompt: string;
  /** The segmented control's position for an interval source. */
  readonly scheduleKind: "every" | "daily";
  readonly everyValue: string;
  readonly everyUnit: ScheduleUnit;
  /** `HH:MM` for a daily schedule. */
  readonly dailyAt: string;
  readonly jitterSeconds: string;
  readonly root: string;
  readonly recursive: boolean;
  /** One glob per line; commas are accepted too. */
  readonly ignoreGlobs: string;
  readonly settleMs: string;
}

export type SourceDraftField =
  | "everyValue"
  | "dailyAt"
  | "jitterSeconds"
  | "root"
  | "ignoreGlobs"
  | "settleMs";

export interface SourceDraftValidation {
  readonly errors: Partial<Record<SourceDraftField, string>>;
  readonly input: ResidentSourceInput | null;
}

const MIN_SETTLE_MS = 100;
const MAX_SETTLE_MS = 10_000;
const MIN_JITTER_SECONDS = 0;
const DAILY_TIME_PATTERN = /^([01]\d|2[0-3]):[0-5]\d$/u;

/** A blank editor for one kind, or the stored values of an existing source. */
export function sourceDraftFor(
  kind: ResidentSourceKind,
  source?: ResidentSource,
): SourceDraft {
  const interval = source === undefined ? null : intervalConfig(source);
  const watch = source === undefined ? null : watchConfig(source);
  const schedule = interval?.schedule ?? null;
  const every =
    schedule?.kind === "every"
      ? largestScheduleUnit(scheduleMillis(schedule) ?? MIN_EVERY_MILLIS)
      : { value: 15, unit: "minutes" as const };
  return {
    sourceId: source?.sourceId ?? null,
    kind,
    enabled: source?.enabled ?? true,
    prompt: source?.prompt ?? "",
    scheduleKind: schedule?.kind ?? "every",
    everyValue: String(every.value),
    everyUnit: every.unit,
    dailyAt: schedule?.kind === "daily" ? schedule.at : "09:00",
    jitterSeconds: String(interval?.jitterSeconds ?? 0),
    root: watch?.root ?? "",
    recursive: watch?.recursive ?? true,
    ignoreGlobs: (watch?.ignoreGlobs ?? []).join("\n"),
    settleMs: String(watch?.settleMs ?? 800),
  };
}

function wholeNumber(text: string): number | null {
  const trimmed = text.trim();
  if (trimmed === "" || !/^\d+$/u.test(trimmed)) return null;
  const value = Number(trimmed);
  return Number.isSafeInteger(value) ? value : null;
}

function absolutePath(path: string): boolean {
  return path.startsWith("/") || /^[a-zA-Z]:[\\/]/u.test(path) || path.startsWith("\\\\");
}

/** Splits the glob editor's text into the stored list. */
export function parseIgnoreGlobs(text: string): string[] {
  return text
    .split(/[\n,]/u)
    .map((entry) => entry.trim())
    .filter((entry) => entry !== "");
}

/**
 * Validates one source editor before anything is dispatched.
 *
 * The bounds are the ones the store enforces (spec §2): an interval of
 * 30 s..7 days with 0..30 s jitter, a watch settle window of 100..10000 ms and
 * an absolute watch root. A field outside them is named here instead of
 * arriving as one opaque refusal from the core.
 */
export function validateSourceDraft(draft: SourceDraft): SourceDraftValidation {
  const errors: Partial<Record<SourceDraftField, string>> = {};
  let config: Record<string, unknown> = {};
  if (draft.kind === "interval") {
    const jitter = wholeNumber(draft.jitterSeconds);
    if (jitter === null || jitter < MIN_JITTER_SECONDS || jitter > MAX_JITTER_SECONDS)
      errors.jitterSeconds = `Use whole seconds from ${MIN_JITTER_SECONDS} to ${MAX_JITTER_SECONDS}.`;
    if (draft.scheduleKind === "daily") {
      const at = draft.dailyAt.trim();
      if (!DAILY_TIME_PATTERN.test(at))
        errors.dailyAt = "Use a 24-hour time such as 09:30.";
      if (DAILY_TIME_PATTERN.test(at) && jitter !== null)
        config = {
          schedule: { kind: "daily", at },
          jitterSeconds: jitter,
        };
    } else {
      const value = wholeNumber(draft.everyValue);
      const millis =
        value === null
          ? null
          : scheduleMillis({ kind: "every", value, unit: draft.everyUnit });
      if (millis === null || millis < MIN_EVERY_MILLIS || millis > MAX_EVERY_MILLIS)
        errors.everyValue = "Choose a period from 30 seconds to 30 days.";
      else if (value !== null && jitter !== null)
        config = {
          schedule: { kind: "every", value, unit: draft.everyUnit },
          jitterSeconds: jitter,
        };
    }
  } else if (draft.kind === "watch") {
    const root = draft.root.trim();
    if (root === "") errors.root = "Choose the folder this Resident watches.";
    else if (!absolutePath(root))
      errors.root = "The watched folder must be an absolute path.";
    const settleMs = wholeNumber(draft.settleMs);
    if (settleMs === null || settleMs < MIN_SETTLE_MS || settleMs > MAX_SETTLE_MS)
      errors.settleMs = `Use whole milliseconds from ${MIN_SETTLE_MS} to ${MAX_SETTLE_MS}.`;
    if (root !== "" && absolutePath(root) && settleMs !== null)
      config = {
        root,
        recursive: draft.recursive,
        settleMs,
        ...(parseIgnoreGlobs(draft.ignoreGlobs).length === 0
          ? {}
          : { ignoreGlobs: parseIgnoreGlobs(draft.ignoreGlobs) }),
      };
  }
  if (Object.keys(errors).length > 0) return { errors, input: null };
  const prompt = draft.prompt.trim();
  return {
    errors,
    input: {
      ...(draft.sourceId === null ? {} : { sourceId: draft.sourceId }),
      kind: draft.kind,
      enabled: draft.enabled,
      config,
      ...(prompt === "" ? {} : { prompt }),
    },
  };
}

/* -------------------------------------------------------- settings -- */

export interface ResidentSettingsPayload {
  readonly title: string;
  readonly dailyBudgetUsdPerDay: number | null;
  readonly providerRetryLimit: number;
  /**
   * The Resident's standing prompt, always sent: `null` clears it, and the
   * store keeps the stored text only if the key were omitted, which this form
   * never does.
   */
  readonly prompt: string | null;
}

/**
 * The Resident's own Telegram bot, as the panel writes it.
 *
 * `credentialRef` and `botUsername` are omitted when this panel has not just
 * verified a token: the core then keeps the stored reference, so enabling an
 * already-configured bot never asks for its token a second time.
 */
export interface ResidentTelegramPayload {
  readonly enabled: boolean;
  readonly credentialRef?: string;
  readonly botUsername?: string;
}

export interface ResidentSettingsDraft {
  readonly title: string;
  /** Free text so an empty field means "no ceiling" instead of `0`. */
  readonly dailyBudgetUsd: string;
  readonly providerRetryLimit: string;
  /** Empty means no standing prompt. */
  readonly prompt: string;
}

export type ResidentSettingsField =
  | "title"
  | "dailyBudgetUsd"
  | "providerRetryLimit"
  | "prompt";

export interface ResidentSettingsValidation {
  readonly errors: Partial<Record<ResidentSettingsField, string>>;
  readonly payload: ResidentSettingsPayload | null;
}

const MIN_RETRY_LIMIT = 1;
const MAX_RESIDENT_SETTINGS_RETRY_LIMIT = 50;

/** The settings form's opening values, read from the Resident row. */
export function residentSettingsDraft(resident: ResidentView): ResidentSettingsDraft {
  return {
    title: resident.title,
    dailyBudgetUsd:
      resident.dailyBudgetUsdPerDay === null
        ? ""
        : String(resident.dailyBudgetUsdPerDay),
    providerRetryLimit: String(resident.providerRetryLimit),
    prompt: resident.prompt ?? "",
  };
}

/** Validates the panel's settings form before `resident_settings_update`. */
export function validateResidentSettings(
  draft: ResidentSettingsDraft,
): ResidentSettingsValidation {
  const errors: Partial<Record<ResidentSettingsField, string>> = {};
  const title = draft.title.trim();
  if (title === "") errors.title = "A Resident needs a title.";
  else if (Array.from(title).length > 200)
    errors.title = "A title is at most 200 characters.";
  let budget: number | null = null;
  const budgetText = draft.dailyBudgetUsd.trim();
  if (budgetText !== "") {
    const parsed = Number(budgetText);
    if (!Number.isFinite(parsed) || parsed < 0)
      errors.dailyBudgetUsd = "Enter a non-negative amount, or leave it empty.";
    else budget = parsed;
  }
  const retry = wholeNumber(draft.providerRetryLimit);
  if (
    retry === null ||
    retry < MIN_RETRY_LIMIT ||
    retry > MAX_RESIDENT_SETTINGS_RETRY_LIMIT
  )
    errors.providerRetryLimit = `Use a whole number from ${MIN_RETRY_LIMIT} to ${MAX_RESIDENT_SETTINGS_RETRY_LIMIT}.`;
  const promptFailure = residentPromptError(draft.prompt);
  if (promptFailure !== null) errors.prompt = promptFailure;
  if (Object.keys(errors).length > 0) return { errors, payload: null };
  const prompt = draft.prompt.trim();
  return {
    errors,
    payload: {
      title,
      // `null` clears the ceiling; an omitted key would keep the stored one.
      dailyBudgetUsdPerDay: budget,
      providerRetryLimit: retry as number,
      // `null` clears the standing prompt; blank text is never stored.
      prompt: prompt === "" ? null : prompt,
    },
  };
}
