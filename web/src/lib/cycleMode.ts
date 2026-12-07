import { Repeat } from "lucide-react";
import type { OverflowItem } from "../components/OverflowMenu";
import type { SessionResponse } from "./types";
import { dispatchTerminalKeys } from "./terminalKeys";

const SHIFT_TAB = "\x1b[Z";

/**
 * The ⋯ menu's Cycle mode: one Shift+Tab per tap to a terminal Session's live agent, kept open for the next tap.
 * The current mode shows only when the agent's mode line was read; Claude's default mode draws none.
 */
export function cycleModeItem(
  session: Pick<SessionResponse, "id" | "view" | "status" | "agent_mode">,
): OverflowItem | undefined {
  if (session.view === "structured") return undefined;
  if (session.status !== "Running" && session.status !== "Waiting" && session.status !== "Idle") return undefined;
  const mode = session.agent_mode?.replace(/\s+on$/, "");
  return {
    label: "Cycle mode",
    id: `cycle-mode:${session.id}`,
    icon: Repeat,
    detail: mode ? `Now: ${mode} · same as Shift+Tab` : undefined,
    keepOpen: true,
    // AoE can't read a mode the Agent draws no line for, which includes Claude Code's default mode.
    detailClearedText: "Cycle mode: current mode not shown",
    onClick: () => dispatchTerminalKeys(session.id, SHIFT_TAB),
  };
}
