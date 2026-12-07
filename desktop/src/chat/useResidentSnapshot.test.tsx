// @vitest-environment jsdom
import { act, renderHook, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { useResidentSnapshot } from "./useResidentSnapshot";
import { testPort } from "../test/fixtures/chat";
import { residentSnapshot } from "../test/fixtures/resident";

describe("useResidentSnapshot", () => {
  it("reads only while a Resident is selected and the workspace is visible", async () => {
    const read = vi.fn(async () => residentSnapshot());
    const port = testPort({ residentSnapshot: read });
    const { result, rerender } = renderHook(
      ({ enabled }: { readonly enabled: boolean }) =>
        useResidentSnapshot(
          port,
          enabled ? "chat.resident" : null,
          enabled,
          50,
        ),
      { initialProps: { enabled: false } },
    );

    await Promise.resolve();
    expect(read).not.toHaveBeenCalled();
    expect(result.current.snapshot).toBeNull();

    rerender({ enabled: true });
    await waitFor(() => expect(result.current.snapshot).not.toBeNull());
    expect(read).toHaveBeenCalledWith("chat.resident");
    expect(result.current.snapshot?.resident.state).toBe("idle");
  });

  it("stops polling when the workspace unmounts", async () => {
    const read = vi.fn(async () => residentSnapshot());
    const port = testPort({ residentSnapshot: read });
    const { result, unmount } = renderHook(() =>
      useResidentSnapshot(port, "chat.resident", true, 20),
    );
    await waitFor(() => expect(result.current.snapshot).not.toBeNull());

    const before = read.mock.calls.length;
    unmount();
    await new Promise((resolve) => setTimeout(resolve, 80));

    expect(read.mock.calls.length).toBe(before);
  });

  it("re-reads on demand after a Resident command", async () => {
    const read = vi.fn(async () =>
      residentSnapshot({ state: read.mock.calls.length > 1 ? "running" : "idle" }),
    );
    const port = testPort({ residentSnapshot: read });
    const { result } = renderHook(() =>
      useResidentSnapshot(port, "chat.resident", true, 10_000),
    );
    await waitFor(() => expect(result.current.snapshot).not.toBeNull());
    const before = read.mock.calls.length;

    await act(async () => {
      await result.current.refresh();
    });

    expect(read.mock.calls.length).toBe(before + 1);
    expect(result.current.snapshot?.resident.state).toBe("running");
  });

  it("ignores a snapshot that belongs to another Resident", async () => {
    const read = vi.fn(async () => residentSnapshot({ chatId: "chat.other" }));
    const port = testPort({ residentSnapshot: read });
    const { result } = renderHook(() =>
      useResidentSnapshot(port, "chat.resident", true, 10_000),
    );

    await waitFor(() => expect(result.current.loading).toBe(false));
    expect(result.current.snapshot).toBeNull();
  });

  it("reports a failed read without clearing the last known facts", async () => {
    const read = vi
      .fn()
      .mockResolvedValueOnce(residentSnapshot())
      .mockRejectedValueOnce(new Error("resident snapshot failed"));
    const port = testPort({ residentSnapshot: read });
    const { result } = renderHook(() =>
      useResidentSnapshot(port, "chat.resident", true, 10_000),
    );
    await waitFor(() => expect(result.current.snapshot).not.toBeNull());

    await act(async () => {
      await result.current.refresh();
    });

    expect(result.current.error).toBe("resident snapshot failed");
    expect(result.current.snapshot).not.toBeNull();
  });

  it("does nothing when the port has no Resident read model", async () => {
    const port = testPort();
    const { result } = renderHook(() =>
      useResidentSnapshot(port, "chat.resident", true, 10_000),
    );
    await waitFor(() => expect(result.current.loading).toBe(false));
    expect(result.current.snapshot).toBeNull();
    expect(result.current.error).toBeNull();
  });
});
