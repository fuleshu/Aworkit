import { useEffect, useRef } from "react";
import {
  residentNoticeState,
  residentTransitionNotice,
  type ResidentNoticeState,
  type ResidentSnapshot,
} from "./resident";

/** Raises one operating-system notification through the presentation adapter. */
export type ResidentNotifier = (title: string, body: string) => void;

/**
 * Announces the one Resident transition a user needs to hear about.
 *
 * The 2 s poll hands back a new snapshot object every tick, so the notice is
 * decided from a comparison of state and pause reason, never from the arrival
 * of a read. A first read is not a transition, and a pause the user asked for
 * is not news; an unattended Resident that stops itself is.
 */
export function useResidentNotifications(
  snapshot: ResidentSnapshot | null,
  notify?: ResidentNotifier,
): void {
  const previous = useRef<ResidentNoticeState | null>(null);
  const notifyRef = useRef(notify);
  notifyRef.current = notify;
  useEffect(() => {
    if (snapshot === null) {
      previous.current = null;
      return;
    }
    const before = previous.current;
    previous.current = residentNoticeState(snapshot);
    const notice = residentTransitionNotice(before, snapshot);
    if (notice !== null) notifyRef.current?.(notice.title, notice.body);
  }, [snapshot]);
}
