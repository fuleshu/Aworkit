import { useCallback, useEffect, useRef, useState } from "react";
import type { ChatCorePort } from "./corePort";
import type { ResidentSnapshot } from "./resident";

/** How often a visible Resident refreshes its operational facts. */
export const RESIDENT_POLL_INTERVAL_MS = 2_000;

export interface ResidentSnapshotState {
  readonly snapshot: ResidentSnapshot | null;
  readonly loading: boolean;
  readonly error: string | null;
  /** Re-reads the snapshot after a Resident command, before the next poll. */
  refresh(): Promise<void>;
}

/**
 * Reads one Resident's operational facts while its workspace is visible.
 *
 * The poll exists because a pass and its queue change without a canonical Chat
 * event the timeline already renders: state, queue depth, next run and today's
 * cost are operational facts. It runs only for a selected Resident whose
 * workspace is on screen, and it is torn down on unmount, so an ordinary Chat
 * and a hidden Resident never issue a read.
 */
export function useResidentSnapshot(
  port: ChatCorePort | null,
  chatId: string | null,
  enabled: boolean,
  pollIntervalMs: number = RESIDENT_POLL_INTERVAL_MS,
): ResidentSnapshotState {
  const [snapshot, setSnapshot] = useState<ResidentSnapshot | null>(null);
  const [loading, setLoading] = useState(enabled);
  const [error, setError] = useState<string | null>(null);
  const readerRef = useRef<(() => Promise<void>) | null>(null);

  useEffect(() => {
    readerRef.current = null;
    setSnapshot(null);
    setError(null);
    setLoading(enabled);
    const read = port?.residentSnapshot?.bind(port);
    if (!enabled || chatId === null || read === undefined) {
      setLoading(false);
      return;
    }
    let current = true;
    let inFlight = false;
    const load = async (): Promise<void> => {
      if (inFlight) return;
      inFlight = true;
      try {
        const next = await read(chatId);
        if (!current || next.resident.chatId !== chatId) return;
        setSnapshot(next);
        setError(null);
      } catch (failure) {
        if (current)
          setError(
            failure instanceof Error ? failure.message : String(failure),
          );
      } finally {
        inFlight = false;
        if (current) setLoading(false);
      }
    };
    readerRef.current = load;
    void load();
    const timer = window.setInterval(() => void load(), pollIntervalMs);
    return () => {
      current = false;
      readerRef.current = null;
      window.clearInterval(timer);
    };
  }, [chatId, enabled, pollIntervalMs, port]);

  const refresh = useCallback(async (): Promise<void> => {
    await readerRef.current?.();
  }, []);

  return { snapshot, loading, error, refresh };
}
