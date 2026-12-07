// @vitest-environment jsdom
import { act, cleanup, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useNextRunCountdown } from "./useNextRunCountdown";
import { residentSnapshot, residentSource } from "../test/fixtures/resident";

beforeEach(() => {
  vi.useFakeTimers({
    toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date"],
  });
  vi.setSystemTime(new Date(2026, 11, 6, 12, 0, 0));
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

function Probe({
  snapshot,
  visible = true,
}: {
  readonly snapshot: ReturnType<typeof residentSnapshot> | null;
  readonly visible?: boolean;
}): React.JSX.Element {
  const cue = useNextRunCountdown(snapshot, visible);
  return <span data-testid="cue">{cue.label}</span>;
}

function dueIn(millis: number) {
  return residentSnapshot({
    sources: [residentSource({ nextDueAtEpochMs: Date.now() + millis })],
  });
}

describe("useNextRunCountdown", () => {
  it("ticks once per second from the earliest enabled boundary", () => {
    render(<Probe snapshot={dueIn(5_000)} />);
    expect(screen.getByTestId("cue")).toHaveTextContent("Next run: in 5 s");

    act(() => vi.advanceTimersByTime(1_000));
    expect(screen.getByTestId("cue")).toHaveTextContent("Next run: in 4 s");

    act(() => vi.advanceTimersByTime(3_000));
    expect(screen.getByTestId("cue")).toHaveTextContent("Next run: in 1 s");

    act(() => vi.advanceTimersByTime(1_000));
    expect(screen.getByTestId("cue")).toHaveTextContent("Next run: due now");
  });

  it("does not tick while the workspace is not visible", () => {
    render(<Probe snapshot={dueIn(5_000)} visible={false} />);
    expect(screen.getByTestId("cue")).toHaveTextContent("Next run: in 5 s");
    expect(vi.getTimerCount()).toBe(0);
  });

  it("stops its interval on unmount", () => {
    const view = render(<Probe snapshot={dueIn(5_000)} />);
    expect(vi.getTimerCount()).toBe(1);
    view.unmount();
    expect(vi.getTimerCount()).toBe(0);
  });

  it("opens no interval without a scheduled boundary", () => {
    render(<Probe snapshot={residentSnapshot({ sources: [] })} />);
    expect(screen.getByTestId("cue")).toHaveTextContent("Manual");
    expect(vi.getTimerCount()).toBe(0);
  });

  it("keeps the lifecycle words instead of a countdown", () => {
    render(
      <Probe snapshot={residentSnapshot({ state: "running" })} />,
    );
    expect(screen.getByTestId("cue")).toHaveTextContent("Running now");
  });
});
