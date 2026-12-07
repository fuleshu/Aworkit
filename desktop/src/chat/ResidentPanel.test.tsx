// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { ResidentPanel } from "./ResidentPanel";
import { MAX_RESIDENT_PROMPT_BYTES } from "./resident";
import { residentSnapshot, residentSource } from "../test/fixtures/resident";

// jsdom has no native modal; the panel only needs the open state for tests.
beforeAll(() => {
  HTMLDialogElement.prototype.showModal = function showModal() {
    this.setAttribute("open", "");
  };
});

afterEach(cleanup);

function renderPanel(
  overrides: Partial<React.ComponentProps<typeof ResidentPanel>> = {},
) {
  const handlers = {
    onUpsertSource: vi.fn(async () => true),
    onDeleteSource: vi.fn(async () => true),
    onUpdateSettings: vi.fn(async () => true),
    onUpdateTelegram: vi.fn(async () => true),
    onStartNow: vi.fn(async () => true),
    onRestart: vi.fn(async () => {}),
    onDelete: vi.fn(),
    onClose: vi.fn(),
  };
  const view = render(
    <ResidentPanel
      pending={false}
      refusal={null}
      snapshot={residentSnapshot()}
      {...handlers}
      {...overrides}
    />,
  );
  return { ...handlers, rerender: view.rerender };
}

function dialog(): HTMLElement {
  return screen.getByRole("dialog");
}

async function openEditor(kind: "Timer" | "Folder watch" | "HTTP API"): Promise<void> {
  fireEvent.click(screen.getByRole("button", { name: "Add source" }));
  fireEvent.click(screen.getByRole("button", { name: `Add ${kind}` }));
}

describe("ResidentPanel structure", () => {
  it("renders the wide two-column workspace with sticky chrome", () => {
    renderPanel();
    const body = dialog().querySelector(".resident-panel-body");
    expect(body).not.toBeNull();
    const columns = body?.children ?? [];
    expect(columns).toHaveLength(2);
    expect(columns[0]?.className).toContain("resident-panel-main");
    expect(columns[1]?.className).toContain("resident-panel-side");
    // Sources and limits are the configuration column; health and danger are
    // the status rail.
    expect(
      Array.from(columns[0]?.querySelectorAll("h3") ?? []).map(
        (heading) => heading.textContent,
      ),
    ).toEqual(["Trigger sources", "Resident prompt", "Daily limit and retries"]);
    expect(
      Array.from(columns[1]?.querySelectorAll("h3") ?? []).map(
        (heading) => heading.textContent,
      ),
    ).toEqual(["Health", "Telegram", "Danger zone"]);
    expect(dialog().querySelector(".resident-panel-header")).not.toBeNull();
    expect(dialog().querySelector(".resident-panel-footer")).not.toBeNull();
    expect(screen.getByText("RESIDENT")).toBeVisible();
    expect(screen.getByRole("button", { name: "Start now" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "Close" })).toBeEnabled();
  });

  it("puts the title in the header and keeps it editable in settings", () => {
    renderPanel();
    expect(
      screen.getByRole("heading", { name: "Nightly audit" }),
    ).toBeVisible();
    expect(screen.getByLabelText("Title")).toHaveValue("Nightly audit");
  });

  it("focuses the workspace itself and restores focus to the opener on unmount", () => {
    const opener = document.createElement("button");
    opener.textContent = "Resident panel";
    document.body.append(opener);
    opener.focus();

    const view = render(
      <ResidentPanel
        pending={false}
        refusal={null}
        snapshot={residentSnapshot()}
        onClose={vi.fn()}
        onDelete={vi.fn()}
        onRestart={vi.fn(async () => {})}
        onStartNow={vi.fn(async () => true)}
        onUpsertSource={vi.fn(async () => true)}
        onDeleteSource={vi.fn(async () => true)}
        onUpdateSettings={vi.fn(async () => true)}
        onUpdateTelegram={vi.fn(async () => true)}
      />,
    );
    expect(document.activeElement).toBe(dialog());
    view.unmount();
    expect(document.activeElement).toBe(opener);
    opener.remove();
  });

  it("closes on Escape when nothing is typed", async () => {
    const { onClose } = renderPanel();
    fireEvent(dialog(), new Event("cancel", { cancelable: true }));
    await vi.waitFor(() => expect(onClose).toHaveBeenCalled());
  });

  it("confirms before Escape discards a form with input", async () => {
    const confirm = vi.fn(async () => false);
    const { onClose } = renderPanel({ confirm });
    fireEvent.change(screen.getByLabelText("Title"), {
      target: { value: "Nightly sweep" },
    });
    fireEvent(dialog(), new Event("cancel", { cancelable: true }));

    await vi.waitFor(() => expect(confirm).toHaveBeenCalled());
    expect(confirm).toHaveBeenCalledWith(
      "Discard unsaved changes?",
      expect.stringContaining("discards"),
    );
    expect(onClose).not.toHaveBeenCalled();

    confirm.mockResolvedValue(true);
    fireEvent(dialog(), new Event("cancel", { cancelable: true }));
    await vi.waitFor(() => expect(onClose).toHaveBeenCalled());
  });

  it("keeps Tab inside the dialog", () => {
    renderPanel();
    const focusable = Array.from(
      dialog().querySelectorAll<HTMLElement>(
        'button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled])',
      ),
    );
    const first = focusable[0];
    const last = focusable[focusable.length - 1];
    expect(first).toBeDefined();
    expect(last).toBeDefined();

    last?.focus();
    fireEvent.keyDown(dialog(), { key: "Tab" });
    expect(document.activeElement).toBe(first);

    first?.focus();
    fireEvent.keyDown(dialog(), { key: "Tab", shiftKey: true });
    expect(document.activeElement).toBe(last);
  });
});

describe("ResidentPanel health", () => {
  it("reads state, pause detail, last pass, streak, next run and cost", () => {
    renderPanel({
      snapshot: residentSnapshot({
        state: "paused",
        pauseReason: "provider_failure",
        pauseDetail: "The provider failed 10 consecutive passes",
        providerFailureStreak: 3,
        totalMicros: 500_000,
        budgetMicros: 2_000_000,
      }),
    });

    expect(screen.getAllByText("Provider failure").length).toBeGreaterThan(0);    expect(
      screen.getByText("The provider failed 10 consecutive passes"),
    ).toBeVisible();
    expect(screen.getByText("No pass yet")).toBeVisible();
    expect(screen.getByText("3/10")).toBeVisible();
    // A paused Resident says Paused instead of counting down a timer it will
    // not evaluate.
    expect(screen.getByText("Paused")).toBeVisible();
    expect(screen.getAllByText(/\$0\.50/u).length).toBeGreaterThan(0);
    expect(
      screen.getByRole("progressbar", { name: "Daily budget used" }),
    ).toHaveAttribute("aria-valuetext", "25% of $2.00");
    expect(screen.getByText(/25% · \$0\.50 of \$2\.00/u)).toBeVisible();
    expect(screen.queryByText(/no price/u)).toBeNull();
  });

  it("counts down to the next run while the Resident is idle", () => {
    renderPanel();
    expect(screen.getByText(/^in 1[45] min$/u)).toBeVisible();
  });

  it("states an unpriced day instead of a price the core cannot compute", () => {
    renderPanel({
      snapshot: residentSnapshot({ unpriced: true, totalMicros: 500 }),
    });
    expect(screen.getByText("— (unpriced)")).toBeVisible();
    expect(
      screen.getByText(/the daily ceiling cannot account for its cost/u),
    ).toBeVisible();
    expect(
      screen.queryByRole("progressbar", { name: "Daily budget used" }),
    ).toBeNull();
  });
});

describe("ResidentPanel sources", () => {
  const sources = [
    residentSource({
      sourceId: "source.interval",
      kind: "interval",
      config: { intervalSeconds: 900, jitterSeconds: 5 },
    }),
    residentSource({
      sourceId: "source.daily",
      kind: "interval",
      config: { schedule: { kind: "daily", at: "15:30" } },
    }),
    residentSource({
      sourceId: "source.watch",
      kind: "watch",
      config: {
        root: "/home/timo/inbox",
        recursive: true,
        ignoreGlobs: [],
        settleMs: 1200,
      },
      watchingSinceEpochMs: Date.now() - 60_000,
    }),
    residentSource({
      sourceId: "source.api",
      kind: "api",
      enabled: false,
      config: {},
    }),
  ];

  it("lists every kind with its human schedule and enabled state", () => {
    renderPanel({ snapshot: residentSnapshot({ sources }) });

    expect(screen.getAllByText("Timer")).toHaveLength(2);
    // A legacy 900 s row is shown in the largest unit that divides it.
    expect(screen.getByText("Every 15 minutes")).toBeVisible();
    expect(screen.getByText("Daily at 15:30")).toBeVisible();
    expect(screen.getByText("Folder watch")).toBeVisible();
    expect(screen.getByText("Watching /home/timo/inbox")).toBeVisible();
    expect(
      screen.getByText("recursive · settles after 1200 ms"),
    ).toBeVisible();
    expect(screen.getByText("HTTP API")).toBeVisible();
    expect(screen.getAllByText(/Watching since/u).length).toBeGreaterThan(0);
    expect(screen.getByText("Disabled")).toBeVisible();
    expect(screen.getByLabelText("Enable HTTP API")).toBeVisible();
  });

  it("toggles a source with its stored config and the opposite enabled flag", async () => {
    const { onUpsertSource } = renderPanel({
      snapshot: residentSnapshot({ sources: [sources[0]!] }),
    });
    fireEvent.click(screen.getByLabelText("Disable Timer"));

    await vi.waitFor(() =>
      expect(onUpsertSource).toHaveBeenCalledWith({
        sourceId: "source.interval",
        kind: "interval",
        enabled: false,
        config: { intervalSeconds: 900, jitterSeconds: 5 },
      }),
    );
  });

  it("shows the bound address with a copy action and the loopback note", () => {
    renderPanel({
      snapshot: residentSnapshot({
        sources: [residentSource({ sourceId: "source.api", kind: "api", config: {} })],
        apiAddress: "http://127.0.0.1:8765",
      }),
    });
    expect(screen.getByText("http://127.0.0.1:8765")).toBeVisible();
    expect(screen.getByRole("button", { name: "Copy" })).toBeEnabled();
    expect(screen.getByText(/127\.0\.0\.1 only in this version/u)).toBeVisible();
  });

  it("says the listener is not up yet instead of inventing an address", () => {
    renderPanel({
      snapshot: residentSnapshot({
        sources: [residentSource({ sourceId: "source.api", kind: "api", config: {} })],
        apiAddress: null,
      }),
    });
    expect(screen.getByText(/Not listening yet/u)).toBeVisible();
    expect(screen.queryByRole("button", { name: "Copy" })).toBeNull();
  });

  it("dispatches an every schedule in seconds, minutes, hours or days", async () => {
    const { onUpsertSource } = renderPanel();
    await openEditor("Timer");
    fireEvent.change(screen.getByLabelText("Repeat every"), {
      target: { value: "90" },
    });
    fireEvent.change(screen.getByLabelText("Unit"), {
      target: { value: "minutes" },
    });
    fireEvent.change(screen.getByLabelText("Startup jitter (seconds)"), {
      target: { value: "5" },
    });
    fireEvent.change(screen.getByLabelText("Prompt override"), {
      target: { value: "Audit {source} at {time}" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Save source" }));

    await vi.waitFor(() =>
      expect(onUpsertSource).toHaveBeenCalledWith({
        kind: "interval",
        enabled: true,
        config: {
          schedule: { kind: "every", value: 90, unit: "minutes" },
          jitterSeconds: 5,
        },
        prompt: "Audit {source} at {time}",
      }),
    );
  });

  it("dispatches a daily schedule as a local wall time", async () => {
    const { onUpsertSource } = renderPanel();
    await openEditor("Timer");
    fireEvent.click(screen.getByRole("button", { name: "Daily at" }));
    fireEvent.change(screen.getByLabelText("Run at"), {
      target: { value: "15:30" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Save source" }));

    await vi.waitFor(() =>
      expect(onUpsertSource).toHaveBeenCalledWith({
        kind: "interval",
        enabled: true,
        config: {
          schedule: { kind: "daily", at: "15:30" },
          jitterSeconds: 0,
        },
      }),
    );
  });

  it("dispatches a folder watch with its scope, globs and settle window", async () => {
    const { onUpsertSource } = renderPanel();
    await openEditor("Folder watch");
    fireEvent.change(screen.getByLabelText("Watched folder"), {
      target: { value: "/home/timo/inbox" },
    });
    fireEvent.click(screen.getByLabelText("Include subfolders"));
    fireEvent.change(screen.getByLabelText("Ignore globs"), {
      target: { value: ".git/**\n*.tmp" },
    });
    fireEvent.change(screen.getByLabelText("Settle window (ms)"), {
      target: { value: "1500" },
    });
    fireEvent.click(screen.getByLabelText("Source enabled"));
    fireEvent.click(screen.getByRole("button", { name: "Save source" }));

    await vi.waitFor(() =>
      expect(onUpsertSource).toHaveBeenCalledWith({
        kind: "watch",
        enabled: false,
        config: {
          root: "/home/timo/inbox",
          recursive: false,
          settleMs: 1500,
          ignoreGlobs: [".git/**", "*.tmp"],
        },
      }),
    );
  });

  it("dispatches an API source with an empty config", async () => {
    const { onUpsertSource } = renderPanel();
    await openEditor("HTTP API");
    fireEvent.click(screen.getByRole("button", { name: "Save source" }));

    await vi.waitFor(() =>
      expect(onUpsertSource).toHaveBeenCalledWith({
        kind: "api",
        enabled: true,
        config: {},
      }),
    );
  });

  it("validates the period before dispatching and names the field", async () => {
    const { onUpsertSource } = renderPanel();
    await openEditor("Timer");
    fireEvent.change(screen.getByLabelText("Repeat every"), {
      target: { value: "29" },
    });
    fireEvent.change(screen.getByLabelText("Unit"), {
      target: { value: "seconds" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Save source" }));

    expect(
      await screen.findByText("Choose a period from 30 seconds to 30 days."),
    ).toBeVisible();
    expect(onUpsertSource).not.toHaveBeenCalled();
  });

  it("validates a watch root and settle window before dispatching", async () => {
    const { onUpsertSource } = renderPanel();
    await openEditor("Folder watch");
    fireEvent.change(screen.getByLabelText("Settle window (ms)"), {
      target: { value: "99" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Save source" }));

    expect(
      await screen.findByText("Choose the folder this Resident watches."),
    ).toBeVisible();
    expect(
      screen.getByText("Use whole milliseconds from 100 to 10000."),
    ).toBeVisible();
    expect(onUpsertSource).not.toHaveBeenCalled();
  });

  it("keeps the form values and states the refusal", async () => {
    const onUpsertSource = vi.fn(async () => false);
    renderPanel({
      onUpsertSource,
      refusal: "Resident 'Nightly audit' is completed and its sources are stopped",
    });
    await openEditor("Timer");
    fireEvent.change(screen.getByLabelText("Repeat every"), {
      target: { value: "10" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Save source" }));

    expect(await screen.findByText(/sources are stopped/u)).toBeVisible();
    expect(screen.getByLabelText("Repeat every")).toHaveValue(10);
    expect(screen.getByText("New timer")).toBeVisible();
  });

  it("edits an existing source under its stored id", async () => {
    const { onUpsertSource } = renderPanel({
      snapshot: residentSnapshot({ sources: [sources[0]!] }),
    });
    fireEvent.click(screen.getByRole("button", { name: "Edit" }));
    fireEvent.change(screen.getByLabelText("Repeat every"), {
      target: { value: "30" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Save source" }));

    await vi.waitFor(() =>
      expect(onUpsertSource).toHaveBeenCalledWith({
        sourceId: "source.interval",
        kind: "interval",
        enabled: true,
        config: {
          schedule: { kind: "every", value: 30, unit: "minutes" },
          jitterSeconds: 5,
        },
      }),
    );
  });

  it("confirms before deleting a source", async () => {
    const confirm = vi.fn(async () => false);
    const { onDeleteSource } = renderPanel({
      snapshot: residentSnapshot({ sources: [sources[0]!] }),
      confirm,
    });
    fireEvent.click(screen.getByRole("button", { name: "Delete" }));

    await vi.waitFor(() => expect(confirm).toHaveBeenCalled());
    expect(confirm).toHaveBeenCalledWith(
      "Delete this trigger source?",
      expect.stringContaining("already running continues"),
    );
    expect(onDeleteSource).not.toHaveBeenCalled();

    confirm.mockResolvedValue(true);
    fireEvent.click(screen.getByRole("button", { name: "Delete" }));
    await vi.waitFor(() =>
      expect(onDeleteSource).toHaveBeenCalledWith("source.interval"),
    );
  });

  it("refuses to add a source to a completed Resident", () => {
    renderPanel({ snapshot: residentSnapshot({ state: "completed" }) });
    expect(screen.getByRole("button", { name: "Add source" })).toBeDisabled();
  });

  it("labels the source prompt as an override of the Resident prompt", async () => {
    renderPanel();
    await openEditor("Timer");
    expect(screen.getByLabelText("Prompt override")).toBeVisible();
    expect(screen.getByText(/Empty uses the Resident prompt/u)).toBeVisible();
    expect(screen.queryByLabelText("Prompt template")).toBeNull();
  });

  it("marks a source that carries its own override on its card", () => {
    renderPanel({
      snapshot: residentSnapshot({
        sources: [
          residentSource({
            sourceId: "source.override",
            prompt: "Read {paths}",
          }),
        ],
      }),
    });
    expect(screen.getByText("Override")).toBeVisible();

    cleanup();
    renderPanel({ snapshot: residentSnapshot({ sources: [residentSource()] }) });
    expect(screen.queryByText("Override")).toBeNull();
  });
});

describe("ResidentPanel settings and danger zone", () => {
  it("dispatches the title, ceiling and retry limit from the footer", async () => {
    const { onUpdateSettings } = renderPanel();
    fireEvent.change(screen.getByLabelText("Title"), {
      target: { value: "Nightly sweep" },
    });
    fireEvent.change(screen.getByLabelText("Daily budget (USD)"), {
      target: { value: "2.5" },
    });
    fireEvent.change(screen.getByLabelText("Retry limit"), {
      target: { value: "4" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Save settings" }));

    await vi.waitFor(() =>
      expect(onUpdateSettings).toHaveBeenCalledWith({
        title: "Nightly sweep",
        dailyBudgetUsdPerDay: 2.5,
        providerRetryLimit: 4,
        prompt: null,
      }),
    );
  });

  it("renders the Resident prompt from the snapshot and saves an edit", async () => {
    const { onUpdateSettings } = renderPanel({
      snapshot: residentSnapshot({ prompt: "Check {source} at {time}." }),
    });
    expect(screen.getByLabelText("Prompt")).toHaveValue(
      "Check {source} at {time}.",
    );
    fireEvent.change(screen.getByLabelText("Prompt"), {
      target: { value: "Summarise {paths}" },
    });
    expect(screen.getByText("Unsaved settings")).toBeVisible();
    fireEvent.click(screen.getByRole("button", { name: "Save settings" }));

    await vi.waitFor(() =>
      expect(onUpdateSettings).toHaveBeenCalledWith({
        title: "Nightly audit",
        dailyBudgetUsdPerDay: null,
        providerRetryLimit: 10,
        prompt: "Summarise {paths}",
      }),
    );
  });

  it("serializes a cleared Resident prompt as null", async () => {
    const { onUpdateSettings } = renderPanel({
      snapshot: residentSnapshot({ prompt: "Check the inbox." }),
    });
    fireEvent.change(screen.getByLabelText("Prompt"), {
      target: { value: "" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Save settings" }));

    await vi.waitFor(() =>
      expect(onUpdateSettings).toHaveBeenCalledWith({
        title: "Nightly audit",
        dailyBudgetUsdPerDay: null,
        providerRetryLimit: 10,
        prompt: null,
      }),
    );
  });

  it("names an over-8 KiB Resident prompt and dispatches nothing", async () => {
    const { onUpdateSettings } = renderPanel();
    fireEvent.change(screen.getByLabelText("Prompt"), {
      target: { value: "a".repeat(MAX_RESIDENT_PROMPT_BYTES + 1) },
    });
    fireEvent.click(screen.getByRole("button", { name: "Save settings" }));

    expect(
      await screen.findByText("A Resident prompt is at most 8192 bytes (8 KiB)."),
    ).toBeVisible();
    expect(onUpdateSettings).not.toHaveBeenCalled();
  });

  it("shows the Resident prompt without opening a source editor", () => {
    renderPanel();
    const field = screen.getByLabelText("Prompt");
    expect(field).toBeVisible();
    expect(field).toHaveAttribute(
      "placeholder",
      "What every trigger asks for unless the source overrides it.",
    );
    expect(field).toHaveAttribute("rows", "8");
    expect(
      screen.getByText(/\{source\}.*\{time\}.*\{paths\}/u),
    ).toBeVisible();
  });

  it("clears the ceiling with an empty budget field", async () => {
    const { onUpdateSettings } = renderPanel({
      snapshot: residentSnapshot({ dailyBudgetUsdPerDay: 3 }),
    });
    expect(screen.getByLabelText("Daily budget (USD)")).toHaveValue("3");
    fireEvent.change(screen.getByLabelText("Daily budget (USD)"), {
      target: { value: "" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Save settings" }));

    await vi.waitFor(() =>
      expect(onUpdateSettings).toHaveBeenCalledWith({
        title: "Nightly audit",
        dailyBudgetUsdPerDay: null,
        providerRetryLimit: 10,
        prompt: null,
      }),
    );
  });

  it("keeps Save disabled until a setting changes", () => {
    renderPanel();
    expect(screen.getByRole("button", { name: "Save settings" })).toBeDisabled();
  });

  it("refuses a retry limit outside 1..50 before dispatching", async () => {
    const { onUpdateSettings } = renderPanel();
    fireEvent.change(screen.getByLabelText("Retry limit"), {
      target: { value: "51" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Save settings" }));

    expect(
      await screen.findByText("Use a whole number from 1 to 50."),
    ).toBeVisible();
    expect(onUpdateSettings).not.toHaveBeenCalled();
  });

  it("confirms before deleting the Resident from the danger zone", async () => {
    const confirm = vi.fn(async () => false);
    const { onDelete } = renderPanel({ confirm });
    fireEvent.click(screen.getByRole("button", { name: "Delete Resident" }));

    await vi.waitFor(() => expect(confirm).toHaveBeenCalled());
    expect(confirm).toHaveBeenCalledWith(
      "Delete Resident?",
      expect.stringContaining("tombstoned"),
    );
    expect(onDelete).not.toHaveBeenCalled();

    confirm.mockResolvedValue(true);
    fireEvent.click(screen.getByRole("button", { name: "Delete Resident" }));
    await vi.waitFor(() => expect(onDelete).toHaveBeenCalled());
  });
});

describe("ResidentPanel Telegram", () => {
  it("states the next step and keeps Apply and pairing disabled until a bot exists", () => {
    renderPanel();

    expect(screen.getByText(/Not configured\./)).toBeVisible();
    fireEvent.click(screen.getByLabelText("Resident Telegram enabled"));
    const apply = screen.getByRole("button", { name: "Apply Telegram settings" });
    expect(apply).toBeDisabled();
    expect(apply.getAttribute("title")).toBe(
      "Save and verify the bot token before enabling Telegram",
    );
    expect(screen.getByRole("button", { name: "Connect Telegram" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Verify" })).toBeDisabled();
  });
});

describe("ResidentPanel Start now", () => {
  it("dispatches a manual pass and acknowledges it inline", async () => {
    const { onStartNow } = renderPanel();
    fireEvent.click(screen.getByRole("button", { name: "Start now" }));

    await vi.waitFor(() => expect(onStartNow).toHaveBeenCalledTimes(1));
    expect(
      await screen.findByText("Queued for the next tick"),
    ).toBeVisible();
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("disables Start now for a completed Resident with the reason", () => {
    renderPanel({ snapshot: residentSnapshot({ state: "completed" }) });
    const start = screen.getByRole("button", { name: "Start now" });
    expect(start).toBeDisabled();
    expect(start.getAttribute("title")).toBe(
      "A completed Resident cannot start another pass",
    );
  });

  it("disables Start now for a failure pause and allows a user pause", () => {
    renderPanel({
      snapshot: residentSnapshot({
        state: "paused",
        pauseReason: "budget",
        pauseDetail: "Daily budget exhausted.",
      }),
    });
    expect(screen.getByRole("button", { name: "Start now" })).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "Start now" }).getAttribute("title"),
    ).toContain("Daily budget exhausted");
    cleanup();

    renderPanel({
      snapshot: residentSnapshot({ state: "paused", pauseReason: "user" }),
    });
    expect(screen.getByRole("button", { name: "Start now" })).toBeEnabled();
  });

  it("puts a tooltip on every control it renders", async () => {
    renderPanel();
    await openEditor("Timer");
    const controls = [
      ...document.querySelectorAll<HTMLElement>(
        ".resident-panel input, .resident-panel select, .resident-panel textarea",
      ),
    ];
    expect(controls.length).toBeGreaterThanOrEqual(8);
    for (const control of controls) {
      expect(control.getAttribute("title")).toBeTruthy();
    }
  });
});

describe("ResidentPanel superseded run", () => {
  const superseded = () =>
    residentSnapshot({ state: "superseded", queueDepth: 2 });

  it("shows the Restarted badge and the read-only notice in the configuration column", () => {
    renderPanel({ snapshot: superseded() });
    expect(
      screen.getByText("Restarted", { selector: ".resident-badge" }),
    ).toBeVisible();
    const main = dialog().querySelector(".resident-panel-main");
    expect(main?.querySelector(".resident-notice")).toHaveTextContent(
      /restarted.*read-only/u,
    );
    // The facts stay visible: sources, health and the cleanup action.
    expect(screen.getByText("Trigger sources")).toBeVisible();
    expect(screen.getByText("Health")).toBeVisible();
    expect(screen.getByRole("button", { name: "Delete Resident" })).toBeEnabled();
  });

  it("disables every settings field and the save action with the reason", () => {
    renderPanel({ snapshot: superseded() });
    for (const label of ["Title", "Daily budget (USD)", "Retry limit", "Prompt"]) {
      expect(screen.getByLabelText(label)).toBeDisabled();
    }
    const save = screen.getByRole("button", { name: "Save settings" });
    expect(save).toBeDisabled();
    expect(save.getAttribute("title")).toBe(
      "This run was restarted; use the new run",
    );
    expect(screen.getByText(/settings and sources are read-only/u)).toBeVisible();
  });

  it("disables Add source, Edit, Delete source and the enabled switch", () => {
    renderPanel({ snapshot: superseded() });
    const add = screen.getByRole("button", { name: "Add source" });
    expect(add).toBeDisabled();
    expect(add.getAttribute("title")).toBe(
      "This run was restarted; use the new run",
    );
    const edit = screen.getByRole("button", { name: "Edit" });
    const remove = screen.getByRole("button", { name: "Delete" });
    const toggle = screen.getByRole("checkbox", { name: "Disable Timer" });
    for (const control of [edit, remove, toggle]) {
      expect(control).toBeDisabled();
      expect(control.getAttribute("title")).toBe(
        "This run was restarted; use the new run",
      );
    }
  });

  it("disables Start now and Restart, and offers the successor instead", () => {
    const onOpenSuccessor = vi.fn();
    renderPanel({
      snapshot: superseded(),
      successorChatId: "chat.resident.next",
      onOpenSuccessor,
    });
    for (const name of ["Start now", "Restart"]) {
      const button = screen.getByRole("button", { name });
      expect(button).toBeDisabled();
      expect(button.getAttribute("title")).toBe(
        "This run was restarted; use the new run",
      );
    }
    fireEvent.click(
      screen.getByRole("button", { name: "Open the current Run" }),
    );
    expect(onOpenSuccessor).toHaveBeenCalledWith("chat.resident.next");
  });

  it("omits the successor link when no restart fact is loaded", () => {
    renderPanel({ snapshot: superseded() });
    expect(
      screen.queryByRole("button", { name: "Open the current Run" }),
    ).toBeNull();
  });

  it("dispatches Restart from the panel header", async () => {
    const { onRestart } = renderPanel();
    fireEvent.click(screen.getByRole("button", { name: "Restart" }));
    await vi.waitFor(() => expect(onRestart).toHaveBeenCalledTimes(1));
  });
});
