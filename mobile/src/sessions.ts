export type ServerState =
  | { kind: "connecting" }
  | { kind: "sign-in" }
  | { kind: "unreachable" }
  /** `waiting`: how many sessions need an answer. */
  | { kind: "ready"; waiting: number };

/** The dashboard's `isDismissed` and Hidden rows (web/src/lib/sidebarSort.ts) ask to be left alone. */
const isQuiet = (s: Record<string, unknown>) =>
  s.archived_at != null || s.ignored_at != null || s.snoozed_until != null || s.trashed_at != null || s.hidden === true;

/** Counts in a `GET /api/sessions` body, or null when it is not one. */
export function countWaiting(body: unknown): number | null {
  const sessions = (body as { sessions?: unknown } | null)?.sessions;
  if (!Array.isArray(sessions)) return null;
  return sessions.filter((s: Record<string, unknown> | null) => s?.status === "Waiting" && !isQuiet(s)).length;
}

/** The second line of a server in the list. */
export function describe(state: ServerState, origin: string): { text: string; attention: boolean } {
  switch (state.kind) {
    case "connecting":
      return { text: "Connecting", attention: false };
    case "sign-in":
      return { text: "Sign in", attention: true };
    case "unreachable":
      return { text: "Can't reach it", attention: false };
    case "ready":
      return state.waiting > 0
        ? { text: `${state.waiting} ${state.waiting === 1 ? "needs" : "need"} you`, attention: true }
        : { text: new URL(origin).host, attention: false };
  }
}
