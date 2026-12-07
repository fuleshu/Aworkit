import { useEffect, useState } from "react";
import {
  formatResidentCost,
  RESIDENT_SUPERSEDED_REASON,
  residentBadge,
  residentControlAvailability,
  residentPauseLabel,
  residentRestartAvailability,
  residentSourceSummary,
  residentStartNowAvailability,
  type ResidentSnapshot,
} from "./resident";
import { useNextRunCountdown } from "./useNextRunCountdown";
import "./resident.css";

export type ResidentConfirm = (title: string, body: string) => Promise<boolean>;

export interface ResidentHeaderProps {
  readonly snapshot: ResidentSnapshot | null;
  readonly loading: boolean;
  readonly error: string | null;
  /** A Resident command is awaiting its committed receipt. */
  readonly pending: boolean;
  readonly confirm?: ResidentConfirm;
  /** Whether this workspace is selected; the countdown ticks only there. */
  readonly visible?: boolean;
  /** Opens the panel that edits sources, settings and the daily ceiling. */
  readonly onOpenPanel: () => void;
  /** Admits one manual pass and resolves to whether the core accepted it. */
  readonly onStartNow: () => Promise<boolean>;
  /**
   * Confirms and dispatches `resident_restart`. The core creates and selects
   * the new Run, so this never navigates by itself.
   */
  readonly onRestart: () => Promise<void>;
  /** The Chat a Restart recorded as this Run's successor, when it is loaded. */
  readonly successorChatId?: string | null;
  /** Selects that successor through the ordinary `select_chat` intent. */
  readonly onOpenSuccessor?: (chatId: string) => void;
  readonly onDelete: () => void;
}

/**
 * The Resident facts under the Chat title.
 *
 * It shows the operational read model only; the timeline stays the ordinary
 * Chat activity. Controls live in the strip above the composer so the header
 * never offers the same action twice.
 */
export function ResidentHeader({
  snapshot,
  loading,
  error,
  pending,
  confirm,
  visible = true,
  onOpenPanel,
  onStartNow,
  onRestart,
  successorChatId = null,
  onOpenSuccessor,
  onDelete,
}: ResidentHeaderProps): React.JSX.Element | null {
  const [deleting, setDeleting] = useState(false);
  const [starting, setStarting] = useState(false);
  const [restarting, setRestarting] = useState(false);
  const [queued, setQueued] = useState(false);
  const cue = useNextRunCountdown(snapshot, visible);
  useEffect(() => {
    if (!queued) return;
    const timer = window.setTimeout(() => setQueued(false), 4_000);
    return () => window.clearTimeout(timer);
  }, [queued]);
  if (snapshot === null)
    return loading ? (
      <section
        aria-busy="true"
        aria-label="Resident"
        className="resident-header resident-header--loading"
      >
        Reading Resident state…
      </section>
    ) : null;
  const resident = snapshot.resident;
  const badge = residentBadge(
    resident.state,
    resident.pauseReason,
    snapshot.queue.pendingCount,
  );
  const pauseLabel = residentPauseLabel(resident.pauseReason);
  const startAvailability = residentStartNowAvailability(snapshot, pending);
  const restartAvailability = residentRestartAvailability(
    resident.state,
    pending || restarting,
  );
  const start = async () => {
    if (!startAvailability.enabled || starting) return;
    setStarting(true);
    try {
      if (await onStartNow()) setQueued(true);
    } finally {
      setStarting(false);
    }
  };
  const restart = async () => {
    if (!restartAvailability.enabled) return;
    setRestarting(true);
    try {
      await onRestart();
    } finally {
      setRestarting(false);
    }
  };
  const remove = async () => {
    if (pending || deleting) return;
    if (confirm !== undefined) {
      const accepted = await confirm(
        "Delete Resident?",
        `Delete “${resident.title}”? Its Chat record is tombstoned and its timer stops.`,
      );
      if (!accepted) return;
    }
    setDeleting(true);
    try {
      onDelete();
    } finally {
      setDeleting(false);
    }
  };
  return (
    <section aria-label="Resident" className="resident-header">
      <div className="resident-header-facts">
        <span
          className={`resident-badge tone-${badge.tone}${badge.outline ? " outline" : ""}`}
          title={
            resident.state === "paused" && resident.pauseDetail !== null
              ? `${badge.label} — ${resident.pauseDetail}`
              : `Resident is ${badge.label.toLowerCase()}`
          }
        >
          {badge.label}
        </span>
        {resident.state === "paused" && pauseLabel !== null && (
          <span className="resident-pause" title={resident.pauseDetail ?? undefined}>
            {resident.pauseDetail ?? pauseLabel}
          </span>
        )}
        <span className="resident-fact" title="The trigger sources that wake this Resident">
          {residentSourceSummary(snapshot.sources)}
        </span>
        <span className="resident-fact resident-fact--next" title={cue.title}>
          {cue.label}
        </span>
        <span
          className="resident-fact"
          title="Prompts waiting behind the current pass"
        >
          {snapshot.queue.pendingCount === 0
            ? "Queue empty"
            : `${snapshot.queue.pendingCount} queued`}
        </span>
        <span
          className="resident-fact"
          title={
            snapshot.unpriced
              ? "At least one model call had no pricing, so the daily ceiling cannot account for today's cost"
              : "Model and tool cost accrued today"
          }
        >
          Today{" "}
          {snapshot.unpriced
            ? "—"
            : formatResidentCost(snapshot.usageToday.totalMicros)}
          {snapshot.unpriced ? " (unpriced)" : ""}
        </span>
        {resident.providerFailureStreak > 0 && (
          <span
            className="resident-fact resident-fact--failure"
            title="Consecutive provider failures before this Resident pauses"
          >
            {resident.providerFailureStreak}/{resident.providerRetryLimit} provider failures
          </span>
        )}
        {resident.dailyBudgetUsdPerDay !== null && (
          <span
            className="resident-fact"
            title={
              snapshot.usageToday.remainingMicros === null
                ? "The daily ceiling this Resident pauses at"
                : "The daily ceiling this Resident pauses at, and what is left of it today"
            }
          >
            Budget ${resident.dailyBudgetUsdPerDay.toFixed(2)}
            {snapshot.usageToday.remainingMicros === null
              ? ""
              : ` · ${formatResidentCost(
                  Math.max(0, snapshot.usageToday.remainingMicros),
                )} left`}
          </span>
        )}
      </div>
      <div className="resident-header-actions">
        {successorChatId !== null && onOpenSuccessor !== undefined && (
          <button
            className="resident-open-successor"
            title={`Open the Run that replaced this one (${successorChatId})`}
            type="button"
            onClick={() => onOpenSuccessor(successorChatId)}
          >
            Open the current Run
          </button>
        )}
        {queued && (
          <span className="resident-start-note" role="status">
            Queued for the next tick
          </span>
        )}
        <button
          className="primary-action resident-start-now"
          disabled={!startAvailability.enabled || starting}
          title={
            startAvailability.reason ??
            "Queue one pass now; the supervisor dispatches it on its next tick"
          }
          type="button"
          onClick={() => void start()}
        >
          {starting ? "Starting…" : "Start now"}
        </button>
        <button
          className="resident-panel-open"
          disabled={pending}
          title={
            pending
              ? "Wait for the Resident command to settle"
              : "Open trigger sources, the daily ceiling and Resident health"
          }
          type="button"
          onClick={onOpenPanel}
        >
          Resident panel
        </button>
        <button
          className="resident-restart"
          disabled={!restartAvailability.enabled}
          title={
            restartAvailability.reason ??
            "Stop the current pass, start a fresh Run with the current workflow and tools, and keep the previous conversation as restarted history"
          }
          type="button"
          onClick={() => void restart()}
        >
          {restarting ? "Restarting…" : "Restart"}
        </button>
        <button
          className="resident-delete"
          disabled={pending || deleting}
          title={
            pending
              ? "Wait for the Resident command to settle"
              : "Delete this Resident and tombstone its Chat"
          }
          type="button"
          onClick={() => void remove()}
        >
          Delete
        </button>
      </div>
      {error !== null && (
        <p className="resident-header-error" role="alert">
          {error}
        </p>
      )}
    </section>
  );
}

export interface ResidentControlStripProps {
  readonly state: ResidentSnapshot["resident"]["state"];
  readonly queueDepth: number;
  readonly pending: boolean;
  readonly confirm?: ResidentConfirm;
  readonly onPause: () => void;
  readonly onResume: () => void;
  readonly onStopPass: () => void;
  readonly onClearQueue: () => void;
}

/**
 * The compact lifecycle strip above the composer.
 *
 * It adds no second composer: ordinary Send is still the Chat command path,
 * and this row only offers the Resident's own dispatch controls.
 */
export function ResidentControlStrip({
  state,
  queueDepth,
  pending,
  confirm,
  onPause,
  onResume,
  onStopPass,
  onClearQueue,
}: ResidentControlStripProps): React.JSX.Element {
  const available = residentControlAvailability(state, queueDepth, pending);
  const [clearing, setClearing] = useState(false);
  const clear = async () => {
    if (!available.clearQueue || clearing) return;
    if (confirm !== undefined) {
      const accepted = await confirm(
        "Clear the queue?",
        "Pending prompts are dropped. A pass that is already running continues to completion.",
      );
      if (!accepted) return;
    }
    setClearing(true);
    try {
      onClearQueue();
    } finally {
      setClearing(false);
    }
  };
  return (
    <div aria-label="Resident controls" className="resident-controls" role="group">
      <span className="resident-controls-label">Resident</span>
      <button
        disabled={!available.pause}
        title={
          available.pause
            ? "Stop dispatching new passes; a running pass is not cancelled"
            : state === "superseded"
              ? RESIDENT_SUPERSEDED_REASON
              : state === "completed"
                ? "A completed Resident cannot be paused"
                : "This Resident is already paused"
        }
        type="button"
        onClick={onPause}
      >
        Pause
      </button>
      <button
        disabled={!available.resume}
        title={
          available.resume
            ? "Resume dispatch and re-arm the timer from now"
            : state === "superseded"
              ? RESIDENT_SUPERSEDED_REASON
              : "Only a paused Resident can resume"
        }
        type="button"
        onClick={onResume}
      >
        Resume
      </button>
      <button
        disabled={!available.stopPass}
        title={
          available.stopPass
            ? "Cancel the running pass and leave the Resident idle"
            : state === "superseded"
              ? RESIDENT_SUPERSEDED_REASON
              : "No pass is running"
        }
        type="button"
        onClick={onStopPass}
      >
        Stop pass
      </button>
      <button
        disabled={!available.clearQueue || clearing}
        title={
          available.clearQueue
            ? "Drop pending prompts; a running pass continues"
            : state === "superseded"
              ? RESIDENT_SUPERSEDED_REASON
              : "Nothing is waiting in the queue"
        }
        type="button"
        onClick={() => void clear()}
      >
        Clear queue
      </button>
    </div>
  );
}
