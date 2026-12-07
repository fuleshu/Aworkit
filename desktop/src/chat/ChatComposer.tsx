import { useEffect, useState } from "react";
import { useComposerDraft, type ComposerDrafts } from "./composerDrafts";
import { ImageAttachmentMenu, ImageAttachments } from "./ImageAttachments";
import { useChatImages } from "./useChatImages";
import { pasteIntent } from "./pasteImages";
import {
  nativeClipboardImageAvailable,
  readNativeClipboardImage,
} from "./clipboardImage";
import { dragCarriesFiles, droppedImageFiles } from "./dropImages";
import { useDroppedImages } from "./useDroppedImages";
import { CreateProjectDialog } from "./CreateProjectDialog";
import type { ProjectDraft } from "./createProject";
import {
  canSubmit,
  emptyComposer,
  emptyDraftReason,
  submitIntent,
  updateComposer,
  type ComposerState,
} from "./composer";
import type { ChatProjectChoice, ChatProjection, CoreEventEnvelope } from "./types";
import {
  bundledDefaultWorkflowId,
  bundledWorkflowTemplates,
} from "../workbench/bundledWorkflows";

export interface WorkflowOption {
  readonly id: string;
  readonly name: string;
}

/**
 * The Project dropdown entry that opens the create-project dialog. A space is
 * not allowed in a StableId, so this can never collide with a saved project id.
 */
const createProjectOptionValue = "new project";

interface ChatComposerProps {
  readonly drafts?: ComposerDrafts;
  readonly committedEvents?: readonly CoreEventEnvelope[];
  readonly contextUsage?: React.ReactNode;
  readonly goalControl?: React.ReactNode;
  readonly todoControl?: React.ReactNode;
  readonly subagentsControl?: React.ReactNode;
  readonly approvalControl?: React.ReactNode;
  readonly status?: React.ReactNode;
  readonly onStop?: () => void;
  readonly stopDisabled?: boolean;
  readonly stopRequested?: boolean;
  readonly chat: ChatProjection;
  readonly projects: readonly ChatProjectChoice[];
  readonly stale: boolean;
  readonly pending: boolean;
  readonly workflows?: readonly WorkflowOption[];
  readonly defaultWorkflowId?: string | null;
  readonly workflowReadinessError?: string | null;
  readonly nextCommandId: () => string;
  readonly onWorkflowChange?: (workflowId: string) => void;
  /**
   * The workflow and project a Resident is bound to before its first pass.
   *
   * Present only for a Resident: its row is the authority, so the composer
   * shows both as locked values and offers neither selector. `null` means the
   * stored value is not read yet; Send stays disabled with that reason instead
   * of falling back to an ordinary selection.
   */
  readonly residentBinding?: {
    readonly workflowId: string | null;
    readonly projectId: string | null;
  };
  /**
   * Why a Resident cannot take this message right now, or null.
   *
   * A completed Resident and every pause the user did not ask for are refused
   * by the core; stating it here disables Send with the same reason and leaves
   * `paused(user)` sendable, because that pause is the one the core lifts.
   */
  readonly residentPauseGate?: string | null;
  /**
   * Saves a project created from the composer's Project dropdown and returns
   * its selectable choice. Without it the dropdown offers no create entry.
   */
  readonly onCreateProject?: (
    draft: ProjectDraft,
  ) => Promise<ChatProjectChoice>;
  /** Opens the operating system's own folder chooser for that dialog. */
  readonly pickFolder?: () => Promise<string | null>;
  readonly onSubmit: (
    intent: ReturnType<typeof submitIntent>,
  ) => Promise<boolean>;
}

/** Local IME-safe composer; only a committed core result is allowed to clear its draft. */
export function ChatComposer({
  drafts,
  committedEvents = [],
  contextUsage,
  goalControl,
  todoControl,
  subagentsControl,
  approvalControl,
  status,
  onStop,
  stopDisabled = false,
  stopRequested = false,
  chat,
  projects,
  stale,
  pending,
  workflows,
  defaultWorkflowId,
  workflowReadinessError = null,
  nextCommandId,
  onWorkflowChange,
  residentBinding,
  residentPauseGate = null,
  onCreateProject,
  pickFolder,
  onSubmit,
}: ChatComposerProps): React.JSX.Element {
  const workflowOptions: readonly WorkflowOption[] =
    workflows ??
    bundledWorkflowTemplates
      .filter(({ seedOnFreshProfile }) => seedOnFreshProfile)
      .map(({ workflowId, name }) => ({ id: workflowId, name }));
  // A locked Chat shows the workflow it froze, not the library entry that
  // currently carries that id: the entry may have been renamed since, and a
  // deleted entry leaves no library name at all. The frozen option comes first
  // so the disabled selector presents the name of that time; the rest of the
  // library stays listed for context.
  const frozenWorkflow: WorkflowOption | null =
    chat.lockedWorkflow && chat.workflowId !== null
      ? { id: chat.workflowId, name: chat.workflowName ?? chat.workflowId }
      : null;
  const visibleWorkflowOptions: readonly WorkflowOption[] = frozenWorkflow
    ? [
        frozenWorkflow,
        ...workflowOptions.filter(({ id }) => id !== frozenWorkflow.id),
      ]
    : chat.lockedWorkflow
      ? [{ id: "", name: chat.workflowName ?? "Unavailable workflow" }]
      : workflowOptions;
  const { state, setState, retryIntent, setRetryIntent, submitting, setSubmitting, confirmSubmission } = useComposerDraft(chat.chatId, {
    ...emptyComposer,
    workflowId: residentBinding !== undefined
      ? (residentBinding.workflowId ?? "")
      : chat.lockedWorkflow
        ? (chat.workflowId ?? "")
        : (chat.rememberedWorkflowId ??
          defaultWorkflowId ??
          (workflows === undefined
            ? bundledDefaultWorkflowId
            : workflowOptions[0]?.id) ??
          ""),
    // The host remembers the last Chat's project; only a project that is still
    // selectable becomes this Chat's opening selection. A Resident has no
    // choice at all: its row supplies the project, including "no project".
    projectId: residentBinding !== undefined
      ? residentBinding.projectId
      : chat.lockedWorkflow ||
        !projects.some(({ projectId }) => projectId === chat.rememberedProjectId)
        ? null
        : (chat.rememberedProjectId ?? null),
  }, drafts);
  // A Resident's first pass is bound to the workflow and project on its row:
  // both are shown as locked values and neither selector is offered. Until the
  // row is read there is nothing truthful to show or submit, so the composer
  // waits instead of falling back to an ordinary New Chat selection.
  const residentBound = residentBinding !== undefined;
  const residentBindingRead = residentBinding?.workflowId != null;
  const boundWorkflowName = residentBinding?.workflowId == null
    ? null
    : (chat.lockedWorkflow ? chat.workflowName : null) ??
      workflowOptions.find(({ id }) => id === residentBinding.workflowId)?.name ??
      residentBinding.workflowId;
  const boundProjectName = residentBinding?.projectId == null
    ? "No project"
    : (projects.find(({ projectId }) => projectId === residentBinding.projectId)?.name
        ?? "A project that is no longer saved");
  // The bound values are the composer's real selection without pretending the
  // Chat is locked: its first message is still a `start` that freezes them,
  // never an `enqueue` into a context that does not exist yet.
  const selectedState: ComposerState =
    residentBinding?.workflowId != null
      ? {
          ...state,
          workflowId: residentBinding.workflowId,
          projectId: residentBinding.projectId,
        }
      : state;
  useEffect(() => {
    if (retryIntent === null) return;
    // The same committed event renders the user message in the transcript.
    // Match its request and Chat, never its text (which may be repeated).
    if (committedEvents.some(event =>
      event.streamId === chat.chatId && event.kind === "message.user"
      && typeof event.payload === "object" && event.payload !== null
      && "requestId" in event.payload && event.payload.requestId === retryIntent.commandId
    )) confirmSubmission(retryIntent.commandId);
  }, [committedEvents, chat.chatId, retryIntent, confirmSubmission]);
  useEffect(() => {
    if (residentBinding === undefined) {
      onWorkflowChange?.(state.workflowId);
    } else if (residentBinding.workflowId !== null) {
      // A Resident reports the workflow its row holds; the library entry that
      // id names now is only a presentation detail.
      onWorkflowChange?.(residentBinding.workflowId);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [residentBinding?.workflowId]);
  const edit = (patch: Parameters<typeof updateComposer>[1]) => {
    setRetryIntent(null);
    setState((current) => updateComposer(current, patch));
  };
  // A library that arrives after this draft was created still supplies the
  // opening selection; an unlocked composer with no workflow cannot send, so the
  // first available default repairs it instead of leaving it unselectable.
  const fallbackWorkflowId = defaultWorkflowId ?? workflowOptions[0]?.id ?? "";
  useEffect(() => {
    if (chat.lockedWorkflow || residentBound || state.workflowId !== "") return;
    if (fallbackWorkflowId === "") return;
    edit({ workflowId: fallbackWorkflowId });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [chat.lockedWorkflow, residentBound, state.workflowId, fallbackWorkflowId]);
  const {
    addFiles,
    addAttachments,
    reportError,
    importing,
    error: imageError,
  } = useChatImages(state.attachments, (attachments) => edit({ attachments }));
  // A native clipboard image read is asynchronous, so the paste handler runs
  // this after claiming the paste; a paste with no image on the OS clipboard is
  // an ordinary no-op.
  const addNativeClipboardImage = async () => {
    const file = await readNativeClipboardImage();
    if (file !== null) await addFiles([file]);
  };
  const [dropping, setDropping] = useState(false);
  // On Linux the drop is imported natively (WebKitGTK denies the page the file
  // data) and announced back; the highlight and the attachments come from there.
  const nativeDropping = useDroppedImages({
    onImages: addAttachments,
    onError: reportError,
  });
  const dropActive = dropping || nativeDropping;
  // The Project dropdown's create entry opens the create-project dialog; a
  // project just created here is listed immediately, before the next snapshot
  // carries it, so the selection can never point at a missing option.
  const [createProjectOpen, setCreateProjectOpen] = useState(false);
  const [createdProjects, setCreatedProjects] = useState<
    readonly ChatProjectChoice[]
  >([]);
  const commandPending = pending || submitting || importing;
  const disabledReason = stale
    ? "Reconnect and resynchronize before sending."
    : importing
      ? "Adding images…"
      : commandPending
        ? "The previous command is awaiting a committed core event."
        : residentBound && !residentBindingRead
          ? "Loading the Resident's stored workflow…"
          : (residentPauseGate ?? canSubmit(selectedState, chat));
  // The empty draft is self-evident; every other reason is shown next to the
  // control instead of hiding in a disabled button's tooltip.
  const visibleDisabledReason =
    disabledReason !== null && disabledReason !== emptyDraftReason
      ? disabledReason
      : null;
  // A workflow whose model is not ready no longer disables Send. It is
  // announced here, and the core still refuses the start with the same rule
  // and remedy, which also reaches the status bar.
  const readinessNotice =
    !chat.lockedWorkflow && workflowReadinessError
      ? workflowReadinessError
      : null;
  const send = async () => {
    if (disabledReason !== null) return;
    setSubmitting(true);
    try {
      const intent =
        retryIntent ?? submitIntent(selectedState, chat, nextCommandId());
      setRetryIntent(intent);
      if (await onSubmit(intent)) {
        confirmSubmission(intent.commandId);
      }
    } catch {
      /* The exact disabled reason remains visible next to the control. */
    } finally {
      setSubmitting(false);
    }
  };
  const selectedProjectId = chat.lockedWorkflow
    ? chat.projectId
    : state.projectId;
  const frozenProjectMissing =
    chat.lockedWorkflow &&
    chat.projectId !== null &&
    !projects.some(({ projectId }) => projectId === chat.projectId);
  const recoveryReason = chat.recoveryPending
    ? "Continue or stop the interrupted reply to send a new message."
    : null;
  return (
    <section
      className={`composer-shell${dropActive ? " composer-dropping" : ""}`}
      aria-label="Chat composer"
      onPaste={(event) => {
        if (chat.recoveryPending || commandPending) return;
        const intent = pasteIntent(event.clipboardData);
        if (intent.kind === "ignore") return;
        // The native clipboard read is the only path left when WebKitGTK hands
        // the webview an empty data transfer; it is unavailable in a browser.
        if (
          intent.kind === "native" &&
          !nativeClipboardImageAvailable()
        ) {
          return;
        }
        // Claim the paste synchronously: WebKit and Chromium neuter the data
        // transfer, and the native read is asynchronous, once this returns.
        event.preventDefault();
        if (intent.kind === "files") {
          if (intent.text !== "") edit({ draft: state.draft + intent.text });
          void addFiles(intent.files);
          return;
        }
        void addNativeClipboardImage();
      }}
      onDragOver={(event) => {
        if (chat.recoveryPending || commandPending) return;
        if (!dragCarriesFiles(event.dataTransfer)) return;
        event.preventDefault();
        event.dataTransfer.dropEffect = "copy";
        if (!dropping) setDropping(true);
      }}
      onDragLeave={(event) => {
        // Moving onto a child of the composer is not leaving it.
        const next = event.relatedTarget;
        if (next instanceof Node && event.currentTarget.contains(next)) return;
        setDropping(false);
      }}
      onDrop={(event) => {
        setDropping(false);
        const files = droppedImageFiles(event.dataTransfer);
        if (files.length === 0) return;
        event.preventDefault();
        if (chat.recoveryPending || commandPending) return;
        void addFiles(files);
      }}
    >
      {dropActive && (
        <div className="composer-drop-hint" aria-hidden="true">
          Drop images to attach
        </div>
      )}
      <div className="composer-meta">
        {residentBound ? (
          <>
            <span className="composer-bound">
              Workflow{" "}
              <strong aria-label="Resident workflow">
                {boundWorkflowName ?? "Reading the Resident…"}
              </strong>
            </span>
            <span className="composer-bound">
              Project <strong aria-label="Resident project">{boundProjectName}</strong>
            </span>
          </>
        ) : (
          <>
            <label>
              Workflow
              <select
                aria-label="Workflow for the first Chat input"
                title="The first submitted input freezes this workflow for the Chat"
                value={state.workflowId}
                disabled={
                  chat.lockedWorkflow ||
                  chat.recoveryPending ||
                  commandPending ||
                  visibleWorkflowOptions.length === 0
                }
                onChange={(event) => {
                  edit({ workflowId: event.target.value });
                  onWorkflowChange?.(event.target.value);
                }}
              >
                {visibleWorkflowOptions.length === 0 && (
                  <option value="">No workflows available</option>
                )}
                {visibleWorkflowOptions.map((workflow) => (
                  <option key={workflow.id} value={workflow.id}>
                    {workflow.name}
                  </option>
                ))}
                {state.workflowId !== "" &&
                  !visibleWorkflowOptions.some(
                    (workflow) => workflow.id === state.workflowId,
                  ) && <option value={state.workflowId}>{state.workflowId}</option>}
              </select>
            </label>
            <label>
              Project
              <select
                aria-label="Project for the first Chat input"
                title="The first submitted input resolves and freezes this saved project workspace; choose No project for an unscoped Chat"
                value={selectedProjectId ?? ""}
                disabled={
                  chat.lockedWorkflow || chat.recoveryPending || commandPending
                }
                onChange={(event) => {
                  if (event.target.value === createProjectOptionValue) {
                    setCreateProjectOpen(true);
                    return;
                  }
                  edit({
                    projectId:
                      event.target.value === "" ? null : event.target.value,
                  });
                }}
              >
                <option value="">No project</option>
                {frozenProjectMissing && chat.projectId !== null && (
                  <option value={chat.projectId}>{chat.scope}</option>
                )}
                {createdProjects
                  .filter(
                    (created) =>
                      !projects.some(
                        (project) => project.projectId === created.projectId,
                      ),
                  )
                  .map((created) => (
                    <option key={created.projectId} value={created.projectId}>
                      {created.name}
                    </option>
                  ))}
                {projects.map((project) => (
                  <option key={project.projectId} value={project.projectId}>
                    {project.name}
                  </option>
                ))}
                {onCreateProject !== undefined && (
                  <option value={createProjectOptionValue}>
                    Create New Project…
                  </option>
                )}
              </select>
            </label>
          </>
        )}
        {(residentBound || chat.lockedWorkflow) && (
          <span
            className="workflow-lock"
            title={
              residentBound
                ? "A Resident always runs the workflow recorded when it was created"
                : "The workflow is immutable after the first input"
            }
          >
            {residentBound ? "▣ Resident workflow" : "▣ Workflow locked"}
          </span>
        )}
        <span className="queue-count">{chat.queuedInputs.length} queued</span>
      </div>
      <ImageAttachments
        images={state.attachments}
        disabled={chat.recoveryPending || commandPending}
        onRemove={(index) =>
          edit({
            attachments: state.attachments.filter(
              (_, candidate) => candidate !== index,
            ),
          })
        }
      />
      {imageError !== null && (
        <p className="chat-image-error" role="alert">
          {imageError}
        </p>
      )}
      <div className="composer-input">
        <div className="composer-text">
          <textarea
            aria-label="Chat input"
            placeholder="Message Aworkit"
            disabled={chat.recoveryPending || commandPending}
            title={
              recoveryReason ??
              "Draft text stays local until the trusted core confirms a committed event"
            }
            value={state.draft}
            onCompositionStart={() => edit({ imeComposing: true })}
            onCompositionEnd={() => edit({ imeComposing: false })}
            onKeyDown={(event) => {
              if (
                event.key === "Enter" &&
                !event.shiftKey &&
                !state.imeComposing
              ) {
                event.preventDefault();
                void send();
              }
            }}
            onChange={(event) => edit({ draft: event.target.value })}
          />
        </div>
        <div className="composer-toolbar">
          <ImageAttachmentMenu
            disabled={chat.recoveryPending || commandPending}
            onFiles={(files) => void addFiles(files)}
            onImages={addAttachments}
            onError={reportError}
          />
          {approvalControl}
          <div className="composer-submit-controls">
            {subagentsControl}
            {todoControl}
            {goalControl}
            {contextUsage}
            <button
              className="primary-action composer-submit"
              aria-label={onStop ? stopRequested ? "Stopping response" : "Stop response" : chat.lockedWorkflow ? "Queue" : "Send"}
              aria-describedby={
                readinessNotice
                  ? "composer-readiness"
                  : visibleDisabledReason
                    ? "composer-reason"
                    : undefined
              }
              disabled={onStop ? stopDisabled : disabledReason !== null}
              title={
                onStop ? stopRequested ? "Stopping the current response" : "Stop the current response" : readinessNotice ?? disabledReason ??
                (chat.lockedWorkflow ? "Queue this input" : "Start this Chat")
              }
              type="button"
              onClick={() => onStop ? onStop() : void send()}
            >
              <svg width="20" height="20" viewBox="0 0 24 24" aria-hidden="true">
                {onStop ? <rect x="6" y="6" width="12" height="12" rx="1" fill="currentColor" />
                  : <path d="M12 20V4m-7 7 7-7 7 7" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" />}
              </svg>
            </button>
          </div>
        </div>
      </div>
      {chat.queuedInputs.length > 0 && (
        <details className="queued-input-preview">
          <summary>{chat.queuedInputs.length} queued input(s)</summary>
          <ol>
            {chat.queuedInputs.map((input, index) => (
              <li key={`${index}-${input}`}>{input}</li>
            ))}
          </ol>
        </details>
      )}
      {(readinessNotice || visibleDisabledReason) && (
        <div className="composer-notices">
          {readinessNotice && (
            <p className="composer-notice composer-notice-warning" id="composer-readiness" role="alert">
              {readinessNotice}
            </p>
          )}
          {visibleDisabledReason && (
            <p className="composer-notice" id="composer-reason" role="status">
              {visibleDisabledReason}
            </p>
          )}
        </div>
      )}
      <div className="composer-footer">
        {status}
        <span>{state.draft.length} characters</span>
      </div>
      {createProjectOpen && onCreateProject !== undefined && (
        <CreateProjectDialog
          pickFolder={pickFolder}
          create={onCreateProject}
          onCreated={(created) => {
            setCreatedProjects((current) => [...current, created]);
            setCreateProjectOpen(false);
            edit({ projectId: created.projectId });
          }}
          onCancel={() => setCreateProjectOpen(false)}
        />
      )}
    </section>
  );
}
