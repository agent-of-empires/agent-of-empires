import { useEffect, useRef } from "react";
import { fetchAllSessions } from "../lib/api";
import { storedDraftSessionIds, sweepOrphanDrafts } from "../lib/acpDrafts";
import { storedCommentSessionIds, sweepOrphanComments } from "../components/diff/comments/storage";
import { storedLayoutSessionIds, sweepOrphanPaneLayouts } from "../lib/paneLayout";
import { storedDiffScopeSessionIds, sweepOrphanDiffScopes } from "../lib/diffScope";
import { storedComposeDraftSessionIds, sweepOrphanComposeDrafts } from "../lib/terminalComposeDrafts";
import { storedAcpSessionIds, sweepOrphanAcpState } from "./acpSession/stateCache";
import {
  storedMobileOptionBaselineSessionIds,
  sweepMobileOptionBaselines,
} from "../components/acp/mobileComposerOptions";
import type { SessionResponse } from "../lib/types";

const storedSessionIds = () =>
  new Set([
    ...storedDraftSessionIds(),
    ...storedCommentSessionIds(),
    ...storedLayoutSessionIds(),
    ...storedDiffScopeSessionIds(),
    ...storedComposeDraftSessionIds(),
    ...storedAcpSessionIds(),
    ...storedMobileOptionBaselineSessionIds(),
  ]);

let storedBeforeList: ReadonlySet<string> | null = null;

/** Records which Sessions this browser holds state for. Call it before the first session list is requested: the sweep
 *  removes only those, so a Session another tab creates after the list was built keeps its state. */
export function recordStoredSessions(): void {
  storedBeforeList = storedSessionIds();
}

/**
 * Once the first list settles, drops Structured view and Compose drafts, Structured view state (transcript cache,
 * scroll position, queued prompts, Not sent and Not confirmed rows), diff comments (#1358, #1842) and pane layouts of
 * sessions deleted elsewhere, and empty keys written before the empty-removal fix. Only Sessions recorded by
 * `recordStoredSessions` are candidates.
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
      const listed = [...latest.current.sessions.map((s) => s.id), ...inventory];
      // Kept: listed, or first stored after the record (all of them if it was never taken).
      const ids = new Set([...listed, ...[...storedSessionIds()].filter((id) => !storedBeforeList?.has(id))]);
      sweepOrphanDrafts(ids);
      sweepOrphanComments(ids);
      sweepOrphanPaneLayouts(ids);
      sweepOrphanDiffScopes(ids);
      sweepOrphanComposeDrafts(ids);
      sweepOrphanAcpState(ids);
      sweepMobileOptionBaselines(ids);
    })();
    /* eslint-enable react-you-might-not-need-an-effect/no-event-handler */
  }, [sessionsLoaded, error, incomplete, sessions, trashedCount]);
}
