import { describe, expect, it } from "vitest";
import { projectSemanticTimeline } from "./activityProjection";
import { formatResidentTime } from "./resident";
import { runtimeEvent } from "../test/fixtures/chat";

/** Epoch seconds for a local wall clock, so label assertions are stable. */
function at(hour: number, minute: number): string {
  return String(Math.floor(new Date(2026, 11, 6, hour, minute).getTime() / 1000));
}

const startedAt = at(11, 2);
const finishedAt = at(11, 3);

describe("Resident pass markers", () => {
  it("renders a pass boundary, its outcome and the system facts in order", () => {
    const events = [
      runtimeEvent(1, "chat.resident-pass-started", {
        residentId: "chat.resident",
        itemId: "item.1",
        origin: "interval",
        startedAt,
        promptPreview: "Audit the inbox",
      }),
      runtimeEvent(2, "message.user", { body: "Audit the inbox" }),
      runtimeEvent(3, "message.assistant", { body: "Nothing changed since yesterday." }),
      runtimeEvent(4, "chat.resident-pass-finished", {
        residentId: "chat.resident",
        itemId: "item.1",
        origin: "interval",
        status: "completed",
        hasResult: true,
        resultSequenceStart: 2,
        resultSequenceEnd: 3,
        createdAt: finishedAt,
      }),
      runtimeEvent(5, "chat.resident-trigger-accepted", {
        residentId: "chat.resident",
        itemId: "item.2",
        origin: "interval",
        coalescedItemIds: ["item.0a", "item.0b"],
        missedIntervals: 2,
      }),
      runtimeEvent(6, "chat.resident-queue-cleared", {
        residentId: "chat.resident",
        dropped: 2,
        origin: "api",
      }),
      runtimeEvent(7, "chat.resident-state-changed", {
        residentId: "chat.resident",
        state: "paused",
        reason: "budget",
        detail: "Daily budget exhausted",
        cause: "budget",
      }),
      runtimeEvent(8, "chat.resident-budget-warning", {
        residentId: "chat.resident",
        spentMicros: 80_000,
        budgetMicros: 100_000,
        percent: 80,
        unpriced: true,
      }),
      runtimeEvent(9, "chat.resident-completed", {
        residentId: "chat.resident",
        itemId: "item.1",
        reason: "completion",
      }),
    ];

    const items = projectSemanticTimeline(events);
    expect(items.map((item) => item.sequence)).toEqual([1, 2, 3, 4, 5, 6, 7, 8, 9]);

    const markers = items.filter((item) => item.kind === "resident");
    expect(markers.map((item) => item.title)).toEqual([
      "Pass started by interval source",
      "Pass completed",
      "Trigger accepted · interval source",
      "Queue cleared",
      "Resident paused · Budget",
      "Budget warning · 80%",
      "Resident completed",
    ]);
    expect(markers.map((item) => item.status)).toEqual([
      "running",
      "completed",
      "completed",
      "completed",
      "warning",
      "warning",
      "completed",
    ]);

    const [start, finished] = markers;
    expect(start?.createdAt).toBe(formatResidentTime(new Date(2026, 11, 6, 11, 2).getTime()));
    expect(start?.body).toBeUndefined();
    expect(finished?.createdAt).toBe(formatResidentTime(new Date(2026, 11, 6, 11, 3).getTime()));
    expect(finished?.body).toBe("1 min · result available");
    expect(finished?.metadata).toMatchObject({
      residentMarker: "pass-finished",
      resultSequenceStart: 2,
      resultSequenceEnd: 3,
    });
    expect(markers[2]?.body).toBe(
      "2 earlier prompts coalesced · 2 missed boundaries collapsed",
    );
    expect(markers[3]?.body).toBe("2 pending prompts dropped · local API");
    expect(markers[4]?.body).toBe("Daily budget exhausted");
    expect(markers[5]?.body).toBe(
      "$0.08 of $0.10 used today · unpriced model calls are not counted",
    );
  });

  it("never restates the pass prompt or the assistant answer", () => {
    const events = [
      runtimeEvent(1, "chat.resident-pass-started", {
        itemId: "item.1",
        origin: "watch",
        startedAt,
        promptPreview: "Audit the inbox",
      }),
      runtimeEvent(2, "message.user", { body: "Audit the inbox" }),
      runtimeEvent(3, "message.assistant", { body: "Nothing changed since yesterday." }),
    ];
    const markers = projectSemanticTimeline(events).filter(
      (item) => item.kind === "resident",
    );
    expect(markers).toHaveLength(1);
    expect(markers[0]?.title).toBe("Pass started by folder watch");
    expect(markers[0]?.body).toBeUndefined();
    // The committed payload stays inspectable in Run details; only the marker's
    // own rendered text must not repeat the prompt or the answer.
    for (const marker of markers) {
      expect(`${marker.title} ${marker.body ?? ""}`).not.toContain("Audit the inbox");
      expect(`${marker.title} ${marker.body ?? ""}`).not.toContain(
        "Nothing changed since yesterday.",
      );
    }
  });

  it("states a failed pass with the exact error and no duration when unpaired", () => {
    const markers = projectSemanticTimeline([
      runtimeEvent(1, "chat.resident-pass-finished", {
        itemId: "item.9",
        origin: "api",
        status: "failed",
        hasResult: false,
        error: "the provider failed 10 consecutive passes",
        createdAt: finishedAt,
      }),
    ]).filter((item) => item.kind === "resident");
    expect(markers[0]?.title).toBe("Pass failed");
    expect(markers[0]?.status).toBe("failed");
    expect(markers[0]?.body).toBe(
      "the provider failed 10 consecutive passes",
    );
  });

  it("degrades an unknown resident kind to the unknown-item renderer", () => {
    const items = projectSemanticTimeline([
      runtimeEvent(1, "chat.resident-future-fact", { anything: true }),
    ]);
    expect(items[0]?.kind).toBe("unknown");
    expect(items[0]?.title).toBe("chat.resident-future-fact");
    expect(items[0]?.raw).toBeDefined();
  });

  it("marks a restart on the old stream without restating the conversation", () => {
    const items = projectSemanticTimeline([
      runtimeEvent(1, "chat.resident-restarted", {
        residentId: "chat.resident",
        newChatId: "chat.resident.next",
        at: 1_700_000_000_000,
      }),
    ]);
    expect(items[0]?.kind).toBe("resident");
    expect(items[0]?.title).toBe("Resident restarted");
    expect(items[0]?.body).toContain("history");
    expect(items[0]?.body).not.toContain("chat.resident.next");
  });

  it("keeps creation and source edits in the panel, not the transcript", () => {
    const items = projectSemanticTimeline([
      runtimeEvent(1, "chat.resident-created", { residentId: "chat.resident" }),
      runtimeEvent(2, "chat.resident-source-changed", {
        sourceId: "source.1",
        kind: "interval",
      }),
    ]);
    expect(items).toEqual([]);
  });
});
