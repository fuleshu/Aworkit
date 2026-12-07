// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { ChatHistoryEntry } from "../chat/types";
import { NavigationPane } from "./NavigationPane";
import { residentSummary } from "../test/fixtures/resident";

afterEach(cleanup);

function chatEntry(overrides: Partial<ChatHistoryEntry> = {}): ChatHistoryEntry {
  return {
    chatId: "chat.one",
    runId: "run.one",
    title: "Standup notes",
    projectId: null,
    projectName: null,
    phase: "waiting_input",
    pinned: false,
    parentChatId: null,
    createdAt: "0",
    updatedAt: "0",
    ...overrides,
  };
}

function residentEntry(
  overrides: Partial<ChatHistoryEntry> = {},
): ChatHistoryEntry {
  return chatEntry({
    chatId: "chat.resident",
    runId: "run.resident",
    title: "Nightly audit",
    mode: "resident",
    resident: residentSummary(),
    ...overrides,
  });
}

function renderNav(
  history: readonly ChatHistoryEntry[],
  overrides: Partial<React.ComponentProps<typeof NavigationPane>> = {},
) {
  const onSelectChat = vi.fn();
  const onNewResident = vi.fn();
  const onStopAllResidents = vi.fn();
  render(
    <NavigationPane
      collapsed={false}
      route="chat"
      onNavigate={vi.fn()}
      onNewChat={vi.fn()}
      onToggleCollapsed={vi.fn()}
      history={history}
      onSelectChat={onSelectChat}
      onNewResident={onNewResident}
      onStopAllResidents={onStopAllResidents}
      {...overrides}
    />,
  );
  return { onSelectChat, onNewResident, onStopAllResidents };
}

describe("NavigationPane Residents group", () => {
  it("groups Residents apart from ordinary Chats", () => {
    renderNav([
      chatEntry(),
      residentEntry({
        resident: residentSummary({
          state: "paused",
          pauseReason: "provider_failure",
          queueDepth: 2,
        }),
        title: "Inbox sweep",
        chatId: "chat.sweep",
      }),
      residentEntry(),
    ]);

    const residents = screen.getByRole("region", { name: "residents" });
    expect(within(residents).getByText("Nightly audit")).toBeVisible();
    expect(within(residents).getByText("Inbox sweep")).toBeVisible();
    expect(within(residents).getByText("Provider failure")).toBeVisible();
    expect(within(residents).getByText("Paused · provider failure")).toBeVisible();
    expect(within(residents).getByText("Idle")).toBeVisible();
    expect(within(residents).queryByText("Standup notes")).toBeNull();

    const chats = screen.getByRole("region", { name: "chats" });
    expect(within(chats).getByText("Standup notes")).toBeVisible();
    expect(within(chats).queryByText("Nightly audit")).toBeNull();
  });

  it("opens the Resident from its row", () => {
    const { onSelectChat } = renderNav([residentEntry()]);
    fireEvent.click(screen.getByRole("button", { name: /Nightly audit/ }));
    expect(onSelectChat).toHaveBeenCalledWith("chat.resident");
  });

  it("offers New Resident and Stop all on the group header", () => {
    const { onNewResident, onStopAllResidents } = renderNav([residentEntry()]);
    fireEvent.click(screen.getByRole("button", { name: "New Resident" }));
    expect(onNewResident).toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Stop all Residents" }));
    expect(onStopAllResidents).toHaveBeenCalled();
  });

  it("shows an empty state instead of an inert row", () => {
    renderNav([chatEntry()]);
    expect(screen.getByText("No Residents yet")).toBeVisible();
    expect(
      screen.getByRole("button", { name: "Stop all Residents" }),
    ).toBeDisabled();
    expect(screen.getByRole("button", { name: "New Resident" })).toBeEnabled();
  });

  it("keeps a Resident out of the Pinned section", () => {
    renderNav([residentEntry({ pinned: true })]);
    expect(screen.queryByRole("region", { name: "pinned" })).toBeNull();
    expect(
      within(screen.getByRole("region", { name: "residents" })).getByText(
        "Nightly audit",
      ),
    ).toBeVisible();
  });

  it("labels a restarted Resident as history, not a next run", () => {
    const { onSelectChat } = renderNav([
      residentEntry({
        resident: residentSummary({
          state: "superseded",
          queueDepth: 3,
          nextDueAtEpochMs: Date.now() + 60_000,
        }),
      }),
    ]);
    const residents = screen.getByRole("region", { name: "residents" });
    expect(within(residents).getByText("Restarted")).toBeVisible();
    expect(within(residents).getByText("history")).toBeVisible();
    expect(within(residents).queryByText(/queued/u)).toBeNull();
    // It is still a row: the old Run stays inspectable.
    fireEvent.click(
      within(residents).getByRole("button", { name: /Nightly audit/u }),
    );
    expect(onSelectChat).toHaveBeenCalledWith("chat.resident");
  });
});
