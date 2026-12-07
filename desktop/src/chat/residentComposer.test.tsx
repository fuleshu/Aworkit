// @vitest-environment jsdom
import { cleanup, fireEvent, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { render } from "../test/renderWithNotifications";
import { ChatComposer } from "./ChatComposer";
import { ChatWorkspaceScreen } from "./ChatWorkspaceScreen";
import type { ChatCorePort, RuntimeSnapshot } from "./corePort";
import type { ChatIntent } from "./types";
import type {
  WorkflowLibraryEntry,
  WorkflowLibraryPort,
  WorkflowLibrarySnapshot,
} from "../workbench/corePort";
import { chatProjection, chatSnapshot, testPort } from "../test/fixtures/chat";
import { residentSnapshot } from "../test/fixtures/resident";

afterEach(cleanup);

/** A Resident that has not run its first pass yet: nothing is frozen. */
const residentChat = chatProjection({
  chatId: "chat.resident",
  runId: "run.resident",
  mode: "resident",
  title: "Nightly audit",
  phase: "draft",
  lockedWorkflow: false,
  workflowId: null,
  workflowName: null,
});

const boundWorkflow = { id: "workflow.audit", name: "Audit the inbox" };

function workflowSelect(): HTMLElement | null {
  return screen.queryByRole("combobox", {
    name: "Workflow for the first Chat input",
  });
}

function projectSelect(): HTMLElement | null {
  return screen.queryByRole("combobox", {
    name: "Project for the first Chat input",
  });
}

describe("Resident composer binding", () => {
  it("shows the stored workflow as a locked value and offers no selector", async () => {
    const intents: ChatIntent[] = [];
    render(
      <ChatComposer
        chat={residentChat}
        projects={[]}
        workflows={[boundWorkflow]}
        defaultWorkflowId={boundWorkflow.id}
        residentBinding={{ workflowId: boundWorkflow.id, projectId: null }}
        nextCommandId={() => "command.resident.first"}
        pending={false}
        stale={false}
        onSubmit={async (intent) => {
          intents.push(intent);
          return true;
        }}
      />,
    );

    expect(workflowSelect()).toBeNull();
    expect(projectSelect()).toBeNull();
    expect(screen.getByLabelText("Resident workflow").textContent).toBe(
      boundWorkflow.name,
    );
    expect(screen.getByLabelText("Resident project").textContent).toBe(
      "No project",
    );
    // A Resident's first message is still the start that freezes the stored
    // values, never an enqueue into a context that does not exist.
    fireEvent.change(screen.getByRole("textbox", { name: "Chat input" }), {
      target: { value: "Audit now" },
    });
    const send = screen.getByRole("button", { name: "Send" });
    await waitFor(() => expect(send).toBeEnabled());
    fireEvent.click(send);
    await waitFor(() => expect(intents).toHaveLength(1));
    expect(intents[0]).toMatchObject({
      type: "start",
      workflowId: boundWorkflow.id,
      projectId: null,
    });
  });

  it("waits for the row instead of falling back to a Chat selector", async () => {
    render(
      <ChatComposer
        chat={residentChat}
        projects={[]}
        workflows={[boundWorkflow]}
        defaultWorkflowId={boundWorkflow.id}
        residentBinding={{ workflowId: null, projectId: null }}
        nextCommandId={() => "command.resident.waiting"}
        pending={false}
        stale={false}
        onSubmit={async () => true}
      />,
    );

    expect(workflowSelect()).toBeNull();
    expect(projectSelect()).toBeNull();
    fireEvent.change(screen.getByRole("textbox", { name: "Chat input" }), {
      target: { value: "Audit now" },
    });
    expect(screen.getByRole("button", { name: "Send" })).toBeDisabled();
    expect(
      await screen.findByText("Loading the Resident's stored workflow…"),
    ).toBeTruthy();
  });

  it("reads the binding from the Resident row in the Chat Workspace", async () => {
    const intents: ChatIntent[] = [];
    const port: ChatCorePort = testPort({
      async snapshot(): Promise<RuntimeSnapshot> {
        return chatSnapshot({ chat: residentChat, throughSequence: 0 });
      },
      async command(intent) {
        intents.push(intent);
        return {
          commandId: intent.commandId,
          accepted: true,
          currentVersion: 1,
          reason: null,
        };
      },
      async residentSnapshot(chatId: string) {
        return residentSnapshot({ chatId });
      },
    });
    const entries: WorkflowLibraryEntry[] = [
      {
        id: boundWorkflow.id,
        name: boundWorkflow.name,
        version: 1,
        editable: true,
        default: true,
      },
    ];
    const library: WorkflowLibraryPort = {
      async snapshot(): Promise<WorkflowLibrarySnapshot> {
        return { version: 1, defaultWorkflowId: boundWorkflow.id, entries };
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

    render(
      <ChatWorkspaceScreen
        corePort={port}
        pollIntervalMs={60_000}
        libraryPort={library}
        active
      />,
    );

    expect(
      await screen.findByText(boundWorkflow.name, {
        selector: '[aria-label="Resident workflow"]',
      }),
    ).toBeTruthy();
    expect(workflowSelect()).toBeNull();
    expect(projectSelect()).toBeNull();

    fireEvent.change(await screen.findByRole("textbox", { name: "Chat input" }), {
      target: { value: "Audit now" },
    });
    const send = screen.getByRole("button", { name: "Send" });
    await waitFor(() => expect(send).toBeEnabled());
    fireEvent.click(send);
    await waitFor(() => expect(intents).toHaveLength(1));
    expect(intents[0]).toMatchObject({
      type: "start",
      targetId: "chat.resident",
      workflowId: boundWorkflow.id,
    });
  });
});
