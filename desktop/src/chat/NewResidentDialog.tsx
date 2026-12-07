import { useEffect, useId, useRef, useState } from "react";
import type { ChatProjectChoice } from "./types";
import {
  emptyResidentDraft,
  validateResidentDraft,
  type NewResidentPayload,
  type ResidentDraft,
  type ResidentDraftField,
} from "./resident";
import "./resident.css";

export interface ResidentWorkflowOption {
  readonly id: string;
  readonly name: string;
}

interface NewResidentDialogProps {
  readonly workflows: readonly ResidentWorkflowOption[];
  readonly projects: readonly ChatProjectChoice[];
  readonly defaultWorkflowId?: string | null;
  /** Dispatches `new_resident`. It rejects only when creation was refused. */
  readonly create: (payload: NewResidentPayload) => Promise<void>;
  readonly onCreated: () => void;
  readonly onCancel: () => void;
}

/**
 * The Residents group's creation dialog.
 *
 * It collects exactly the payload `new_resident` accepts, and validates it with
 * the same rules before dispatching: a refused field is named here instead of
 * surfacing as one opaque core error after a round trip. Interval is the only
 * source kind this iteration offers; watch and HTTP controls do not exist yet.
 */
export function NewResidentDialog({
  workflows,
  projects,
  defaultWorkflowId = null,
  create,
  onCreated,
  onCancel,
}: NewResidentDialogProps): React.JSX.Element {
  const dialog = useRef<HTMLDialogElement>(null);
  const headingId = useId();
  const [draft, setDraft] = useState<ResidentDraft>(() => ({
    ...emptyResidentDraft,
    workflowId: defaultWorkflowId ?? workflows[0]?.id ?? "",
  }));
  const [errors, setErrors] = useState<
    Partial<Record<ResidentDraftField, string>>
  >({});
  const [saving, setSaving] = useState(false);
  const [failure, setFailure] = useState<string | null>(null);

  useEffect(() => {
    const previous =
      document.activeElement instanceof HTMLElement
        ? document.activeElement
        : null;
    dialog.current?.showModal();
    return () => {
      if (previous?.isConnected) previous.focus({ preventScroll: true });
    };
  }, []);

  const edit = (patch: Partial<ResidentDraft>) => {
    setDraft((current) => ({ ...current, ...patch }));
  };

  const submit = async () => {
    if (saving) return;
    const validation = validateResidentDraft(draft);
    setErrors(validation.errors);
    if (validation.payload === null) return;
    setSaving(true);
    setFailure(null);
    try {
      await create(validation.payload);
      // Success unmounts this dialog; nothing after it may set state.
      onCreated();
    } catch (error) {
      setFailure(error instanceof Error ? error.message : String(error));
      setSaving(false);
    }
  };

  const field = (
    name: ResidentDraftField,
    message: string | undefined,
    control: React.ReactNode,
  ) => (
    <div className="resident-field">
      {control}
      {message !== undefined && (
        <p className="resident-field-error" id={`${headingId}-${name}-error`} role="alert">
          {message}
        </p>
      )}
    </div>
  );

  return (
    <dialog
      ref={dialog}
      className="workbench-dialog resident-dialog"
      aria-labelledby={headingId}
      onCancel={(event) => {
        event.preventDefault();
        if (!saving) onCancel();
      }}
    >
      <form
        onSubmit={(event) => {
          event.preventDefault();
          void submit();
        }}
      >
        <header className="resident-dialog-heading">
          <p className="eyebrow">RESIDENT</p>
          <h2 id={headingId}>New Resident</h2>
        </header>
        {field(
          "title",
          errors.title,
          <label htmlFor={`${headingId}-title`}>
            Title
            <input
              id={`${headingId}-title`}
              aria-invalid={errors.title !== undefined}
              aria-describedby={
                errors.title === undefined ? undefined : `${headingId}-title-error`
              }
              autoFocus
              title="A name for this Resident in the navigation and its header"
              value={draft.title}
              onChange={(event) => edit({ title: event.target.value })}
            />
          </label>,
        )}
        {field(
          "workflowId",
          errors.workflowId,
          <label htmlFor={`${headingId}-workflow`}>
            Workflow
            <select
              id={`${headingId}-workflow`}
              aria-invalid={errors.workflowId !== undefined}
              title="The workflow each pass runs; it is frozen on the first pass"
              value={draft.workflowId}
              onChange={(event) => edit({ workflowId: event.target.value })}
            >
              {workflows.length === 0 && (
                <option value="">No workflows available</option>
              )}
              {workflows.map((workflow) => (
                <option key={workflow.id} value={workflow.id}>
                  {workflow.name}
                </option>
              ))}
            </select>
          </label>,
        )}
        <label htmlFor={`${headingId}-project`}>
          Project
          <select
            id={`${headingId}-project`}
            title="The saved project every pass works in; No project leaves it unscoped"
            value={draft.projectId ?? ""}
            onChange={(event) =>
              edit({
                projectId: event.target.value === "" ? null : event.target.value,
              })
            }
          >
            <option value="">No project</option>
            {projects.map((project) => (
              <option key={project.projectId} value={project.projectId}>
                {project.name}
              </option>
            ))}
          </select>
        </label>
        {/* The Resident prompt comes before any source, because every trigger
            uses it unless a source carries its own override. */}
        {field(
          "residentPrompt",
          errors.residentPrompt,
          <label htmlFor={`${headingId}-resident-prompt`}>
            Resident prompt
            <textarea
              id={`${headingId}-resident-prompt`}
              aria-describedby={`${headingId}-resident-prompt-help`}
              aria-invalid={errors.residentPrompt !== undefined}
              placeholder="What every trigger asks for unless the source overrides it."
              rows={4}
              title="The prompt every trigger uses unless a source overrides it; {source}, {time} and {paths} are filled in when the trigger fires"
              value={draft.residentPrompt}
              onChange={(event) => edit({ residentPrompt: event.target.value })}
            />
          </label>,
        )}
        <p className="resident-helper" id={`${headingId}-resident-prompt-help`}>
          Optional. {"{source}"}, {"{time}"} and {"{paths}"} are filled in when
          the trigger fires.
        </p>
        <div className="resident-dialog-pair">
          {field(
            "dailyBudgetUsd",
            errors.dailyBudgetUsd,
            <label htmlFor={`${headingId}-budget`}>
              Daily budget (USD)
              <input
                id={`${headingId}-budget`}
                aria-invalid={errors.dailyBudgetUsd !== undefined}
                inputMode="decimal"
                placeholder="No ceiling"
                title="Optional ceiling for one local day; leave it empty for no ceiling"
                value={draft.dailyBudgetUsd}
                onChange={(event) => edit({ dailyBudgetUsd: event.target.value })}
              />
            </label>,
          )}
          {field(
            "providerRetryLimit",
            errors.providerRetryLimit,
            <label htmlFor={`${headingId}-retry`}>
              Provider retry limit
              <input
                id={`${headingId}-retry`}
                aria-invalid={errors.providerRetryLimit !== undefined}
                inputMode="numeric"
                title="Consecutive provider failures before the Resident pauses"
                value={draft.providerRetryLimit}
                onChange={(event) =>
                  edit({ providerRetryLimit: event.target.value })
                }
              />
            </label>,
          )}
        </div>
        <label className="resident-toggle" htmlFor={`${headingId}-interval-on`}>
          <input
            id={`${headingId}-interval-on`}
            checked={draft.intervalEnabled}
            title="Wake this Resident on a fixed-rate timer"
            type="checkbox"
            onChange={(event) => edit({ intervalEnabled: event.target.checked })}
          />
          Wake on a timer
        </label>
        {draft.intervalEnabled && (
          <>
            {field(
              "intervalSeconds",
              errors.intervalSeconds,
              <label htmlFor={`${headingId}-interval`}>
                Interval (seconds)
                <input
                  id={`${headingId}-interval`}
                  aria-invalid={errors.intervalSeconds !== undefined}
                  inputMode="numeric"
                  title="Fixed rate from the last boundary, from 30 seconds to 7 days"
                  value={draft.intervalSeconds}
                  onChange={(event) =>
                    edit({ intervalSeconds: event.target.value })
                  }
                />
              </label>,
            )}
            <label htmlFor={`${headingId}-prompt`}>
              Prompt override
              <textarea
                id={`${headingId}-prompt`}
                rows={2}
                placeholder="Empty uses the Resident prompt."
                title="Optional override for this timer only; empty uses the Resident prompt"
                value={draft.sourcePrompt}
                onChange={(event) => edit({ sourcePrompt: event.target.value })}
              />
            </label>
          </>
        )}
        {failure !== null && (
          <p className="resident-field-error" role="alert">
            {failure}
          </p>
        )}
        <div className="resident-dialog-actions">
          <button
            disabled={saving}
            title="Discard this Resident without creating it"
            type="button"
            onClick={onCancel}
          >
            Cancel
          </button>
          <button
            className="primary-action"
            disabled={saving}
            title="Create the Resident and its trigger sources"
            type="submit"
          >
            {saving ? "Creating…" : "Create Resident"}
          </button>
        </div>
      </form>
    </dialog>
  );
}
