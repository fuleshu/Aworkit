import { describe, expect, it } from "vitest";
import {
  canSubmit,
  controlsFor,
  emptyComposer,
  submitIntent,
  updateComposer,
} from "./composer";
import {
  escapedText,
  toConversationCard,
  visibleTimeline,
} from "./conversation";
import {
  chatIntentPayload,
  chatIntentTargetId,
  normalizeRuntimeSnapshot,
  PreviewChatCorePort,
} from "./corePort";
import type { ChatIntent, ChatProjection } from "./types";
import { bundledDefaultWorkflowId } from "../workbench/bundledWorkflows";

const draftChat: ChatProjection = {
  chatId: "chat-1",
  runId: "run-1",
  title: "Chat",
  scope: "Project",
  workflowId: null,
  workflowName: null,
  branch: "main",
  projectId: "project.test",
  phase: "draft",
  lockedWorkflow: false,
  recoveryPending: false,
  queuedInputs: [],
  expectedVersion: 0,
};

describe("Milestone 08 Chat and Run details experience", () => {
  it("creates first-send and queued-input intents while retaining drafts until a receipt", () => {
    const draft = updateComposer(emptyComposer, {
      draft: "hello",
      attachments: [],
      projectId: "project.atlas",
    });
    expect(submitIntent(draft, draftChat, "chat.1")).toEqual({
      type: "start",
      commandId: "chat.1",
      workflowId: bundledDefaultWorkflowId,
      projectId: "project.atlas",
      input: "hello",
      attachments: [],
    });
    expect(
      submitIntent(
        draft,
        { ...draftChat, lockedWorkflow: true, phase: "waiting_input" },
        "chat.2",
      ),
    ).toEqual({ type: "enqueue", commandId: "chat.2", input: "hello" });
    expect(draft.draft).toBe("hello");
  });

  it("projects projectId into start IPC only and never into a follow-up", () => {
    expect(
      chatIntentPayload({
        type: "start",
        commandId: "chat.project",
        workflowId: "workflow.simple-chat",
        projectId: "project.atlas",
        input: "hello",
        attachments: [],
      }),
    ).toEqual({
      workflowId: "workflow.simple-chat",
      projectId: "project.atlas",
      input: "hello",
      attachments: [],
    });
    expect(
      chatIntentPayload({
        type: "enqueue",
        commandId: "chat.follow-up",
        input: "again",
      }),
    ).toEqual({ input: "again" });
  });

  it("projects Run now as an optional prompt and nothing else", () => {
    expect(
      chatIntentPayload({
        type: "resident_run_now",
        commandId: "chat.run-now",
        targetId: "chat.resident",
      }),
    ).toEqual({});
    expect(
      chatIntentPayload({
        type: "resident_run_now",
        commandId: "chat.run-now",
        targetId: "chat.resident",
        prompt: "  Sweep the inbox  ",
      }),
    ).toEqual({ prompt: "  Sweep the inbox  " });
    // A blank prompt is "no prompt supplied"; the core renders its default.
    expect(
      chatIntentPayload({
        type: "resident_run_now",
        commandId: "chat.run-now",
        targetId: "chat.resident",
        prompt: "   ",
      }),
    ).toEqual({});
  });

  it("projects Restart as an empty payload addressed to one Resident", () => {
    const intent: ChatIntent = {
      type: "resident_restart",
      commandId: "chat.restart",
      targetId: "chat.resident",
    };
    // The core copies the configuration itself; the UI sends only the target.
    expect(chatIntentPayload(intent)).toEqual({});
    expect(chatIntentTargetId(intent)).toBe("chat.resident");
  });

  it("projects an approval decision into the native payload", () => {    expect(
      chatIntentPayload({
        type: "approval",
        commandId: "chat.approval",
        decisionId: "invoke.pending-tool",
        approved: false,
      }),
    ).toEqual({
      decisionId: "invoke.pending-tool",
      approved: false,
    });
    expect(
      chatIntentTargetId({
        type: "approval",
        commandId: "chat.approval",
        decisionId: "invoke.pending-tool",
        approved: false,
      }),
    ).toBeNull();
  });

  it("projects a question answer into the native payload the core validates", () => {
    // The core validates the delivered answer against the durable question and
    // reads it out of this payload only: an empty payload is refused with
    // "command payload requires non-empty questionId" and the suspended Run
    // never resumes, so every part of the answer must cross the IPC boundary.
    expect(
      chatIntentPayload({
        type: "question",
        commandId: "chat.answer",
        targetId: "chat.1",
        questionId: "invoke.question",
        optionId: "leave_in_place",
      }),
    ).toEqual({ questionId: "invoke.question", optionId: "leave_in_place" });
    expect(
      chatIntentPayload({
        type: "question",
        commandId: "chat.answer",
        targetId: "chat.1",
        questionId: "invoke.question",
        optionId: "leave_in_place",
        freeText: "and leave the rest alone",
      }),
    ).toEqual({
      questionId: "invoke.question",
      optionId: "leave_in_place",
      freeText: "and leave the rest alone",
    });
    // A browse answer is the chosen path, and a skip is the cancelled flag.
    expect(
      chatIntentPayload({
        type: "question",
        commandId: "chat.browse",
        targetId: "chat.1",
        questionId: "invoke.browse",
        path: "C:\\reports\\q3.csv",
      }),
    ).toEqual({ questionId: "invoke.browse", path: "C:\\reports\\q3.csv" });
    expect(
      chatIntentPayload({
        type: "question",
        commandId: "chat.skip",
        targetId: "chat.1",
        questionId: "invoke.browse",
        cancelled: true,
      }),
    ).toEqual({ questionId: "invoke.browse", cancelled: true });
    expect(
      chatIntentTargetId({
        type: "question",
        commandId: "chat.answer",
        targetId: "chat.1",
        questionId: "invoke.question",
        optionId: "leave_in_place",
      }),
    ).toBe("chat.1");
  });

  it("blocks IME composition and exposes projection-derived terminal controls", () => {
    expect(
      canSubmit(
        { ...emptyComposer, draft: "你好", imeComposing: true },
        draftChat,
      ),
    ).toContain("IME");
    expect(
      canSubmit(
        { ...emptyComposer, draft: "later" },
        { ...draftChat, phase: "completed" },
      ),
    ).toContain("terminal");
    expect(
      canSubmit(
        { ...emptyComposer, draft: "later" },
        { ...draftChat, disabledReason: "Configure an Exact model tier." },
      ),
    ).toBe("Configure an Exact model tier.");
    // Workflow readiness is not a canSubmit concern: Send stays enabled and the
    // composer shows a readiness notice, while the core remains the authority
    // that refuses a start with the same rule and remedy.
    expect(
      canSubmit(
        { ...emptyComposer, draft: "read it", projectId: null },
        { ...draftChat, projectId: null },
      ),
    ).toBeNull();
    expect(
      canSubmit(
        { ...emptyComposer, draft: "later" },
        { ...draftChat, recoveryPending: true, phase: "paused" },
      ),
    ).toBe("Continue or stop the interrupted reply to send a new message.");
    expect(controlsFor({ ...draftChat, phase: "running" })).toEqual([
      "cancel",
    ]);
    // A turn that has not settled after a cancellation request stays stoppable.
    expect(controlsFor({ ...draftChat, phase: "cancelling" })).toEqual([
      "cancel",
    ]);
    expect(controlsFor({ ...draftChat, phase: "waiting_input" })).toEqual([]);
    expect(controlsFor({ ...draftChat, phase: "completed" })).toEqual([]);
  });

  it("leaves React to escape rich text, labels reasoning honestly, and keeps unknown records inspectable", () => {
    const card = toConversationCard({
      id: "unknown",
      kind: "unknown",
      title: "<script>",
      body: "<b>raw</b>",
      reasoningCategory: "source_provided",
      createdAt: "now",
      raw: { future: true },
    });
    expect(card.content).toBe("<b>raw</b>");
    expect(card.reasoningLabel).toBe("Provider-supplied reasoning");
    expect(card.inspectable).toBe(true);
    const items = ["one", "two", "three"].map((id) => ({
      id,
      kind: "message" as const,
      title: id,
      createdAt: "now",
    }));
    expect(visibleTimeline(items, 1, 1).map((item) => item.id)).toEqual([
      "two",
    ]);
    expect(escapedText("<>&")).toBe("&lt;&gt;&amp;");
    for (const kind of [
      "plan",
      "step",
      "model",
      "tool",
      "mcp",
      "plugin",
      "subagent",
      "external_agent",
      "artifact",
      "approval",
      "route",
      "error",
      "verification",
      "repair",
    ] as const)
      expect(
        toConversationCard({
          id: kind,
          kind,
          title: kind,
          createdAt: "now",
        }).label,
      ).not.toBe("Unknown activity");
  });

  it("deduplicates exact native-port retries and rejects changed command content", async () => {
    const port = new PreviewChatCorePort();
    const intent = { type: "pause", commandId: "chat.pause.1" } as const;
    const first = await port.command(intent, 0);
    await expect(port.command(intent, 0)).resolves.toEqual(first);
    await expect(
      port.command({ type: "resume", commandId: intent.commandId }, 0),
    ).rejects.toThrow("reused with different content");
  });

  it("rejects malformed runtime snapshots and keeps future evidence values explicit", () => {
    expect(() =>
      normalizeRuntimeSnapshot({ version: 1, throughSequence: 1 }),
    ).toThrow();
    const normalized = normalizeRuntimeSnapshot({
      version: 1,
      throughSequence: 1,
      reducerVersion: "chat.semantic.reducer.v1",
      stateHash: `sha256:${"0".repeat(64)}`,
      subagents: [{childId:"child.external",kind:"external",status:"completed",running:false,depth:1,nodeId:"agent.1",parentInvocationId:"invocation.1",task:"Reply CODEX_NATIVE_OK",finalText:"CODEX_NATIVE_OK",modelTurns:1,toolCalls:0,inputTokens:10,outputTokens:3,headRevision:1,createdAt:"now",updatedAt:"now"}],
      chat: {
        ...draftChat,
        workflowName: null,
        phase: "waiting_input",
      },
      projects: [],
      evidence: [
        {
          id: "future-evidence",
          category: "future-category",
          label: "Future evidence",
          state: "future-state",
          value: { mustNotInfer: true },
        },
      ],
      events: [
        {
          schemaVersion: 1,
          streamId: "chat.test",
          branchId: "main",
          sequence: 1,
          eventId: "event.chat.1",
          kind: "future.event",
          payload: { retained: true },
        },
      ],
    });
    expect(normalized.events[0]).toMatchObject({
      kind: "future.event",
      payload: { retained: true },
    });
    expect(normalized.subagents?.[0]).toMatchObject({kind:"external",status:"completed",finalText:"CODEX_NATIVE_OK"});
    expect(normalized.evidence[0]).toMatchObject({
      category: "unknown",
      state: "opaque",
    });
    expect(normalized.chat.phase).toBe("waiting_input");
  });
});
