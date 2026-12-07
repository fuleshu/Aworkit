import { createDurableCommandId } from "../commandId";
import type { ChatIntent } from "./types";

/** Creates typed Chat intents; event ownership stays in useChatRuntime. */
export class ChatWorkspaceController {
  /**
   * Creates the intents whose arguments are only an identity.
   *
   * `new_resident` carries a full creation payload, `resident_clear_queue` an
   * optional origin filter, and the three source/settings actions their own
   * documents; each is built where its values exist rather than through a
   * default-shaped constructor.
   */
  public createIntent(
    type: Exclude<
      ChatIntent["type"],
      | "edit_context"
      | "compact_context"
      | "question"
      | "new_resident"
      | "resident_run_now"
      | "resident_clear_queue"
      | "resident_source_upsert"
      | "resident_source_delete"
      | "resident_settings_update"
      | "resident_telegram_update"
    >,
    targetId?: string,
  ): ChatIntent {
    const commandId = createDurableCommandId("chat");
    if (type === "start")
      return {
        type,
        commandId,
        workflowId: "",
        projectId: null,
        input: "",
        attachments: [],
      };
    if (type === "enqueue") return { type, commandId, input: "" };
    if (type === "approval")
      return { type, commandId, decisionId: targetId ?? "", approved: false };
    if (type === "approval_mode")
      return { type, commandId, targetId: targetId ?? "", mode: "ask_for_approval" };
    if (type === "set_goal")
      return { type, commandId, targetId: targetId ?? "", goal: null };
    if (type === "resident_restart")
      return { type, commandId, targetId: targetId ?? "" };
    if (type === "select_chat" || type === "delete_chat" || type === "fork")
      return { type, commandId, targetId: targetId ?? "" };
    if (type === "set_chat_pinned")
      return { type, commandId, targetId: targetId ?? "", pinned: false };
    return { type, commandId, targetId };
  }
}
