import { useEffect, useId, useRef, useState } from "react";
import { useCopyFeedback } from "./clipboard";
import {
  apiSource,
  DEFAULT_WATCH_IGNORE_GLOBS,
  formatResidentCost,
  formatResidentDuration,
  formatResidentTime,
  intervalConfig,
  RESIDENT_SUPERSEDED_REASON,
  residentBadge,
  residentBudgetProgress,
  residentLastPassLabel,
  residentPauseReasonLabel,
  residentRestartAvailability,
  normalizedScheduleLabel,
  residentSettingsDraft,
  residentSourceDetail,
  residentSourceTitle,
  residentStartNowAvailability,
  scheduleUnitLabel,
  SCHEDULE_UNITS,
  sourceDraftFor,
  validateResidentSettings,
  validateSourceDraft,
  watchConfig,
  type ResidentSettingsDraft,
  type ResidentSettingsField,
  type ResidentSettingsPayload,
  type ResidentSnapshot,
  type ResidentSource,
  type ResidentSourceInput,
  type ResidentSourceKind,
  type ResidentTelegramPayload,
  type ScheduleUnit,
  type SourceDraft,
  type SourceDraftField,
} from "./resident";
import type { ResidentConfirm } from "./ResidentControls";
import { useNextRunCountdown } from "./useNextRunCountdown";
import { createSettingsV2CorePort } from "../workbench/settingsV2Port";
import { storeTelegramBotToken } from "../workbench/settings-v2/telegramPort";
import { useTelegramBot } from "../workbench/settings-v2/useTelegramBot";
import "./resident.css";

export interface ResidentPanelProps {
  /** The same live read model the header renders. */
  readonly snapshot: ResidentSnapshot;
  /** A Resident command is awaiting its committed receipt. */
  readonly pending: boolean;
  /** The core's refusal of the last save, once it is known. */
  readonly refusal: string | null;
  readonly confirm?: ResidentConfirm;
  /** The operating system's folder chooser for a watch root. */
  readonly pickFolder?: () => Promise<string | null>;
  /** Dispatches `resident_source_upsert`; false means it was refused. */
  readonly onUpsertSource: (input: ResidentSourceInput) => Promise<boolean>;
  /** Dispatches `resident_source_delete`; false means it was refused. */
  readonly onDeleteSource: (sourceId: string) => Promise<boolean>;
  /** Dispatches `resident_settings_update`; false means it was refused. */
  readonly onUpdateSettings: (
    settings: ResidentSettingsPayload,
  ) => Promise<boolean>;
  /** Dispatches `resident_telegram_update`; false means it was refused. */
  readonly onUpdateTelegram: (
    telegram: ResidentTelegramPayload,
  ) => Promise<boolean>;
  /** Dispatches `resident_run_now`; false means it was refused. */
  readonly onStartNow: () => Promise<boolean>;
  /**
   * Confirms and dispatches `resident_restart` through the same typed command
   * surface as the header. The core selects the new Run; the panel never
   * navigates on its own.
   */
  readonly onRestart: () => Promise<void>;
  /** The successor a Restart recorded, once that event is in the loaded window. */
  readonly successorChatId?: string | null;
  /** Selects the successor Chat; the panel closes with the old Run. */
  readonly onOpenSuccessor?: (chatId: string) => void;
  /** Deletes the Resident; the header owns the same confirmation. */
  readonly onDelete: () => void;
  readonly onClose: () => void;
}

const SOURCE_KINDS: readonly {
  readonly kind: ResidentSourceKind;
  readonly title: string;
  readonly body: string;
}[] = [
  {
    kind: "interval",
    title: "Timer",
    body: "Wake on a fixed period or at a local time of day.",
  },
  {
    kind: "watch",
    title: "Folder watch",
    body: "Wake once a changed folder has settled, with the changed paths.",
  },
  {
    kind: "api",
    title: "HTTP API",
    body: "Wake when a local caller posts a prompt to the loopback listener.",
  },
];

/**
 * The Resident panel: a modal workspace for every operational fact.
 *
 * The layout follows `aworkit.residents.schedule-and-panel-v2` §4: a wide
 * two-column dialog with sticky chrome, trigger sources and their inline editor
 * on the left, health, settings and the danger zone on the right. It owns no
 * Resident state of its own: the reads come from the 2 s snapshot and every
 * write is a typed command the workspace dispatches through the ordinary
 * gateway. A refused write keeps the form exactly as the user typed it and
 * states the core's reason.
 */
export function ResidentPanel({
  snapshot,
  pending,
  refusal,
  confirm,
  pickFolder,
  onUpsertSource,
  onDeleteSource,
  onUpdateSettings,
  onUpdateTelegram,
  onStartNow,
  onRestart,
  successorChatId = null,
  onOpenSuccessor,
  onDelete,
  onClose,
}: ResidentPanelProps): React.JSX.Element {
  const dialog = useRef<HTMLDialogElement>(null);
  const editorPanel = useRef<HTMLFormElement>(null);
  const headingId = useId();
  const settingsFormId = `${headingId}-settings-form`;
  const resident = snapshot.resident;
  const [settings, setSettings] = useState<ResidentSettingsDraft>(() =>
    residentSettingsDraft(resident),
  );
  const [settingsErrors, setSettingsErrors] = useState<
    Partial<Record<ResidentSettingsField, string>>
  >({});
  const [editor, setEditor] = useState<SourceDraft | null>(null);
  const [pickerOpen, setPickerOpen] = useState(false);
  const [sourceErrors, setSourceErrors] = useState<
    Partial<Record<SourceDraftField, string>>
  >({});
  const [saving, setSaving] = useState(false);
  const [refused, setRefused] = useState(false);
  const [deleting, setDeleting] = useState<string | null>(null);
  const [starting, setStarting] = useState(false);
  const [restarting, setRestarting] = useState(false);
  const [queued, setQueued] = useState(false);
  const cue = useNextRunCountdown(snapshot);
  const now = Date.now();

  useEffect(() => {
    const previous =
      document.activeElement instanceof HTMLElement
        ? document.activeElement
        : null;
    dialog.current?.showModal();
    // A modal dialog blocks interaction, but a wheel can still scroll the page
    // behind it; the panel owns the viewport while it is open.
    const previousOverflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";
    // Focus the workspace itself. Landing in the title field on open looked
    // like an error ring and drew attention away from the sources.
    dialog.current?.focus({ preventScroll: true });
    return () => {
      document.body.style.overflow = previousOverflow;
      if (previous?.isConnected) previous.focus({ preventScroll: true });
    };
  }, []);

  const busy = pending || saving;
  const editingSource = editor === null ? null : (editor.sourceId ?? "new");
  useEffect(() => {
    if (editingSource === null) return;
    // Open the editor fully, including its actions, instead of leaving the
    // Save row under the fold.
    editorPanel.current?.scrollIntoView({ block: "nearest" });
  }, [editingSource]);
  const badge = residentBadge(
    resident.state,
    resident.pauseReason,
    snapshot.queue.pendingCount,
  );
  const progress = residentBudgetProgress(snapshot);
  const pauseLabel = residentPauseReasonLabel(resident.pauseReason);
  const api = apiSource(snapshot.sources);
  const savedSettings = residentSettingsDraft(resident);
  const settingsDirty =
    settings.title !== savedSettings.title ||
    settings.dailyBudgetUsd !== savedSettings.dailyBudgetUsd ||
    settings.providerRetryLimit !== savedSettings.providerRetryLimit ||
    settings.prompt !== savedSettings.prompt;
  const dirty = settingsDirty || editor !== null;
  const startAvailability = residentStartNowAvailability(snapshot, pending);
  // A superseded Run keeps every fact visible but accepts no edit: its
  // successor owns the configuration, so fields are disabled with the reason
  // instead of failing after a round trip.
  const restarted = resident.state === "superseded";
  const restartAvailability = residentRestartAvailability(
    resident.state,
    pending || restarting,
  );

  useEffect(() => {
    if (!queued) return;
    const timer = window.setTimeout(() => setQueued(false), 4_000);
    return () => window.clearTimeout(timer);
  }, [queued]);

  const requestClose = async () => {
    if (saving) return;
    if (dirty && confirm !== undefined) {
      const accepted = await confirm(
        "Discard unsaved changes?",
        "Closing the panel discards the trigger source you are editing and any unsaved settings.",
      );
      if (!accepted) return;
    }
    onClose();
  };

  const start = async () => {
    if (!startAvailability.enabled || starting) return;
    setStarting(true);
    try {
      if (await onStartNow()) {
        setQueued(true);
        setRefused(false);
      } else setRefused(true);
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

  const editSettings = (patch: Partial<ResidentSettingsDraft>) => {
    setSettings((current) => ({ ...current, ...patch }));
    setRefused(false);
  };

  const saveSettings = async () => {
    if (busy || restarted) return;
    const validation = validateResidentSettings(settings);
    setSettingsErrors(validation.errors);
    if (validation.payload === null) return;
    setSaving(true);
    setRefused(false);
    const accepted = await onUpdateSettings(validation.payload);
    setSaving(false);
    if (accepted) {
      // The core trims and normalises the values it stored; keeping the raw
      // text would leave the form permanently dirty after a successful save.
      setSettings({
        title: validation.payload.title,
        dailyBudgetUsd:
          validation.payload.dailyBudgetUsdPerDay === null
            ? ""
            : String(validation.payload.dailyBudgetUsdPerDay),
        providerRetryLimit: String(validation.payload.providerRetryLimit),
        prompt: validation.payload.prompt ?? "",
      });
    } else setRefused(true);
  };

  const startCreate = (kind: ResidentSourceKind) => {
    if (restarted) return;
    setEditor(sourceDraftFor(kind));
    setSourceErrors({});
    setPickerOpen(false);
    setRefused(false);
  };

  const startEdit = (source: ResidentSource) => {
    if (restarted) return;
    setEditor(sourceDraftFor(source.kind, source));
    setSourceErrors({});
    setRefused(false);
  };

  const editSource = (patch: Partial<SourceDraft>) => {
    setEditor((current) =>
      current === null ? current : { ...current, ...patch },
    );
    setRefused(false);
  };

  const saveSource = async () => {
    if (busy || restarted || editor === null) return;
    const validation = validateSourceDraft(editor);
    setSourceErrors(validation.errors);
    if (validation.input === null) return;
    setSaving(true);
    setRefused(false);
    const accepted = await onUpsertSource(validation.input);
    setSaving(false);
    if (accepted) setEditor(null);
    else setRefused(true);
  };

  const toggleSource = async (source: ResidentSource) => {
    if (busy || restarted) return;
    setRefused(false);
    const accepted = await onUpsertSource({
      sourceId: source.sourceId,
      kind: source.kind,
      config: sourceConfigRecord(source),
      ...(source.prompt === null ? {} : { prompt: source.prompt }),
      enabled: !source.enabled,
    });
    if (!accepted) setRefused(true);
  };

  const removeSource = async (source: ResidentSource) => {
    if (busy || restarted || deleting !== null) return;
    if (confirm !== undefined) {
      const accepted = await confirm(
        "Delete this trigger source?",
        `${residentSourceTitle(source.kind)} — ${residentSourceDetail(
          source,
        )}. A pass that is already running continues to completion.`,
      );
      if (!accepted) return;
    }
    setDeleting(source.sourceId);
    setRefused(false);
    const accepted = await onDeleteSource(source.sourceId);
    setDeleting(null);
    if (!accepted) setRefused(true);
    else if (editor?.sourceId === source.sourceId) setEditor(null);
  };

  const removeResident = async () => {
    if (busy) return;
    if (confirm !== undefined) {
      const accepted = await confirm(
        "Delete Resident?",
        `Delete “${resident.title}”? Its Chat record is tombstoned and its timer stops.`,
      );
      if (!accepted) return;
    }
    onDelete();
  };

  const chooseRoot = async () => {
    if (pickFolder === undefined) return;
    const chosen = await pickFolder();
    if (chosen !== null) editSource({ root: chosen });
  };

  const fieldError = (name: string, message: string | undefined) =>
    message === undefined ? null : (
      <p
        className="resident-field-error"
        id={`${headingId}-${name}-error`}
        role="alert"
      >
        {message}
      </p>
    );

  const described = (name: string, message: string | undefined) =>
    message === undefined ? undefined : `${headingId}-${name}-error`;

  // A native modal already traps focus; this keeps the promise in a webview
  // that does not, and makes Tab order explicit for the test harness.
  const trapFocus = (event: React.KeyboardEvent<HTMLDialogElement>) => {
    if (event.key !== "Tab" || dialog.current === null) return;
    const focusable = Array.from(
      dialog.current.querySelectorAll<HTMLElement>(
        'a[href], button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])',
      ),
    );
    if (focusable.length === 0) return;
    const first = focusable[0];
    const last = focusable[focusable.length - 1];
    if (event.shiftKey && document.activeElement === first) {
      event.preventDefault();
      last?.focus();
    } else if (!event.shiftKey && document.activeElement === last) {
      event.preventDefault();
      first?.focus();
    }
  };

  return (
    <dialog
      ref={dialog}
      aria-labelledby={headingId}
      className="workbench-dialog resident-panel"
      tabIndex={-1}
      onCancel={(event) => {
        event.preventDefault();
        void requestClose();
      }}
      onKeyDown={trapFocus}
    >
      <header className="resident-panel-header">
        <div className="resident-panel-heading">
          <p className="eyebrow">RESIDENT</p>
          <h2 id={headingId}>{resident.title.trim() === "" ? "Resident" : resident.title}</h2>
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
        </div>
        <div className="resident-panel-header-actions">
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
            className="resident-panel-close"
            disabled={saving}
            title={
              saving
                ? "Wait for the Resident change to settle"
                : "Close the Resident panel"
            }
            type="button"
            onClick={() => void requestClose()}
          >
            Close
          </button>
        </div>
      </header>

      <div className="resident-panel-body">
        <div className="resident-panel-main">
          {restarted && (
            <p className="resident-notice" role="status">
              This run was restarted. Its settings and trigger sources are
              read-only; the new Run continues with the same workflow and tools.
            </p>
          )}
          <section
            aria-labelledby={`${headingId}-sources`}
            className="resident-section"
          >
            <div className="resident-section-head">
              <h3 id={`${headingId}-sources`}>Trigger sources</h3>
              <button
                aria-expanded={pickerOpen}
                disabled={busy || restarted || resident.state === "completed"}
                title={
                  restarted
                    ? RESIDENT_SUPERSEDED_REASON
                    : resident.state === "completed"
                      ? "A completed Resident's sources are stopped"
                      : "Add a timer, a folder watch or the HTTP API"
                }
                type="button"
                onClick={() => setPickerOpen((open) => !open)}
              >
                Add source
              </button>
            </div>

            {snapshot.sources.length === 0 ? (
              <p className="resident-helper">
                No trigger source. Add a timer, a folder watch or the HTTP API.
              </p>
            ) : (
              <ul className="resident-source-list">
                {snapshot.sources.map((source) => (
                  <SourceCard
                    key={source.sourceId}
                    source={source}
                    busy={busy}
                    readOnly={restarted}
                    deleting={deleting === source.sourceId}
                    now={now}
                    onEdit={() => startEdit(source)}
                    onDelete={() => void removeSource(source)}
                    onToggle={() => void toggleSource(source)}
                  />
                ))}
              </ul>
            )}

            {pickerOpen && editor === null && (
              <div
                aria-label="Add a trigger source"
                className="resident-kind-picker"
                role="group"
              >
                {SOURCE_KINDS.map((choice) => (
                  <button
                    key={choice.kind}
                    aria-label={`Add ${choice.title}`}
                    className="resident-kind-card"
                    disabled={busy}
                    title={`Add ${choice.title.toLowerCase()}`}
                    type="button"
                    onClick={() => startCreate(choice.kind)}
                  >
                    <strong>{choice.title}</strong>
                    <span>{choice.body}</span>
                  </button>
                ))}
              </div>
            )}

            {editor !== null && (
              <form
                className="resident-source-editor"
                ref={editorPanel}
                onSubmit={(event) => {
                  event.preventDefault();
                  void saveSource();
                }}
              >
                <div className="resident-editor-heading">
                  <h4>
                    {editor.sourceId === null
                      ? `New ${residentSourceTitle(editor.kind).toLowerCase()}`
                      : `Edit ${residentSourceTitle(editor.kind).toLowerCase()}`}
                  </h4>
                  {editor.kind !== "api" && (
                    <label className="resident-switch">
                      <input
                        aria-label="Source enabled"
                        checked={editor.enabled}
                        title="Store the source and let it wake the Resident"
                        type="checkbox"
                        onChange={(event) =>
                          editSource({ enabled: event.target.checked })
                        }
                      />
                      <span>{editor.enabled ? "Enabled" : "Disabled"}</span>
                    </label>
                  )}
                </div>

                {editor.kind === "interval" && (
                  <>
                    <div
                      aria-label="Schedule kind"
                      className="resident-segmented"
                      role="group"
                    >
                      <button
                        aria-pressed={editor.scheduleKind === "every"}
                        title="Wake on a fixed period"
                        type="button"
                        onClick={() => editSource({ scheduleKind: "every" })}
                      >
                        Every
                      </button>
                      <button
                        aria-pressed={editor.scheduleKind === "daily"}
                        title="Wake once a day at a local time"
                        type="button"
                        onClick={() => editSource({ scheduleKind: "daily" })}
                      >
                        Daily at
                      </button>
                    </div>

                    {editor.scheduleKind === "every" ? (
                      <div className="resident-field-row">
                        <label className="resident-field" htmlFor={`${headingId}-every`}>
                          <span>Repeat every</span>
                          <input
                            id={`${headingId}-every`}
                            aria-describedby={described(
                              "every",
                              sourceErrors.everyValue,
                            )}
                            aria-invalid={sourceErrors.everyValue !== undefined}
                            inputMode="numeric"
                            min={1}
                            title="How many units between two runs, from 30 seconds to 30 days in total"
                            type="number"
                            value={editor.everyValue}
                            onChange={(event) =>
                              editSource({ everyValue: event.target.value })
                            }
                          />
                          {fieldError("every", sourceErrors.everyValue)}
                        </label>
                        <label className="resident-field" htmlFor={`${headingId}-unit`}>
                          <span>Unit</span>
                          <select
                            id={`${headingId}-unit`}
                            title="Seconds, minutes, hours or days"
                            value={editor.everyUnit}
                            onChange={(event) =>
                              editSource({
                                everyUnit: event.target.value as ScheduleUnit,
                              })
                            }
                          >
                            {SCHEDULE_UNITS.map((unit) => (
                              <option key={unit} value={unit}>
                                {scheduleUnitLabel(unit, 2)}
                              </option>
                            ))}
                          </select>
                        </label>
                      </div>
                    ) : (
                      <label className="resident-field" htmlFor={`${headingId}-daily`}>
                        <span>Run at</span>
                        <input
                          id={`${headingId}-daily`}
                          aria-describedby={described(
                            "daily",
                            sourceErrors.dailyAt,
                          )}
                          aria-invalid={sourceErrors.dailyAt !== undefined}
                          title="The local time this Resident runs each day"
                          type="time"
                          value={editor.dailyAt}
                          onChange={(event) =>
                            editSource({ dailyAt: event.target.value })
                          }
                        />
                        {fieldError("daily", sourceErrors.dailyAt)}
                      </label>
                    )}

                    <details className="resident-advanced">
                      <summary title="Startup jitter and the exact period">
                        Advanced
                      </summary>
                      <label className="resident-field" htmlFor={`${headingId}-jitter`}>
                        <span>Startup jitter (seconds)</span>
                        <input
                          id={`${headingId}-jitter`}
                          aria-describedby={described(
                            "jitter",
                            sourceErrors.jitterSeconds,
                          )}
                          aria-invalid={sourceErrors.jitterSeconds !== undefined}
                          inputMode="numeric"
                          title="Up to 30 seconds of spread so several Residents do not wake together"
                          value={editor.jitterSeconds}
                          onChange={(event) =>
                            editSource({ jitterSeconds: event.target.value })
                          }
                        />
                        {fieldError("jitter", sourceErrors.jitterSeconds)}
                      </label>
                      <p className="resident-helper">
                        Jitter delays only the first evaluation after startup; it
                        never shifts the stored boundary.
                      </p>
                    </details>
                  </>
                )}

                {editor.kind === "watch" && (
                  <>
                    <label className="resident-field" htmlFor={`${headingId}-root`}>
                      <span>Watched folder</span>
                      <input
                        id={`${headingId}-root`}
                        aria-describedby={described("root", sourceErrors.root)}
                        aria-invalid={sourceErrors.root !== undefined}
                        placeholder="/absolute/path/to/folder"
                        title="The absolute folder this source observes"
                        value={editor.root}
                        onChange={(event) =>
                          editSource({ root: event.target.value })
                        }
                      />
                      {fieldError("root", sourceErrors.root)}
                    </label>
                    {pickFolder !== undefined && (
                      <div className="resident-source-pick">
                        <button
                          disabled={busy}
                          title="Choose the watched folder with the operating system's chooser"
                          type="button"
                          onClick={() => void chooseRoot()}
                        >
                          Choose folder…
                        </button>
                      </div>
                    )}
                    <label className="resident-switch">
                      <input
                        checked={editor.recursive}
                        title="Observe the folder's subfolders too"
                        type="checkbox"
                        onChange={(event) =>
                          editSource({ recursive: event.target.checked })
                        }
                      />
                      <span>Include subfolders</span>
                    </label>
                    <label className="resident-field" htmlFor={`${headingId}-globs`}>
                      <span>Ignore globs</span>
                      <textarea
                        id={`${headingId}-globs`}
                        aria-describedby={described(
                          "globs",
                          sourceErrors.ignoreGlobs,
                        )}
                        aria-invalid={sourceErrors.ignoreGlobs !== undefined}
                        placeholder={DEFAULT_WATCH_IGNORE_GLOBS.join("\n")}
                        rows={3}
                        title={`One glob per line. Empty keeps the default: ${DEFAULT_WATCH_IGNORE_GLOBS.join(", ")}`}
                        value={editor.ignoreGlobs}
                        onChange={(event) =>
                          editSource({ ignoreGlobs: event.target.value })
                        }
                      />
                      {fieldError("globs", sourceErrors.ignoreGlobs)}
                    </label>
                    <label className="resident-field" htmlFor={`${headingId}-settle`}>
                      <span>Settle window (ms)</span>
                      <input
                        id={`${headingId}-settle`}
                        aria-describedby={described(
                          "settle",
                          sourceErrors.settleMs,
                        )}
                        aria-invalid={sourceErrors.settleMs !== undefined}
                        inputMode="numeric"
                        title="How long the folder must stay quiet before one prompt is admitted, from 100 to 10000 ms"
                        value={editor.settleMs}
                        onChange={(event) =>
                          editSource({ settleMs: event.target.value })
                        }
                      />
                      {fieldError("settle", sourceErrors.settleMs)}
                    </label>
                  </>
                )}

                {editor.kind === "api" && (
                  <>
                    <label className="resident-switch">
                      <input
                        aria-label="Source enabled"
                        checked={editor.enabled}
                        title="Let the loopback listener wake the Resident"
                        type="checkbox"
                        onChange={(event) =>
                          editSource({ enabled: event.target.checked })
                        }
                      />
                      <span>Enabled</span>
                    </label>
                    <p className="resident-helper">
                      One loopback listener serves every API source. It starts
                      while an enabled API source exists and stops when none does.
                    </p>
                  </>
                )}

                <label className="resident-field" htmlFor={`${headingId}-prompt`}>
                  <span>Prompt override</span>
                  <textarea
                    id={`${headingId}-prompt`}
                    aria-describedby={`${headingId}-prompt-help`}
                    className="resident-prompt"
                    placeholder="Empty uses the Resident prompt."
                    rows={8}
                    title="Optional override for this source only; empty uses the Resident prompt"
                    value={editor.prompt}
                    onChange={(event) => editSource({ prompt: event.target.value })}
                  />
                </label>
                <p className="resident-helper" id={`${headingId}-prompt-help`}>
                  Empty uses the Resident prompt. A non-empty override replaces
                  it for this source only. Placeholders: {"{source}"} is the
                  Resident title, {"{time}"} the trigger's local time and{" "}
                  {"{paths}"} the changed paths of a folder watch. Drag the lower
                  edge to resize the field.
                </p>

                <div className="resident-editor-actions">
                  <button
                    disabled={busy}
                    title="Discard this source draft"
                    type="button"
                    onClick={() => {
                      setEditor(null);
                      setSourceErrors({});
                    }}
                  >
                    Cancel
                  </button>
                  <button
                    className="primary-action"
                    disabled={busy}
                    title="Save this trigger source"
                    type="submit"
                  >
                    {saving ? "Saving…" : "Save source"}
                  </button>
                </div>
              </form>
            )}

            {api !== undefined && (
              <div className="resident-api">
                <h4>HTTP API</h4>
                {snapshot.apiAddress === null ? (
                  <p className="resident-helper" role="status">
                    Not listening yet. The listener is bound by the next
                    supervisor tick.
                  </p>
                ) : (
                  <ApiAddress address={snapshot.apiAddress} />
                )}
                <p className="resident-helper">
                  The API listens on 127.0.0.1 only in this version; nothing is
                  reachable from the local network.
                </p>
              </div>
            )}
          </section>

          <form
            className="resident-panel-form"
            id={settingsFormId}
            onSubmit={(event) => {
              event.preventDefault();
              void saveSettings();
            }}
          >
            <section
              aria-labelledby={`${headingId}-prompt-section`}
              className="resident-section resident-prompt-section"
            >
              <h3 id={`${headingId}-prompt-section`}>Resident prompt</h3>
              <label
                className="resident-field"
                htmlFor={`${headingId}-resident-prompt`}
              >
                <span>Prompt</span>
                <textarea
                  id={`${headingId}-resident-prompt`}
                  aria-describedby={
                    settingsErrors.prompt === undefined
                      ? `${headingId}-resident-prompt-help`
                      : `${headingId}-resident-prompt-help ${headingId}-resident-prompt-error`
                  }
                  aria-invalid={settingsErrors.prompt !== undefined}
                  className="resident-prompt"
                  disabled={restarted}
                  placeholder="What every trigger asks for unless the source overrides it."
                  rows={8}
                  title="The prompt every trigger uses unless a source overrides it; placeholders are filled in when the trigger fires"
                  value={settings.prompt}
                  onChange={(event) => editSettings({ prompt: event.target.value })}
                />
                {fieldError("resident-prompt", settingsErrors.prompt)}
              </label>
              <p className="resident-helper" id={`${headingId}-resident-prompt-help`}>
                Every timer, folder watch, HTTP request and Run now uses this
                prompt unless that source carries its own override. Placeholders:{" "}
                {"{source}"} is the Resident title, {"{time}"} the trigger's
                local time and {"{paths}"} the changed paths of a folder watch.
                Drag the lower edge to resize the field.
              </p>
            </section>

            <section
              aria-labelledby={`${headingId}-limits`}
              className="resident-section"
            >
              <h3 id={`${headingId}-limits`}>Daily limit and retries</h3>
              <label className="resident-field" htmlFor={`${headingId}-title`}>
                <span>Title</span>
                <input
                  id={`${headingId}-title`}
                  aria-describedby={described("title", settingsErrors.title)}
                  aria-invalid={settingsErrors.title !== undefined}
                  disabled={restarted}
                  title="The name this Resident shows in the navigation and its header"
                  value={settings.title}
                  onChange={(event) => editSettings({ title: event.target.value })}
                />
                {fieldError("title", settingsErrors.title)}
              </label>
              <div className="resident-field-row">
                <label className="resident-field" htmlFor={`${headingId}-budget`}>
                  <span>Daily budget (USD)</span>
                  <input
                    id={`${headingId}-budget`}
                    aria-describedby={described(
                      "budget",
                      settingsErrors.dailyBudgetUsd,
                    )}
                    aria-invalid={settingsErrors.dailyBudgetUsd !== undefined}
                    disabled={restarted}
                    inputMode="decimal"
                    placeholder="No ceiling"
                    title="Optional ceiling for one local day; leave it empty for no ceiling"
                    value={settings.dailyBudgetUsd}
                    onChange={(event) =>
                      editSettings({ dailyBudgetUsd: event.target.value })
                    }
                  />
                  {fieldError("budget", settingsErrors.dailyBudgetUsd)}
                </label>
                <label className="resident-field" htmlFor={`${headingId}-retry`}>
                  <span>Retry limit</span>
                  <input
                    id={`${headingId}-retry`}
                    aria-describedby={described(
                      "retry",
                      settingsErrors.providerRetryLimit,
                    )}
                    aria-invalid={settingsErrors.providerRetryLimit !== undefined}
                    disabled={restarted}
                    inputMode="numeric"
                    title="Consecutive provider failures before the Resident pauses, from 1 to 50"
                    value={settings.providerRetryLimit}
                    onChange={(event) =>
                      editSettings({ providerRetryLimit: event.target.value })
                    }
                  />
                  {fieldError("retry", settingsErrors.providerRetryLimit)}
                </label>
              </div>
              <p className="resident-helper">
                An empty budget means no ceiling. The retry limit applies to
                consecutive provider failures.
              </p>
            </section>
          </form>
        </div>

        <aside className="resident-panel-side">
          <section
            aria-labelledby={`${headingId}-health`}
            className="resident-section"
          >
            <h3 id={`${headingId}-health`}>Health</h3>
            <dl className="resident-health">
              <div>
                <dt>State</dt>
                <dd>
                  <span className="resident-health-value">{badge.label}</span>
                  {resident.state === "paused" && pauseLabel !== null && (
                    <span className="resident-health-note">{pauseLabel}</span>
                  )}
                </dd>
              </div>
              {resident.state === "paused" && resident.pauseDetail !== null && (
                <div>
                  <dt>Detail</dt>
                  <dd className="resident-health-detail">{resident.pauseDetail}</dd>
                </div>
              )}
              <div>
                <dt>Last pass</dt>
                <dd title="The last pass this Resident started and finished">
                  {residentLastPassLabel(resident, now)}
                </dd>
              </div>
              <div>
                <dt>Next run</dt>
                <dd title={cue.title}>{cue.short}</dd>
              </div>
              <div>
                <dt>Provider failures</dt>
                <dd title="Consecutive provider failures before this Resident pauses">
                  {resident.providerFailureStreak}/{resident.providerRetryLimit}
                </dd>
              </div>
              <WatchWindows sources={snapshot.sources} now={now} />
              <div>
                <dt>Today</dt>
                <dd
                  title={
                    snapshot.unpriced
                      ? "At least one model call had no pricing, so today's cost cannot be priced"
                      : "Model and tool cost accrued today"
                  }
                >
                  {snapshot.unpriced
                    ? "— (unpriced)"
                    : formatResidentCost(snapshot.usageToday.totalMicros)}
                </dd>
              </div>
              {progress !== null && (
                <div>
                  <dt>Budget</dt>
                  <dd className="resident-health-budget">
                    <progress
                      aria-label="Daily budget used"
                      aria-valuetext={`${progress.percent}% of ${formatResidentCost(
                        progress.budgetMicros,
                      )}`}
                      max={100}
                      value={progress.percent}
                    />
                    <span>
                      {progress.percent}% ·{" "}
                      {formatResidentCost(progress.spentMicros)} of{" "}
                      {formatResidentCost(progress.budgetMicros)}
                    </span>
                  </dd>
                </div>
              )}
            </dl>
            {snapshot.unpriced && (
              <p className="resident-helper" role="status">
                A model call today had no price, so the daily ceiling cannot
                account for its cost.
              </p>
            )}
          </section>

          <TelegramGroup
            chatId={resident.chatId}
            disabled={restarted || busy}
            supersededReason={restarted ? RESIDENT_SUPERSEDED_REASON : null}
            onUpdate={onUpdateTelegram}
          />

          <section
            aria-labelledby={`${headingId}-danger`}
            className="resident-section resident-danger"
          >
            <h3 id={`${headingId}-danger`}>Danger zone</h3>
            <p className="resident-helper">
              Deleting tombstones the Chat record and stops the timer. It cannot
              be undone.
            </p>
            <button
              className="resident-delete"
              disabled={busy}
              title={
                busy
                  ? "Wait for the Resident command to settle"
                  : "Delete this Resident and tombstone its Chat"
              }
              type="button"
              onClick={() => void removeResident()}
            >
              Delete Resident
            </button>
          </section>
        </aside>
      </div>

      <footer className="resident-panel-footer">
        <p
          className={
            refused ? "resident-panel-status resident-panel-status--error" : "resident-panel-status"
          }
          role={refused ? "alert" : "status"}
        >
          {refused
            ? (refusal ??
              "The core refused this change; your values are unchanged.")
            : restarted
              ? "This run was restarted; settings and sources are read-only"
              : saving
                ? "Saving through the trusted core…"
                : settingsDirty
                  ? "Unsaved settings"
                  : "All settings saved"}
        </p>
        <div className="resident-panel-footer-actions">
          <button
            disabled={busy || restarted || !settingsDirty}
            title={
              restarted
                ? RESIDENT_SUPERSEDED_REASON
                : !settingsDirty
                  ? "No unsaved settings"
                  : "Save the Resident prompt, title, daily ceiling and provider retry limit"
            }
            type="submit"
            form={settingsFormId}
          >
            {saving ? "Saving…" : "Save settings"}
          </button>
        </div>
      </footer>
    </dialog>
  );
}

/** One stored source as a card: summary, switch, Edit and Delete. */
function SourceCard({
  source,
  busy,
  readOnly,
  deleting,
  now,
  onEdit,
  onDelete,
  onToggle,
}: {
  readonly source: ResidentSource;
  readonly busy: boolean;
  /** A superseded Run shows its sources but never edits them. */
  readonly readOnly: boolean;
  readonly deleting: boolean;
  readonly now: number;
  readonly onEdit: () => void;
  readonly onDelete: () => void;
  readonly onToggle: () => void;
}): React.JSX.Element {
  const kind = residentSourceTitle(source.kind);
  const interval = source.kind === "interval" ? intervalConfig(source) : null;
  const watch = source.kind === "watch" ? watchConfig(source) : null;
  const summary =
    interval !== null
      ? normalizedScheduleLabel(interval.schedule)
      : watch !== null
        ? `Watching ${watch.root}`
        : "Loopback listener shared by every API source";
  const detail =
    watch !== null
      ? `${watch.recursive ? "recursive" : "top level only"} · settles after ${watch.settleMs} ms`
      : null;
  const override =
    source.prompt !== null && source.prompt.trim() !== "" ? source.prompt : null;
  return (
    <li
      className={`resident-source-card${source.enabled ? "" : " is-disabled"}`}
    >
      <div className="resident-source-copy">
        <div className="resident-source-title">
          <span className="resident-source-kind">{kind}</span>
          <span className="resident-source-summary">{summary}</span>
          {override !== null && (
            <span
              className="resident-source-override"
              title={`This source runs its own prompt instead of the Resident prompt: ${override}`}
            >
              Override
            </span>
          )}
        </div>
        {detail !== null && (
          <p className="resident-source-detail">{detail}</p>
        )}
        {source.kind === "watch" && source.watchingSinceEpochMs !== null && (
          <p
            className="resident-source-watching"
            title="The running watcher's start; events from before it are never replayed"
          >
            Watching since {formatResidentTime(source.watchingSinceEpochMs, now)}
          </p>
        )}
      </div>
      <div className="resident-source-controls">
        <label
          className="resident-switch"
          title={
            source.enabled
              ? "This source may wake the Resident"
              : "This source is stored but never wakes the Resident"
          }
        >
          <input
            aria-label={`${source.enabled ? "Disable" : "Enable"} ${kind}`}
            checked={source.enabled}
            disabled={busy || readOnly}
            title={
              readOnly
                ? RESIDENT_SUPERSEDED_REASON
                : source.enabled
                  ? "Stop this source from waking the Resident"
                  : "Let this source wake the Resident"
            }
            type="checkbox"
            onChange={onToggle}
          />
          <span>{source.enabled ? "Enabled" : "Disabled"}</span>
        </label>
        <div className="resident-source-actions">
          <button
            disabled={busy || readOnly}
            title={
              readOnly
                ? RESIDENT_SUPERSEDED_REASON
                : `Edit this ${kind.toLowerCase()}`
            }
            type="button"
            onClick={onEdit}
          >
            Edit
          </button>
          <button
            className="resident-source-delete"
            disabled={busy || readOnly || deleting}
            title={
              readOnly
                ? RESIDENT_SUPERSEDED_REASON
                : "Delete this trigger source; a running pass continues"
            }
            type="button"
            onClick={onDelete}
          >
            {deleting ? "Deleting…" : "Delete"}
          </button>
        </div>
      </div>
    </li>
  );
}

/** The countdown line for every armed watcher in the Health group. */
function WatchWindows({
  sources,
  now,
}: {
  readonly sources: readonly ResidentSource[];
  readonly now: number;
}): React.JSX.Element | null {
  const watching = sources.filter(
    (source) => source.kind === "watch" && source.watchingSinceEpochMs !== null,
  );
  if (watching.length === 0) return null;
  return (
    <div>
      <dt>Watching since</dt>
      <dd title="Events from before the watcher started are never replayed">
        {watching
          .map((source) => {
            const started = source.watchingSinceEpochMs ?? now;
            return `${watchConfig(source)?.root ?? "folder"} at ${formatResidentTime(
              started,
              now,
            )} (${formatResidentDuration((now - started) / 1_000)})`;
          })
          .join(" · ")}
      </dd>
    </div>
  );
}

/** The bound API address with the one copy action the panel offers. */
function ApiAddress({ address }: { readonly address: string }): React.JSX.Element {
  const { copied, copy } = useCopyFeedback(address);
  return (
    <p className="resident-api-address">
      <code title="The bound loopback address">{address}</code>
      <button type="button" title="Copy the API address" onClick={copy}>
        {copied ? "Copied" : "Copy"}
      </button>
    </p>
  );
}

/**
 * The Resident's own Telegram bot.
 *
 * It is separate from the system notification bot in Settings: this one is
 * bidirectional, so its token, pairing and enable flag belong to this Resident
 * alone. The group stores a token through the shared credential path, verifies
 * it with `getMe`, and writes the binding with `resident_telegram_update`.
 * Pairing polls the bot status every two seconds while its code is shown.
 */
function TelegramGroup({
  chatId,
  disabled,
  supersededReason,
  onUpdate,
}: {
  readonly chatId: string;
  /** A superseded Run or a pending command makes the group read-only. */
  readonly disabled: boolean;
  readonly supersededReason: string | null;
  readonly onUpdate: (telegram: ResidentTelegramPayload) => Promise<boolean>;
}): React.JSX.Element {
  const headingId = useId();
  const [port] = useState(() => createSettingsV2CorePort());
  const [enabled, setEnabled] = useState(false);
  const [enabledTouched, setEnabledTouched] = useState(false);
  const [applying, setApplying] = useState(false);
  const [applied, setApplied] = useState(false);
  const [applyError, setApplyError] = useState<string | null>(null);
  const bot = useTelegramBot({
    botKey: `resident:${chatId}`,
    initialCredentialRef: null,
    initialBotUsername: null,
    storeToken: (token) =>
      storeTelegramBotToken(port, `Resident bot ${chatId}`, token),
    // A freshly verified bot is not stored on the Resident until Apply.
    onVerified: () => setApplied(false),
    watchStatus: true,
  });

  // The Resident snapshot does not carry the stored enable flag, so the
  // paired state is the best read-only signal: a paired bot is delivering.
  useEffect(() => {
    if (enabledTouched) return;
    setEnabled(bot.status?.paired ?? false);
  }, [bot.status, enabledTouched]);

  const username = bot.botUsername ?? bot.status?.botUsername ?? null;
  const pairedChat =
    bot.status?.paired === true ? (bot.status.chatId ?? "Telegram") : null;
  const configured = username !== null || bot.credentialRef !== null;
  const pairingReady =
    configured && enabled && (applied || bot.status?.paired === true);
  const applyReady = !enabled || configured;
  const readOnlyReason = supersededReason;

  const apply = async () => {
    if (disabled || applying) return;
    setApplying(true);
    setApplyError(null);
    const accepted = await onUpdate({
      enabled,
      // Omitting a field keeps the core's stored value, so an already-
      // configured bot is enabled without asking for its token again.
      ...(bot.credentialRef === null ? {} : { credentialRef: bot.credentialRef }),
      ...(bot.botUsername === null ? {} : { botUsername: bot.botUsername }),
    });
    setApplying(false);
    if (!accepted) {
      setApplyError(
        "The core refused the Telegram change; nothing was stored.",
      );
      return;
    }
    setApplied(true);
    await bot.refreshStatus();
  };

  return (
    <section
      aria-labelledby={`${headingId}-telegram`}
      className="resident-section"
    >
      <h3 id={`${headingId}-telegram`}>Telegram</h3>
      <p className="resident-helper">
        This Resident&apos;s own bot carries its timer passes and settled
        answers both ways. The notification bot in Settings never reads replies.
        Each bot token can be read by one program only, so use a bot that is not
        used anywhere else.
      </p>

      <label className="resident-switch">
        <input
          aria-label="Resident Telegram enabled"
          checked={enabled}
          disabled={disabled}
          title={
            readOnlyReason ??
            "Deliver this Resident's passes and settled answers to its Telegram chat"
          }
          type="checkbox"
          onChange={(event) => {
            setEnabledTouched(true);
            setEnabled(event.target.checked);
            setApplied(false);
            setApplyError(null);
          }}
        />
        <span>{enabled ? "Enabled for this Resident" : "Disabled for this Resident"}</span>
      </label>
      <p className="resident-helper">
        A paired chat turns this on. The Resident snapshot carries no stored
        enable flag, so the switch starts from whether a chat is paired; Apply
        writes the value shown.
      </p>

      <label className="resident-field" htmlFor={`${headingId}-telegram-token`}>
        <span>Bot token</span>
        <input
          autoComplete="off"
          disabled={disabled}
          id={`${headingId}-telegram-token`}
          placeholder={
            bot.credentialRef === null
              ? "123456789:AAH…"
              : "Stored — enter a new token to replace it"
          }
          spellCheck={false}
          title="The token @BotFather sent you for this Resident's bot; it is written to the credential vault and never shown again"
          type="password"
          value={bot.token}
          onChange={(event) => bot.setToken(event.target.value)}
        />
      </label>
      <p className="resident-helper">
        Write-only: the token goes to the operating-system credential vault, and
        the Resident stores only its reference.
      </p>

      <div className="resident-editor-actions">
        <button
          disabled={disabled || bot.busy !== null || bot.token.trim() === ""}
          title={
            disabled
              ? (readOnlyReason ?? "Wait for the Resident command to settle")
              : bot.token.trim() === ""
                ? "Paste the token from @BotFather first"
                : "Store this token in the operating-system credential vault"
          }
          type="button"
          onClick={() => void bot.saveToken()}
        >
          {bot.busy === "save" ? "Saving…" : "Save token"}
        </button>
        <button
          disabled={disabled || bot.busy !== null || bot.credentialRef === null}
          title={
            disabled
              ? (readOnlyReason ?? "Wait for the Resident command to settle")
              : bot.credentialRef === null
                ? "Save the bot token first"
                : "Ask Telegram which bot this token belongs to"
          }
          type="button"
          onClick={() => void bot.verify()}
        >
          {bot.busy === "verify" ? "Verifying…" : "Verify"}
        </button>
      </div>

      <p className="resident-helper" role="status">
        {bot.credentialRef === null ? (
          username === null ? (
            <>
              <strong>Not configured.</strong> Create a bot with @BotFather for
              this Resident, then save and verify its token.
            </>
          ) : (
            <>
              <strong>Configured earlier as @{username}.</strong> Verify a token
              only to replace that bot.
            </>
          )
        ) : bot.botUsername === null ? (
          <>
            <strong>Token stored, not verified.</strong> Press Verify to confirm
            the bot before applying it.
          </>
        ) : (
          <>
            <strong>@{bot.botUsername}</strong> is the verified bot for this
            Resident.
          </>
        )}
      </p>

      <div className="resident-editor-actions">
        <button
          className="primary-action"
          disabled={disabled || applying || !applyReady}
          title={
            disabled
              ? (readOnlyReason ?? "Wait for the Resident command to settle")
              : !applyReady
                ? "Save and verify the bot token before enabling Telegram"
                : "Store this enabled flag and the verified bot on the Resident"
          }
          type="button"
          onClick={() => void apply()}
        >
          {applying ? "Applying…" : "Apply Telegram settings"}
        </button>
        <button
          disabled={
            disabled ||
            bot.busy !== null ||
            !pairingReady ||
            bot.pairing !== null
          }
          title={
            disabled
              ? (readOnlyReason ?? "Wait for the Resident command to settle")
              : !configured
                ? "Save and verify the bot token first"
                : !enabled
                  ? "Turn the switch on and apply it before pairing"
                  : !pairingReady
                    ? "Apply the enabled Telegram settings before pairing"
                    : "Show a six-digit code to send to this bot from Telegram"
          }
          type="button"
          onClick={() => void bot.startPairing()}
        >
          {bot.busy === "pair" ? "Opening…" : "Connect Telegram"}
        </button>
      </div>

      {bot.pairing !== null && (
        <div className="resident-helper" role="status">
          <p>
            <strong>Code {bot.pairing.code}</strong>
          </p>
          <p>
            Send{" "}
            <code>
              /start {bot.pairing.code}
            </code>{" "}
            to @{username ?? "the bot"}. The code is single-use and expires at{" "}
            {new Date(bot.pairing.expiresAtEpochMs).toLocaleTimeString()}. This
            panel checks every two seconds.
          </p>
          <button
            title="Stop waiting for the Telegram message; a new code can be requested"
            type="button"
            onClick={bot.cancelPairing}
          >
            Stop waiting
          </button>
        </div>
      )}

      <p className="resident-helper" role="status">
        {bot.status === null ? (
          <>Checking Telegram…</>
        ) : pairedChat !== null ? (
          <>
            <strong>Paired</strong> with chat {pairedChat}. Passes and replies go
            there.
          </>
        ) : (
          <>
            <strong>Not paired yet.</strong> Connect Telegram and send the code
            from the chat this Resident should answer.
          </>
        )}
      </p>
      {bot.status?.lastError != null && (
        <p className="resident-field-error" role="alert">
          Last Telegram error: {bot.status.lastError}
        </p>
      )}
      {applyError !== null && (
        <p className="resident-field-error" role="alert">
          {applyError}
        </p>
      )}
      {bot.error !== null && (
        <p className="resident-field-error" role="alert">
          {bot.error}
        </p>
      )}
      {bot.notice !== null && (
        <p className="resident-helper" role="status">
          {bot.notice}
        </p>
      )}
    </section>
  );
}

function sourceConfigRecord(
  source: ResidentSource,
): Readonly<Record<string, unknown>> {
  return typeof source.config === "object" && source.config !== null
    ? (source.config as Readonly<Record<string, unknown>>)
    : {};
}
