// @vitest-environment jsdom
import { act, renderHook } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { useResidentNotifications } from "./useResidentNotifications";
import type { ResidentSnapshot } from "./resident";
import { residentSnapshot } from "../test/fixtures/resident";

interface HookProps {
  readonly snapshot: ResidentSnapshot | null;
}

describe("useResidentNotifications", () => {
  it("notifies once when an unattended Resident pauses, not on every poll", () => {
    const notify = vi.fn();
    const { rerender } = renderHook<unknown, HookProps>(
      ({ snapshot }) => useResidentNotifications(snapshot, notify),
      { initialProps: { snapshot: null } },
    );

    act(() => rerender({ snapshot: residentSnapshot({ state: "running" }) }));
    expect(notify).not.toHaveBeenCalled();

    act(() =>
      rerender({
        snapshot: residentSnapshot({
          state: "paused",
          pauseReason: "provider_failure",
          pauseDetail: "The provider failed 10 consecutive passes",
        }),
      }),
    );
    expect(notify).toHaveBeenCalledTimes(1);
    expect(notify).toHaveBeenCalledWith(
      "Resident paused",
      "Nightly audit — The provider failed 10 consecutive passes",
    );

    // The 2 s poll hands back a fresh object with the same facts.
    act(() =>
      rerender({
        snapshot: residentSnapshot({
          state: "paused",
          pauseReason: "provider_failure",
          pauseDetail: "The provider failed 10 consecutive passes",
          queueDepth: 1,
        }),
      }),
    );
    expect(notify).toHaveBeenCalledTimes(1);
  });

  it("stays quiet for a pause the user asked for", () => {
    const notify = vi.fn();
    const { rerender } = renderHook<unknown, HookProps>(
      ({ snapshot }) => useResidentNotifications(snapshot, notify),
      { initialProps: { snapshot: residentSnapshot({ state: "running" }) } },
    );

    act(() =>
      rerender({ snapshot: residentSnapshot({ state: "paused", pauseReason: "user" }) }),
    );
    expect(notify).not.toHaveBeenCalled();
  });

  it("notifies once when the Resident completes", () => {
    const notify = vi.fn();
    const { rerender } = renderHook<unknown, HookProps>(
      ({ snapshot }) => useResidentNotifications(snapshot, notify),
      { initialProps: { snapshot: residentSnapshot({ state: "running" }) } },
    );

    act(() => rerender({ snapshot: residentSnapshot({ state: "completed" }) }));
    act(() => rerender({ snapshot: residentSnapshot({ state: "completed" }) }));
    expect(notify).toHaveBeenCalledTimes(1);
    expect(notify).toHaveBeenCalledWith(
      "Resident completed",
      "Nightly audit reached its completion node and will not run again.",
    );
  });

  it("never notifies on a first read, and forgets a Resident it left", () => {
    const notify = vi.fn();
    const { rerender } = renderHook<unknown, HookProps>(
      ({ snapshot }) => useResidentNotifications(snapshot, notify),
      {
        initialProps: {
          snapshot: residentSnapshot({ state: "paused", pauseReason: "budget" }),
        } as HookProps,
      },
    );
    expect(notify).not.toHaveBeenCalled();

    act(() => rerender({ snapshot: null }));
    act(() =>
      rerender({
        snapshot: residentSnapshot({ state: "paused", pauseReason: "budget" }),
      }),
    );
    expect(notify).not.toHaveBeenCalled();
  });

  it("does nothing without a notifier", () => {
    const { rerender } = renderHook<unknown, HookProps>(
      ({ snapshot }) => useResidentNotifications(snapshot),
      { initialProps: { snapshot: residentSnapshot({ state: "running" }) } },
    );
    expect(() =>
      rerender({ snapshot: residentSnapshot({ state: "completed" }) }),
    ).not.toThrow();
  });
});
