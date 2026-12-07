// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { NewResidentDialog } from "./NewResidentDialog";
import { MAX_RESIDENT_PROMPT_BYTES } from "./resident";

// jsdom has no native modal; the dialog only needs the open state for tests.
beforeAll(() => {
  HTMLDialogElement.prototype.showModal = function showModal() {
    this.setAttribute("open", "");
  };
});

afterEach(cleanup);

const workflows = [{ id: "wf.default", name: "Default workflow" }];

function renderDialog(
  overrides: Partial<React.ComponentProps<typeof NewResidentDialog>> = {},
) {
  const create = vi.fn(async () => {});
  const onCreated = vi.fn();
  const onCancel = vi.fn();
  render(
    <NewResidentDialog
      create={create}
      projects={[]}
      workflows={workflows}
      onCancel={onCancel}
      onCreated={onCreated}
      {...overrides}
    />,
  );
  return { create, onCreated, onCancel };
}

describe("NewResidentDialog", () => {
  it("validates before dispatching and names the missing field", async () => {
    const { create } = renderDialog();

    fireEvent.click(screen.getByRole("button", { name: "Create Resident" }));

    expect(await screen.findByText("A Resident needs a title.")).toBeVisible();
    expect(create).not.toHaveBeenCalled();
  });

  it("dispatches the interval source the user described", async () => {
    const { create, onCreated } = renderDialog();

    fireEvent.change(screen.getByLabelText("Title"), {
      target: { value: "Inbox triage" },
    });
    fireEvent.click(screen.getByLabelText("Wake on a timer"));
    fireEvent.change(screen.getByLabelText("Interval (seconds)"), {
      target: { value: "600" },
    });
    fireEvent.change(screen.getByLabelText("Prompt override"), {
      target: { value: "Triage the inbox" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Create Resident" }));

    await vi.waitFor(() =>
      expect(create).toHaveBeenCalledWith({
        title: "Inbox triage",
        workflowId: "wf.default",
        projectId: null,
        providerRetryLimit: 10,
        sources: [
          {
            kind: "interval",
            config: {
              schedule: { kind: "every", value: 10, unit: "minutes" },
              jitterSeconds: 0,
            },
            prompt: "Triage the inbox",
          },
        ],
      }),
    );
    expect(onCreated).toHaveBeenCalled();
  });

  it("sends the Resident prompt so a new Resident starts with one", async () => {
    const { create } = renderDialog();

    fireEvent.change(screen.getByLabelText("Title"), {
      target: { value: "Inbox triage" },
    });
    fireEvent.change(screen.getByLabelText("Resident prompt"), {
      target: { value: "Triage {source} at {time}." },
    });
    fireEvent.click(screen.getByRole("button", { name: "Create Resident" }));

    await vi.waitFor(() =>
      expect(create).toHaveBeenCalledWith({
        title: "Inbox triage",
        workflowId: "wf.default",
        projectId: null,
        providerRetryLimit: 10,
        prompt: "Triage {source} at {time}.",
        sources: [],
      }),
    );
  });

  it("names an over-8 KiB Resident prompt instead of dispatching", async () => {
    const { create } = renderDialog();

    fireEvent.change(screen.getByLabelText("Title"), {
      target: { value: "Inbox triage" },
    });
    fireEvent.change(screen.getByLabelText("Resident prompt"), {
      target: { value: "a".repeat(MAX_RESIDENT_PROMPT_BYTES + 1) },
    });
    fireEvent.click(screen.getByRole("button", { name: "Create Resident" }));

    expect(
      await screen.findByText("A Resident prompt is at most 8192 bytes (8 KiB)."),
    ).toBeVisible();
    expect(create).not.toHaveBeenCalled();
  });

  it("keeps the entered values when the core refuses creation", async () => {
    const create = vi.fn(async () => {
      throw new Error("workflow has approval node 'Approve'");
    });
    const { onCreated } = renderDialog({ create });

    fireEvent.change(screen.getByLabelText("Title"), {
      target: { value: "Inbox triage" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Create Resident" }));

    expect(await screen.findByText(/approval node/)).toBeVisible();
    expect(screen.getByLabelText("Title")).toHaveValue("Inbox triage");
    expect(onCreated).not.toHaveBeenCalled();
  });

  it("puts a tooltip on every input", () => {
    renderDialog();
    const controls = [
      ...document.querySelectorAll<HTMLElement>(
        ".resident-dialog input, .resident-dialog select, .resident-dialog textarea",
      ),
    ];
    expect(controls.length).toBeGreaterThan(0);
    for (const control of controls)
      expect(control.getAttribute("title")).toBeTruthy();
  });

  it("cancels without creating anything", () => {
    const { create, onCancel } = renderDialog();
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(onCancel).toHaveBeenCalled();
    expect(create).not.toHaveBeenCalled();
  });
});
