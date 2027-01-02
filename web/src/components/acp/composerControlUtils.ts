// Non-component helpers shared by the desktop composer controls and the phone chips/sheets.

import type { AcpState } from "../../lib/acpTypes";
import { LIGHT_TINT } from "../../lib/surfaces";

/** Mode chips tinted by id so destructive modes stand out. */
const MODE_TONES: [RegExp, { chip: string; dot: string }][] = [
  [
    /bypass|yolo/i,
    {
      chip: `border-rose-700/50 bg-rose-950/30 text-rose-300 hover:border-rose-700 ${LIGHT_TINT.error}`,
      dot: "border-rose-700 bg-rose-500",
    },
  ],
  [
    /accept/i,
    {
      chip: `border-amber-700/50 bg-amber-950/30 text-amber-300 hover:border-amber-700 ${LIGHT_TINT.warning}`,
      dot: "border-amber-700 bg-amber-500",
    },
  ],
  [
    /plan/i,
    {
      chip: `border-cyan-800/50 bg-cyan-950/30 text-cyan-300 hover:border-cyan-700 ${LIGHT_TINT.cyan}`,
      dot: "border-cyan-700 bg-cyan-500",
    },
  ],
];
const DEFAULT_MODE_TONE = {
  chip: "border-surface-700 bg-surface-800 text-text-secondary hover:border-surface-600",
  dot: "border-surface-600 bg-surface-500",
};

export function modeTone(id: string) {
  return MODE_TONES.find(([re]) => re.test(id))?.[1] ?? DEFAULT_MODE_TONE;
}

/** Legacy `session/set_mode`; success arrives as a CurrentModeChanged broadcast. */
export async function postLegacyMode(sessionId: string, id: string): Promise<void> {
  try {
    await fetch(`/api/sessions/${encodeURIComponent(sessionId)}/acp/mode`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ mode_id: id }),
    });
  } catch {
    // On failure the UI simply stays on the current mode.
  }
}

/** The tooltip and accessible explanation for an agent-reported auth identity. */
export function authStatusExplanation(authStatus: NonNullable<AcpState["authStatus"]>): string {
  const details = [
    authStatus.detail,
    authStatus.account?.email,
    authStatus.account?.organization,
    authStatus.account?.plan,
  ].filter((d): d is string => !!d);
  const loggedOut = authStatus.kind === "none";
  return loggedOut
    ? `The agent reports it is not logged in. Prompts will fail until you authenticate.${details.length ? ` ${details.join(" · ")}` : ""}`
    : `This session runs under ${authStatus.label}.${details.length ? ` ${details.join(" · ")}` : ""} Reported by the agent; it does not confirm the credentials are still valid.`;
}
