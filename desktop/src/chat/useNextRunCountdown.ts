import { useEffect, useState } from "react";
import {
  nextResidentRun,
  residentRunCue,
  type ResidentRunCue,
  type ResidentSnapshot,
} from "./resident";

/**
 * The live next-run countdown of one Resident header.
 *
 * The boundary comes from the snapshot's earliest enabled interval source, so
 * there is no second timer model in the UI: the core owns when a pass is due,
 * and this hook only re-renders the same timestamp as time passes. It ticks
 * once per second, only while the workspace is selected and the document is
 * visible, and it stops on unmount or when the boundary disappears.
 */
export function useNextRunCountdown(
  snapshot: ResidentSnapshot | null,
  visible = true,
): ResidentRunCue {
  const documentVisible = useDocumentVisible();
  const dueAt = snapshot === null ? null : nextResidentRun(snapshot.sources);
  const [now, setNow] = useState(() => Date.now());

  useEffect(() => {
    // A new boundary, or becoming visible again, is rendered immediately
    // instead of waiting up to a second for the first tick.
    setNow(Date.now());
    if (!visible || !documentVisible || dueAt === null) return;
    const timer = window.setInterval(() => setNow(Date.now()), 1_000);
    return () => window.clearInterval(timer);
  }, [dueAt, visible, documentVisible]);

  if (snapshot === null)
    return {
      label: "",
      short: "",
      title: "Resident state is still loading",
    };
  return residentRunCue(snapshot.resident.state, dueAt, now);
}

/** Whether the doc is visible; `prerender` counts as visible, never hidden. */
function useDocumentVisible(): boolean {
  const [visible, setVisible] = useState(
    () => document.visibilityState !== "hidden",
  );
  useEffect(() => {
    const update = () => setVisible(document.visibilityState !== "hidden");
    document.addEventListener("visibilitychange", update);
    return () => document.removeEventListener("visibilitychange", update);
  }, []);
  return visible;
}
