import { useEffect, useRef } from "react";
import { fetchAllSessions } from "../lib/api";
import { sweepOrphanDrafts } from "../lib/acpDrafts";
import { sweepOrphanComments } from "../components/diff/comments/storage";
import { sweepOrphanPaneLayouts } from "../lib/paneLayout";
import { sweepOrphanDiffScopes } from "../lib/diffScope";
import { sweepOrphanComposeDrafts } from "../lib/terminalComposeDrafts";
import { sweepOrphanAcpState } from "./acpSession/stateCache";
import type { SessionResponse } from "../lib/types";

/**
 * Once the first list settles, drops Structured view and Compose drafts, Structured view state (transcript cache,
 * scroll position, queued prompts, Not sent and Not confirmed rows), diff comments (#1358, #1842) and pane layouts of
 * sessions deleted elsewhere, and empty keys written before the empty-removal fix.
 *
 * The list omits the trash, but a trashed session still owns its drafts, comments and layout. When the trash is not
 * empty the ids therefore come from one complete `state=all` snapshot: two scoped reads could straddle a
 * restore and miss the session in both. A failed read skips the sweep. The locally known ids are added after
 * that read, so a session created meanwhile is not swept. A failed first session list settles as loaded with no
 * sessions, so `error` holds the sweep back. So does `incomplete`: the list may omit sessions the Daemon couldn't read.
 * Either one arising during that read skips the sweep, since a session newer than the read may be in neither.
 */
export function useOrphanSweep(
  sessions: SessionResponse[],
  sessionsLoaded: boolean,
  error: boolean,
  incomplete: boolean,
  trashedCount: number,
) {
  const swept = useRef(false);
  const latest = useRef({ sessions, good: !error && !incomplete });
  useEffect(() => {
    latest.current = { sessions, good: !error && !incomplete };
  }, [sessions, error, incomplete]);
  useEffect(() => {
    /* eslint-disable react-you-might-not-need-an-effect/no-event-handler -- one-shot when the first list settles */
    if (swept.current || !sessionsLoaded || error || incomplete) return;
    swept.current = true;
    const hasTrash = trashedCount > 0;
    void (async () => {
      const inventory: string[] = [];
      if (hasTrash) {
        const all = await fetchAllSessions();
        if (!all || all.incomplete) return;
        inventory.push(...all.sessions.map((s) => s.id));
      }
      if (!latest.current.good) return;
      const ids = new Set([...latest.current.sessions.map((s) => s.id), ...inventory]);
      sweepOrphanDrafts(ids);
      sweepOrphanComments(ids);
      sweepOrphanPaneLayouts(ids);
      sweepOrphanDiffScopes(ids);
      sweepOrphanComposeDrafts(ids);
      sweepOrphanAcpState(ids);
    })();
    /* eslint-enable react-you-might-not-need-an-effect/no-event-handler */
  }, [sessionsLoaded, error, incomplete, sessions, trashedCount]);
}
