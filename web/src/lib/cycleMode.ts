import { Repeat } from "lucide-react";
import type { OverflowItem } from "../components/OverflowMenu";
import type { SessionResponse } from "./types";
import { dispatchTerminalKeys } from "./terminalKeys";

const SHIFT_TAB = "\x1b[Z";

/**
 * The ⋯ menu's Cycle mode: one Shift+Tab per tap to a terminal Session's live agent, kept open for the next tap.
 * The current mode shows when the Daemon read the agent's mode line. A sent tap shows as pending until a newer mode
 * arrives (`pending`), so a stale mode doesn't invite another tap.
 */
export function cycleModeItem(
  session: Pick<SessionResponse, "id" | "view" | "status" | "agent_mode">,
  { pending = false, onSent }: { pending?: boolean; onSent?: () => void } = {},
): OverflowItem | undefined {
  if (session.view === "structured") return undefined;
  if (session.status !== "Running" && session.status !== "Waiting" && session.status !== "Idle") return undefined;
  const mode = session.agent_mode?.replace(/\s+on$/, "");
  return {
    label: "Cycle mode",
    id: `cycle-mode:${session.id}`,
    icon: Repeat,
    detail: pending ? "Now: switching…" : mode ? `Now: ${mode} · same as Shift+Tab` : undefined,
    // The hint is for the eye; a pending line isn't news.
    spoken: pending ? null : mode ? `Now: ${mode}` : undefined,
    keepOpen: true,
    // Shown when no mode line is read: an agent without one, or a screen the Daemon isn't reading.
    detailClearedText: "Cycle mode: current mode not shown",
    onClick: () => {
      const note = dispatchTerminalKeys(session.id, SHIFT_TAB);
      if (!note) onSent?.();
      return note;
    },
  };
}
