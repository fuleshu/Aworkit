// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ResidentControlStrip, ResidentHeader } from "./ResidentControls";
import { residentSnapshot } from "../test/fixtures/resident";

afterEach(cleanup);

function renderHeader(
  overrides: Partial<React.ComponentProps<typeof ResidentHeader>> = {},
) {
  const onDelete = vi.fn();
  const onOpenPanel = vi.fn();
  const onStartNow = vi.fn(async () => true);
  const onRestart = vi.fn(async () => {});
  render(
    <ResidentHeader
      error={null}
      loading={false}
      pending={false}
      snapshot={residentSnapshot()}
      onDelete={onDelete}
      onOpenPanel={onOpenPanel}
      onRestart={onRestart}
      onStartNow={onStartNow}
      {...overrides}
    />,
  );
  return { onDelete, onOpenPanel, onStartNow, onRestart };
}

function renderStrip(
  overrides: Partial<React.ComponentProps<typeof ResidentControlStrip>> = {},
) {
  const handlers = {
    onPause: vi.fn(),
    onResume: vi.fn(),
    onStopPass: vi.fn(),
    onClearQueue: vi.fn(),
  };
  render(
    <ResidentControlStrip
      pending={false}
      queueDepth={0}
      state="idle"
      {...handlers}
      {...overrides}
    />,
  );
  return handlers;
}

describe("ResidentHeader", () => {
  it("reads state, sources, next run, queue and today's cost", () => {
    renderHeader({
      snapshot: residentSnapshot({
        state: "running",
        queueDepth: 2,
        totalMicros: 1_500_000,
      }),
    });

    expect(screen.getByText("Running")).toBeVisible();
    expect(screen.getByText("every 15 min")).toBeVisible();
    // While a pass runs the header states that fact instead of counting down.
    expect(screen.getByText("Running now")).toBeVisible();
    expect(screen.getByText("2 queued")).toBeVisible();
    expect(screen.getByText(/Today \$1\.50/)).toBeVisible();
  });

  it("shows — and the unpriced note when a pass could not be priced", () => {
    renderHeader({
      snapshot: residentSnapshot({ unpriced: true, totalMicros: 500 }),
    });
    expect(screen.getByText(/Today —/)).toBeVisible();
    expect(screen.getByText(/\(unpriced\)/)).toBeVisible();
  });

  it("shows the provider-failure streak only when it is non-zero", () => {
    renderHeader();
    expect(screen.queryByText(/provider failures/)).toBeNull();
    cleanup();

    renderHeader({ snapshot: residentSnapshot({ providerFailureStreak: 3 }) });
    expect(screen.getByText("3/10 provider failures")).toBeVisible();
  });

  it("explains a pause with the durable detail", () => {
    renderHeader({
      snapshot: residentSnapshot({
        state: "paused",
        pauseReason: "provider_failure",
        pauseDetail: "Provider refused three passes",
      }),
    });
    expect(screen.getByText("Provider failure")).toBeVisible();
    expect(screen.getByText("Provider refused three passes")).toBeVisible();
  });

  it("shows the remaining daily budget without recomputing it", () => {
    renderHeader({
      snapshot: residentSnapshot({
        totalMicros: 500_000,
        budgetMicros: 2_500_000,
      }),
    });
    expect(
      screen.getByTitle(
        "The daily ceiling this Resident pauses at, and what is left of it today",
      ),
    ).toHaveTextContent("Budget $2.50 · $2.00 left");
    cleanup();

    // A Resident without a budget shows no ceiling and no remainder.
    renderHeader({ snapshot: residentSnapshot({ totalMicros: 500_000 }) });
    expect(screen.queryByTitle(/^The daily ceiling/)).toBeNull();
  });

  it("opens the Resident panel from the header", () => {
    const { onOpenPanel } = renderHeader();
    fireEvent.click(screen.getByRole("button", { name: "Resident panel" }));
    expect(onOpenPanel).toHaveBeenCalled();
  });

  it("offers Restart next to the panel and Delete", async () => {
    const { onRestart } = renderHeader();
    const restart = screen.getByRole("button", { name: "Restart" });
    expect(restart).toBeEnabled();
    expect(restart.getAttribute("title")).toContain(
      "start a fresh Run with the current workflow and tools",
    );
    fireEvent.click(restart);
    await vi.waitFor(() => expect(onRestart).toHaveBeenCalledTimes(1));
  });

  it("offers Restart from idle, running, paused and completed", () => {
    for (const snapshot of [
      residentSnapshot(),
      residentSnapshot({ state: "running" }),
      residentSnapshot({ state: "paused", pauseReason: "user" }),
      residentSnapshot({ state: "completed" }),
    ]) {
      renderHeader({ snapshot });
      expect(screen.getByRole("button", { name: "Restart" })).toBeEnabled();
      cleanup();
    }
  });

  it("disables Restart on a restarted run and points at the new one", () => {
    renderHeader({ snapshot: residentSnapshot({ state: "superseded" }) });
    const restart = screen.getByRole("button", { name: "Restart" });
    expect(restart).toBeDisabled();
    expect(restart.getAttribute("title")).toBe(
      "This run was restarted; use the new run",
    );
    expect(
      screen.getByText("Restarted", { selector: ".resident-badge" }),
    ).toBeVisible();
    expect(
      screen.queryByRole("button", { name: "Open the current Run" }),
    ).toBeNull();
  });

  it("links to the successor only when the restart fact is loaded", () => {
    const onOpenSuccessor = vi.fn();
    renderHeader({
      snapshot: residentSnapshot({ state: "superseded" }),
      successorChatId: "chat.resident.next",
      onOpenSuccessor,
    });
    fireEvent.click(
      screen.getByRole("button", { name: "Open the current Run" }),
    );
    expect(onOpenSuccessor).toHaveBeenCalledWith("chat.resident.next");
  });

  it("confirms before deleting the Resident", async () => {
    const confirm = vi.fn(async () => false);
    const { onDelete } = renderHeader({ confirm });

    fireEvent.click(screen.getByRole("button", { name: "Delete" }));
    await vi.waitFor(() => expect(confirm).toHaveBeenCalled());
    expect(confirm).toHaveBeenCalledWith(
      "Delete Resident?",
      expect.stringContaining("tombstoned"),
    );
    expect(onDelete).not.toHaveBeenCalled();

    confirm.mockResolvedValue(true);
    fireEvent.click(screen.getByRole("button", { name: "Delete" }));
    await vi.waitFor(() => expect(onDelete).toHaveBeenCalled());
  });

  it("stays quiet while loading and reports a read error", () => {
    render(
      <ResidentHeader
        error={null}
        loading
        pending={false}
        snapshot={null}
        onDelete={vi.fn()}
        onOpenPanel={vi.fn()}
        onRestart={vi.fn(async () => {})}
        onStartNow={vi.fn(async () => true)}
      />,
    );
    expect(screen.getByText("Reading Resident state…")).toBeVisible();
    cleanup();

    renderHeader({ error: "resident snapshot failed" });
    expect(screen.getByRole("alert")).toHaveTextContent(
      "resident snapshot failed",
    );
  });

  it("counts down to the next run and names the absolute boundary", () => {
    renderHeader();
    const next = screen.getByText(/^Next run: in 1[45] min$/u);
    expect(next).toBeVisible();
    expect(next.getAttribute("title")).toMatch(/Next scheduled run at/u);
  });

  it("states Running now, Paused and Manual instead of a countdown", () => {
    renderHeader({ snapshot: residentSnapshot({ state: "running" }) });
    expect(screen.getByText("Running now")).toBeVisible();
    cleanup();

    renderHeader({
      snapshot: residentSnapshot({ state: "paused", pauseReason: "user" }),
    });
    // The badge and the fact both say Paused; the fact is the one that replaces
    // a countdown.
    expect(
      screen.getByText("Paused", { selector: ".resident-fact--next" }),
    ).toBeVisible();
    cleanup();

    renderHeader({ snapshot: residentSnapshot({ sources: [] }) });
    expect(screen.getByText("Manual")).toBeVisible();
  });

  it("starts a pass now and acknowledges the queue inline", async () => {
    const { onStartNow } = renderHeader();
    fireEvent.click(screen.getByRole("button", { name: "Start now" }));
    await vi.waitFor(() => expect(onStartNow).toHaveBeenCalledTimes(1));
    expect(await screen.findByText("Queued for the next tick")).toBeVisible();
  });

  it("disables Start now for a completed or non-user pause with its reason", () => {
    renderHeader({ snapshot: residentSnapshot({ state: "completed" }) });
    expect(screen.getByRole("button", { name: "Start now" })).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "Start now" }).getAttribute("title"),
    ).toBe("A completed Resident cannot start another pass");
    cleanup();

    renderHeader({
      snapshot: residentSnapshot({
        state: "paused",
        pauseReason: "provider_failure",
        pauseDetail: "Provider refused three passes.",
      }),
    });
    expect(screen.getByRole("button", { name: "Start now" })).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "Start now" }).getAttribute("title"),
    ).toContain("Provider refused three passes");
    cleanup();

    renderHeader({
      snapshot: residentSnapshot({ state: "paused", pauseReason: "user" }),
    });
    expect(screen.getByRole("button", { name: "Start now" })).toBeEnabled();
  });
});

describe("ResidentControlStrip", () => {
  it("enables only the controls an idle Resident can use", () => {
    renderStrip();
    expect(screen.getByRole("button", { name: "Pause" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "Resume" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Stop pass" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Clear queue" })).toBeDisabled();
  });

  it("enables Stop pass only while a pass runs", () => {
    renderStrip({ state: "running" });
    expect(screen.getByRole("button", { name: "Stop pass" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "Clear queue" })).toBeDisabled();
  });

  it("offers Resume and Clear queue for a paused Resident with work waiting", () => {
    renderStrip({ state: "paused", queueDepth: 2 });
    expect(screen.getByRole("button", { name: "Pause" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Resume" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "Clear queue" })).toBeEnabled();
  });

  it("disables every control while a command is in flight", () => {
    renderStrip({ state: "running", queueDepth: 3, pending: true });
    for (const name of ["Pause", "Resume", "Stop pass", "Clear queue"])
      expect(screen.getByRole("button", { name })).toBeDisabled();
  });

  it("refuses every drive control of a restarted run with the reason", () => {
    renderStrip({ state: "superseded", queueDepth: 3 });
    for (const name of ["Pause", "Resume", "Stop pass", "Clear queue"]) {
      const button = screen.getByRole("button", { name });
      expect(button).toBeDisabled();
      expect(button.getAttribute("title")).toBe(
        "This run was restarted; use the new run",
      );
    }
  });

  it("confirms clearing the queue and says running work continues", async () => {
    const confirm = vi.fn(async () => false);
    const handlers = renderStrip({
      state: "paused",
      queueDepth: 2,
      confirm,
    });

    fireEvent.click(screen.getByRole("button", { name: "Clear queue" }));
    await vi.waitFor(() => expect(confirm).toHaveBeenCalled());
    expect(confirm).toHaveBeenCalledWith(
      "Clear the queue?",
      expect.stringContaining("already running continues"),
    );
    expect(handlers.onClearQueue).not.toHaveBeenCalled();

    confirm.mockResolvedValue(true);
    fireEvent.click(screen.getByRole("button", { name: "Clear queue" }));
    await vi.waitFor(() => expect(handlers.onClearQueue).toHaveBeenCalled());
  });
});
