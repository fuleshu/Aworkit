// @vitest-environment jsdom
import { cleanup, fireEvent, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { render } from "../test/renderWithNotifications";
import { ChatWorkspaceScreen } from "./ChatWorkspaceScreen";
import type { ChatCorePort, RuntimeEvent, RuntimeSnapshot } from "./corePort";
import type { ChatIntent } from "./types";
import type {
  WorkflowLibraryEntry,
  WorkflowLibraryPort,
  WorkflowLibrarySnapshot,
} from "../workbench/corePort";
import { chatProjection, chatSnapshot, testPort } from "../test/fixtures/chat";
import { residentSnapshot } from "../test/fixtures/resident";

beforeAll(() => {
  HTMLDialogElement.prototype.showModal = function showModal() {
    this.setAttribute("open", "");
  };
});

afterEach(cleanup);

const residentChat = chatProjection({
  chatId: "chat.resident",
  runId: "run.resident",
  mode: "resident",
  title: "Nightly audit",
  // A Resident between passes is parked at a wait node; its operational pause
  // is the resident row, not the Chat phase.
  phase: "waiting_input",
  // Before its first pass the Resident composer still offers Send; after the
  // context freezes the same control is labelled Queue and is gated the same.
  lockedWorkflow: false,
  workflowId: "workflow.audit",
  workflowName: "Audit the inbox",
});

function library(): WorkflowLibraryPort {
  const entries: WorkflowLibraryEntry[] = [
    {
      id: "workflow.audit",
      name: "Audit the inbox",
      version: 1,
      editable: true,
      default: true,
    },
  ];
  return {
    async snapshot(): Promise<WorkflowLibrarySnapshot> {
      return { version: 1, defaultWorkflowId: "workflow.audit", entries };
    },
    async create() {
      throw new Error("not used");
    },
    async saveAs() {
      throw new Error("not used");
    },
    async duplicate() {
      throw new Error("not used");
    },
    async rename() {
      throw new Error("not used");
    },
    async remove() {
      throw new Error("not used");
    },
    async setDefault() {
      throw new Error("not used");
    },
  };
}

function workspacePort(options: {
  readonly resident: () => ReturnType<typeof residentSnapshot>;
  readonly commands?: ChatIntent[];
  /** Extra canonical events the loaded window carries, e.g. a restart fact. */
  readonly events?: readonly RuntimeEvent[];
  readonly onSnapshot?: (afterSequence: number, chatId?: string) => void;
}): ChatCorePort {
  return testPort({
    async snapshot(afterSequence, chatId): Promise<RuntimeSnapshot> {
      options.onSnapshot?.(afterSequence, chatId);
      return chatSnapshot({
        chat: residentChat,
        throughSequence: options.events?.at(-1)?.sequence ?? 0,
        ...(options.events === undefined ? {} : { events: options.events }),
      });
    },
    async command(intent) {
      options.commands?.push(intent);
      return {
        commandId: intent.commandId,
        accepted: true,
        currentVersion: 1,
        reason: null,
      };
    },
    async residentSnapshot() {
      return options.resident();
    },
  });
}

async function typeMessage(text: string): Promise<void> {
  fireEvent.change(await screen.findByRole("textbox", { name: "Chat input" }), {
    target: { value: text },
  });
}

describe("Resident composer gate", () => {
  it("disables Send with a visible reason for a budget pause", async () => {
    render(
      <ChatWorkspaceScreen
        active
        corePort={workspacePort({
          resident: () =>
            residentSnapshot({
              state: "paused",
              pauseReason: "budget",
              pauseDetail: "Daily budget exhausted",
            }),
        })}
        libraryPort={library()}
        pollIntervalMs={60_000}
      />,
    );

    await typeMessage("Run now");
    const send = screen.getByRole("button", { name: "Send" });
    expect(send).toBeDisabled();
    expect(
      await screen.findByText(/Paused \(budget\): Daily budget exhausted/u),
    ).toBeVisible();
    expect(send).toHaveAttribute(
      "title",
      expect.stringContaining("Resume the Resident explicitly"),
    );
  });

  it("disables Send for a completed Resident", async () => {
    render(
      <ChatWorkspaceScreen
        active
        corePort={workspacePort({
          resident: () => residentSnapshot({ state: "completed" }),
        })}
        libraryPort={library()}
        pollIntervalMs={60_000}
      />,
    );

    await typeMessage("Again");
    expect(screen.getByRole("button", { name: "Send" })).toBeDisabled();
    expect(
      await screen.findByText(/This Resident is complete/u),
    ).toBeVisible();
  });

  it("disables Send for a restarted run and names the new Run", async () => {
    render(
      <ChatWorkspaceScreen
        active
        corePort={workspacePort({
          resident: () => residentSnapshot({ state: "superseded" }),
        })}
        libraryPort={library()}
        pollIntervalMs={60_000}
      />,
    );

    await typeMessage("Again");
    const send = screen.getByRole("button", { name: "Send" });
    expect(send).toBeDisabled();
    expect(
      await screen.findByText(
        "This run was restarted; continue in the new Run.",
      ),
    ).toBeVisible();
  });

  it("keeps Send available for a pause the user asked for", async () => {
    const commands: ChatIntent[] = [];
    render(
      <ChatWorkspaceScreen
        active
        corePort={workspacePort({
          resident: () =>
            residentSnapshot({ state: "paused", pauseReason: "user" }),
          commands,
        })}
        libraryPort={library()}
        pollIntervalMs={60_000}
      />,
    );

    await typeMessage("Carry on");
    const send = screen.getByRole("button", { name: "Send" });
    await waitFor(() => expect(send).toBeEnabled());
    fireEvent.click(send);
    // A Resume is never sent from here: the message is the ordinary first input
    // and the core is the one that lifts a user pause on the way to running it.
    await waitFor(() =>
      expect(
        commands.find(
          (intent) => intent.type === "start" && intent.input === "Carry on",
        ),
      ).toBeDefined(),
    );
    expect(commands.some((intent) => intent.type === "resident_resume")).toBe(
      false,
    );
  });
});

describe("Resident notification", () => {
  it("notifies once when the Resident stops itself, not on every poll", async () => {
    const notify = vi.fn();
    let reads = 0;
    const port = workspacePort({
      resident: () => {
        reads += 1;
        return reads <= 1
          ? residentSnapshot({ state: "running" })
          : residentSnapshot({
              state: "paused",
              pauseReason: "provider_failure",
              pauseDetail: "The provider failed 10 consecutive passes",
            });
      },
    });

    render(
      <ChatWorkspaceScreen
        active
        corePort={port}
        libraryPort={library()}
        notify={notify}
        pollIntervalMs={20}
      />,
    );

    await waitFor(() => expect(notify).toHaveBeenCalledTimes(1));
    expect(notify).toHaveBeenCalledWith(
      "Resident paused",
      "Nightly audit — The provider failed 10 consecutive passes",
    );
    await new Promise((resolve) => setTimeout(resolve, 80));
    expect(reads).toBeGreaterThan(2);
    expect(notify).toHaveBeenCalledTimes(1);
  });
});

describe("Resident panel wiring", () => {
  it("opens from the header and dispatches a source through the gateway", async () => {
    const commands: ChatIntent[] = [];
    render(
      <ChatWorkspaceScreen
        active
        corePort={workspacePort({
          resident: () => residentSnapshot(),
          commands,
        })}
        libraryPort={library()}
        pollIntervalMs={60_000}
      />,
    );

    fireEvent.click(
      await screen.findByRole("button", { name: "Resident panel" }),
    );
    const panel = within(await screen.findByRole("dialog"));
    expect(
      panel.getByRole("heading", { name: "Nightly audit" }),
    ).toBeVisible();

    fireEvent.click(panel.getByRole("button", { name: "Add source" }));
    fireEvent.click(panel.getByRole("button", { name: "Add Timer" }));
    fireEvent.click(panel.getByRole("button", { name: "Save source" }));

    await waitFor(() =>
      expect(commands.find((intent) => intent.type === "resident_source_upsert"))
        .toMatchObject({
          targetId: "chat.resident",
          source: {
            kind: "interval",
            enabled: true,
            config: {
              schedule: { kind: "every", value: 15, unit: "minutes" },
              jitterSeconds: 0,
            },
          },
        }),
    );
  });

  it("dispatches resident_run_now from the header and re-reads the snapshot", async () => {
    const commands: ChatIntent[] = [];
    let reads = 0;
    render(
      <ChatWorkspaceScreen
        active
        corePort={workspacePort({
          resident: () => {
            reads += 1;
            return residentSnapshot();
          },
          commands,
        })}
        libraryPort={library()}
        pollIntervalMs={60_000}
      />,
    );

    const start = await screen.findByRole("button", { name: "Start now" });
    const readsBefore = reads;
    fireEvent.click(start);

    await waitFor(() =>
      expect(commands.find((intent) => intent.type === "resident_run_now"))
        .toMatchObject({ targetId: "chat.resident" }),
    );
    // The typed intent carries no prompt; the core renders the template or its
    // deterministic default. A committed run-now is re-read, not assumed.
    expect(
      commands.find((intent) => intent.type === "resident_run_now"),
    ).not.toHaveProperty("prompt");
    await waitFor(() => expect(reads).toBeGreaterThan(readsBefore));
    expect(await screen.findByText("Queued for the next tick")).toBeVisible();
  });
});

describe("Resident restart", () => {
  it("confirms once and dispatches a payload-less resident_restart", async () => {
    const commands: ChatIntent[] = [];
    const snapshots: (string | undefined)[] = [];
    const confirm = vi.fn(async () => false);
    render(
      <ChatWorkspaceScreen
        active
        confirm={confirm}
        corePort={workspacePort({
          resident: () => residentSnapshot(),
          commands,
          onSnapshot: (_afterSequence, chatId) => snapshots.push(chatId),
        })}
        libraryPort={library()}
        pollIntervalMs={60_000}
      />,
    );

    fireEvent.click(await screen.findByRole("button", { name: "Restart" }));
    await waitFor(() =>
      expect(confirm).toHaveBeenCalledWith(
        "Restart Resident?",
        expect.stringContaining("restarted history"),
      ),
    );
    expect(
      commands.some((intent) => intent.type === "resident_restart"),
    ).toBe(false);

    confirm.mockResolvedValue(true);
    snapshots.length = 0;
    fireEvent.click(screen.getByRole("button", { name: "Restart" }));

    await waitFor(() =>
      expect(
        commands.find((intent) => intent.type === "resident_restart"),
      ).toMatchObject({ targetId: "chat.resident" }),
    );
    // The intent is target-only: the core copies the configuration itself.
    expect(
      Object.keys(
        commands.find((intent) => intent.type === "resident_restart") ?? {},
      ).sort(),
    ).toEqual(["commandId", "targetId", "type"]);
    // Restart replaces the selected stream, so the workspace re-reads the host's
    // selection (no chatId pinned) instead of keeping the superseded Chat.
    await waitFor(() => expect(snapshots).toContain(undefined));
  });

  it("follows the recorded successor when it opens the current Run", async () => {
    const commands: ChatIntent[] = [];
    const restarted: RuntimeEvent = {
      schemaVersion: 1,
      streamId: "chat.resident",
      branchId: "main",
      sequence: 1,
      eventId: "event.resident.restarted",
      kind: "chat.resident-restarted",
      payload: {
        residentId: "chat.resident",
        newChatId: "chat.resident.next",
        at: 1_700_000_000_000,
      },
    };
    render(
      <ChatWorkspaceScreen
        active
        corePort={workspacePort({
          resident: () => residentSnapshot({ state: "superseded" }),
          commands,
          events: [restarted],
        })}
        libraryPort={library()}
        pollIntervalMs={60_000}
      />,
    );

    fireEvent.click(
      await screen.findByRole("button", { name: "Open the current Run" }),
    );
    await waitFor(() =>
      expect(commands.find((intent) => intent.type === "select_chat"))
        .toMatchObject({ targetId: "chat.resident.next" }),
    );
  });

  it("offers no successor link when the restart fact is not loaded", async () => {
    render(
      <ChatWorkspaceScreen
        active
        corePort={workspacePort({
          resident: () => residentSnapshot({ state: "superseded" }),
        })}
        libraryPort={library()}
        pollIntervalMs={60_000}
      />,
    );

    expect(
      await screen.findByRole("button", { name: "Restart" }),
    ).toBeDisabled();
    expect(
      screen.queryByRole("button", { name: "Open the current Run" }),
    ).toBeNull();
  });
});
