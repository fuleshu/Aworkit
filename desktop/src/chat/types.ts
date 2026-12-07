import type { ImageAttachment } from "./images";
import type { NewResidentPayload, ChatMode, ResidentChatSummary } from "./resident";
/** Aworkit-owned, immutable models consumed by the desktop Chat features. */
export type RunPhase =
  | "draft"
  | "running"
  | "waiting_input"
  | "paused"
  | "awaiting_approval"
  | "awaiting_answer"
  | "cancelling"
  | "cancelled"
  | "completed"
  | "failed";

export interface ChatProjection {
  readonly approvalMode?: import("./approvals").ApprovalMode;
  readonly chatId: string;
  readonly runId: string;
  /**
   * `chat` for an ordinary Chat, `resident` for a Resident Run. The core
   * defaults it to `chat` for older projections.
   */
  readonly mode?: ChatMode;
  readonly title: string;
  readonly scope: string;
  readonly workflowId: string | null;
  readonly workflowName: string | null;
  readonly branch: string | null;
  readonly projectId: string | null;
  readonly phase: RunPhase;
  readonly lockedWorkflow: boolean;
  readonly recoveryPending: boolean;
  readonly queuedInputs: readonly string[];
  readonly expectedVersion: number;
  readonly disabledReason?: string;
  /**
   * The workflow and project a New Chat inherits when it chooses nothing itself.
   * An unstarted Chat's composer opens on these, so the visible selection is the
   * one the host would resolve for the Run.
   */
  readonly rememberedWorkflowId?: string | null;
  readonly rememberedProjectId?: string | null;
}

export interface ChatProjectChoice {
  readonly projectId: string;
  readonly name: string;
  readonly workspaceKind:
    | "local_directory"
    | "git_worktree"
    | "container_mount";
}

/** Immutable sidebar summary projected from the native Chat history index. */
export interface ChatHistoryEntry {
  readonly busy?: boolean;
  readonly chatId: string;
  readonly runId: string;
  /** `chat` or `resident`; older projections omit it and mean `chat`. */
  readonly mode?: ChatMode;
  /** Present only for a Resident row; carries its compact state summary. */
  readonly resident?: ResidentChatSummary;
  readonly title: string;
  readonly projectId: string | null;
  readonly projectName: string | null;
  readonly phase: RunPhase;
  readonly pinned: boolean;
  readonly parentChatId: string | null;
  readonly createdAt: string;
  readonly updatedAt: string;
}

export type TimelineKind =
  | "message"
  | "thinking"
  | "plan"
  | "step"
  | "model"
  | "tool"
  | "mcp"
  | "plugin"
  | "subagent"
  | "external_agent"
  | "artifact"
  | "approval"
  | "question"
  | "route"
  | "todo"
  | "goal"
  | "error"
  | "verification"
  | "repair"
  /** A compact Resident pass or system marker, never message content. */
  | "resident"
  | "unknown";

export type TimelineActor = "model" | "subagent";

export interface TimelineItem {
  readonly attachments?: readonly ImageAttachment[];
  readonly id: string;
  /** First canonical sequence represented by this item. */
  readonly sequence?: number;
  readonly spanId?: string;
  readonly parentSpanId?: string;
  readonly depth?: number;
  readonly kind: TimelineKind;
  readonly actor?: TimelineActor;
  readonly title: string;
  readonly body?: string;
  readonly reasoningCategory?: "summary" | "progress" | "source_provided";
  readonly createdAt: string;
  readonly status?: string;
  readonly action?: "approve" | "reject" | "answer" | "retry" | "fork" | "continue";
  readonly raw?: unknown;
  readonly metadata?: unknown;
  readonly input?: unknown;
  readonly output?: unknown;
}

/** Exact durable envelope used for live delivery, reconnect, and replay. */
export interface CoreEventEnvelope {
  readonly schemaVersion: number;
  readonly streamId: string;
  readonly branchId: string;
  readonly sequence: number;
  readonly eventId: string;
  readonly kind: string;
  readonly spanId?: string;
  readonly causationEventId?: string;
  readonly payload: unknown;
}

export interface EvidenceRecord {
  readonly id: string;
  readonly category:
    | "provenance"
    | "usage"
    | "routing"
    | "approval"
    | "artifact"
    | "retry"
    | "opacity"
    | "retention"
    | "debug"
    | "unknown";
  readonly label: string;
  readonly value: unknown;
  readonly state:
    | "available"
    | "redacted"
    | "expired"
    | "unsupported"
    | "opaque";
}

export type ChatIntent = { readonly targetId?: string } & (
  | { readonly type: "compact_context"; readonly commandId: string; readonly targetId: string; readonly nodeId: string; readonly baseSequence: number }
  | { readonly type: "edit_context"; readonly commandId: string; readonly targetId: string;
      readonly nodeId: string; readonly baseSequence: number; readonly document: import("./contextProjection").ContextDocument }
  | { readonly type: "approval_mode"; readonly commandId: string; readonly targetId: string; readonly mode: import("./approvals").ApprovalMode }
  | { readonly type: "set_goal"; readonly commandId: string; readonly targetId: string; readonly goal: string | null }
  | {
      readonly type: "start";
      readonly commandId: string;
      readonly workflowId: string;
      readonly projectId: string | null;
      readonly input: string;
      readonly attachments: readonly ImageAttachment[];
    }
  | {
      readonly type: "enqueue";
      readonly commandId: string;
      readonly input: string;
      readonly attachments?: readonly ImageAttachment[];
    }
  | {
      readonly type:
        | "new_chat"
        | "pause"
        | "resume"
        | "abandon_recovery"
        | "cancel"
        | "retry"
        | "continue";
      readonly commandId: string;
      readonly targetId?: string;
    }
  | {
      readonly type: "select_chat" | "delete_chat" | "fork";
      readonly commandId: string;
      readonly targetId: string;
    }
  | {
      readonly type: "set_chat_pinned";
      readonly commandId: string;
      readonly targetId: string;
      readonly pinned: boolean;
    }
  | {
      /** Creates one Resident: the Chat stream, its row and its initial sources. */
      readonly type: "new_resident";
      readonly commandId: string;
      readonly resident: NewResidentPayload;
    }
  | {
      /** Dispatch control. `stop_all` addresses no single Resident. */
      readonly type:
        | "resident_pause"
        | "resident_resume"
        | "resident_stop_pass"
        | "resident_stop_all";
      readonly commandId: string;
      readonly targetId?: string;
    }
  | {
      /**
       * Creates a fresh Run from this one and supersedes the old Run. It carries
       * no payload: the core copies the configuration and selects the new Chat.
       */
      readonly type: "resident_restart";
      readonly commandId: string;
      readonly targetId: string;
    }
  | {
      /** Admits one manual pass; the core renders the prompt when none is given. */
      readonly type: "resident_run_now";
      readonly commandId: string;
      readonly targetId: string;
      readonly prompt?: string;
    }
  | {
      /** Drops pending prompts; a running pass is never touched. */
      readonly type: "resident_clear_queue";
      readonly commandId: string;
      readonly targetId: string;
      readonly origin?: import("./resident").ResidentQueueOrigin;
    }
  | {
      /** Inserts or replaces one trigger source of the targeted Resident. */
      readonly type: "resident_source_upsert";
      readonly commandId: string;
      readonly targetId: string;
      readonly source: import("./resident").ResidentSourceInput;
    }
  | {
      /** Removes one trigger source the targeted Resident owns. */
      readonly type: "resident_source_delete";
      readonly commandId: string;
      readonly targetId: string;
      readonly sourceId: string;
    }
  | {
      /** Title, daily ceiling and provider retry limit of one Resident. */
      readonly type: "resident_settings_update";
      readonly commandId: string;
      readonly targetId: string;
      readonly settings: import("./resident").ResidentSettingsPayload;
    }
  | {
      /** One Resident's own Telegram bot: enabled flag and any verified token. */
      readonly type: "resident_telegram_update";
      readonly commandId: string;
      readonly targetId: string;
      readonly telegram: import("./resident").ResidentTelegramPayload;
    }
  | {
      /**
       * One answer to a model question. It is not an approval decision: the
       * core validates it against the durable question before it is delivered.
       */
      readonly type: "question";
      readonly commandId: string;
      readonly targetId: string;
      readonly questionId: string;
      readonly optionId?: string;
      readonly freeText?: string;
      readonly path?: string;
      readonly cancelled?: boolean;
    }
  | {
      readonly type: "approval";
      readonly commandId: string;
      /** Exact durable approval decision, not a Chat navigation target. */
      readonly decisionId: string;
      readonly approved: boolean;
      readonly choice?: import("./approvals").ApprovalChoice;
      readonly filesystem?: import("./approvals").FilesystemSelection;
      readonly reason?: string;
    });
