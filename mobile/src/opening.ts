import type { ServerState } from "./sessions.ts";

/** How far a server's page has come, and whether it has its own button for the list of servers. */
export type Shell =
  /** Nothing of it is there. */
  | "loading"
  /** Its document runs, but the dashboard has not said anything about a button. */
  | "started"
  | "switcher"
  /** No dashboard, a proxy's sign-in for example. */
  | "other";

/** From when a wait gets a sign: a shorter one is over before anyone has read it. */
export const SIGN_AFTER_MS = 1000;
/** Then the app's own row shows, and the page as it is, once anything of it is there. */
export const COVER_LIMIT_MS = 4000;

/**
 * What the app shows for the page in front. Its own row stands above a page without a button, and moves that page down,
 * so it waits until that is known. `had`: this server's dashboard had a button before.
 */
export function openingView(
  shell: Shell = "loading",
  state: ServerState["kind"] = "connecting",
  had: boolean,
  late: boolean,
): { opening: boolean; row: boolean; cover: boolean } {
  const unsaid = shell === "loading" || shell === "started";
  // The list of sessions can come before the button.
  const opening = unsaid && (state === "connecting" || (state === "ready" && had));
  return {
    opening,
    row: state === "sign-in" || (shell !== "switcher" && (!opening || late)),
    cover: opening && (!late || shell === "loading"),
  };
}

export function readStoredOrigins(json: string | null): string[] {
  try {
    const data: unknown = JSON.parse(json ?? "[]");
    return Array.isArray(data) ? data.filter((origin) => typeof origin === "string") : [];
  } catch {
    return [];
  }
}

/** Whether someone has opened the app since it started. iOS can start it in the background and stay there. */
export const wasOpened = (before: boolean, state: string | null | undefined) => before || state !== "background";
