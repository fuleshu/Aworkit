// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { TimelineCard } from "./ConversationTimeline";
import { toConversationCard } from "./conversation";
import type { TimelineItem } from "./types";

afterEach(cleanup);

function markerItem(overrides: Partial<TimelineItem> = {}): TimelineItem {
  return {
    id: "event.7",
    sequence: 7,
    kind: "resident",
    title: "Pass completed",
    body: "1 min · result available",
    createdAt: "11:03",
    status: "completed",
    metadata: {
      residentKind: "chat.resident-pass-finished",
      residentMarker: "pass-finished",
      resultSequenceStart: 4,
      resultSequenceEnd: 6,
    },
    ...overrides,
  };
}

function renderMarker(
  item: TimelineItem,
  options: { readonly onShowResult?: (sequence: number) => void } = {},
) {
  const onSelect = vi.fn();
  const onShowResult = options.onShowResult ?? vi.fn();
  render(
    <TimelineCard
      card={toConversationCard(item)}
      item={item}
      selected={false}
      onAction={vi.fn()}
      onSelect={onSelect}
      onShowResult={onShowResult}
    />,
  );
  return { onSelect, onShowResult };
}

describe("Resident timeline marker", () => {
  it("renders a compact outcome row, not a message card", () => {
    renderMarker(markerItem());

    expect(screen.getByText("Pass completed")).toBeVisible();
    expect(screen.getByText("1 min · result available")).toBeVisible();
    expect(screen.getByText("11:03")).toBeVisible();
    expect(screen.getByText("completed")).toBeVisible();
    expect(screen.getByRole("group", { name: /Pass completed/u })).toHaveClass(
      "resident-marker--finish",
    );
  });

  it("offers Run details for the marker itself", () => {
    const { onSelect } = renderMarker(markerItem());
    fireEvent.click(screen.getByRole("button", { name: "Details" }));
    expect(onSelect).toHaveBeenCalledWith("event.7");
  });

  it("links the activity range the pass produced", () => {
    const onShowResult = vi.fn();
    renderMarker(markerItem(), { onShowResult });
    fireEvent.click(screen.getByRole("button", { name: "Show result" }));
    expect(onShowResult).toHaveBeenCalledWith(4);
  });

  it("offers no result link on a start divider or without a range", () => {
    renderMarker(
      markerItem({
        title: "Pass started by interval source",
        body: undefined,
        status: "running",
        metadata: { residentMarker: "pass-started" },
      }),
    );
    expect(screen.queryByRole("button", { name: "Show result" })).toBeNull();
    expect(
      screen.getByRole("group", { name: "Pass started by interval source" }),
    ).toHaveClass("resident-marker--start");
  });
});
