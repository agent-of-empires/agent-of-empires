import { useCallback, useEffect, useRef, useState } from "react";
import { sessionReadWatermark, type SessionReadSubscribe } from "./useSessions";

import {
  reclaimSessionOwnership,
  setGroupHidden,
  setSessionArchive,
  setSessionHidden,
  setSessionIgnored,
  setSessionPin,
  setSessionSnooze,
  setSessionUnread,
} from "../lib/api";
import { reportFeatureUse, type FeatureUse } from "../lib/featureUse";
import { reportError } from "../lib/toastBus";
import {
  makeOptimisticSnoozedUntil,
  optimisticForRow,
  optimisticKey,
  reconcileOptimistic,
  reconcileSessionRead,
  withOverride,
  type OptimisticTriage,
  type RowOptimistic,
} from "../lib/sidebarOptimistic";
import type { SessionResponse, Workspace } from "../lib/types";

export interface TriageResult {
  workspaceId: string;
  ok: boolean;
  skipped?: boolean;
}

function reportFailure(result: TriageResult, message: string): void {
  if (!result.ok && !result.skipped) reportError(message);
}

export function useSidebarTriage(workspaces: readonly Workspace[], subscribeToReads?: SessionReadSubscribe) {
  const [overlay, setOverlay] = useState<Map<string, OptimisticTriage>>(() => new Map());
  const reconcileRead = useCallback((sessions: readonly SessionResponse[], started: number) => {
    setOverlay((prev) => reconcileSessionRead(prev, sessions, started));
  }, []);
  useEffect(() => {
    if (!subscribeToReads) return;
    const unsubscribe = subscribeToReads(reconcileRead);
    return unsubscribe;
  }, [subscribeToReads, reconcileRead]);
  const [trackedWorkspaces, setTrackedWorkspaces] = useState(workspaces);
  if (workspaces !== trackedWorkspaces) {
    setTrackedWorkspaces(workspaces);
    setOverlay((prev) => reconcileOptimistic(prev, workspaces));
  }

  // One entry per target session: two rows of one workspace can have actions pending at once.
  const setOverride = useCallback((workspaceId: string, sessionId: string, patch: Partial<OptimisticTriage>) => {
    setOverlay((prev) => {
      const key = optimisticKey(workspaceId, sessionId);
      const next = new Map(prev);
      next.set(key, withOverride(prev.get(key), { ...patch, sessionId }));
      return next;
    });
  }, []);

  const optimisticFor = useCallback(
    (workspace: Workspace): RowOptimistic => optimisticForRow(overlay, workspace),
    [overlay],
  );

  const triage = useCallback(
    async (
      feature: FeatureUse,
      ws: Workspace,
      optimistic: Partial<OptimisticTriage>,
      revert: Partial<OptimisticTriage>,
      call: (sessionId: string) => Promise<unknown>,
    ): Promise<TriageResult> => {
      const sessionId = ws.sessions[0]?.id;
      if (!sessionId) return { workspaceId: ws.id, ok: false, skipped: true };
      reportFeatureUse(feature);
      setOverride(ws.id, sessionId, optimistic);
      if (await call(sessionId)) return { workspaceId: ws.id, ok: true };
      setOverride(ws.id, sessionId, revert);
      return { workspaceId: ws.id, ok: false };
    },
    [setOverride],
  );

  // Pin actions per Session, so a Hide can tell whether one came after it.
  const pinActions = useRef(new Map<string, number>());
  const pinVisibilityWrites = useRef(new Map<string, Promise<SessionResponse | null>>());
  // Pin clears Hide and Hide clears Pin, so both writes use the same per-Session queue.
  const writePinOrVisibility = useCallback(async (id: string, send: () => Promise<SessionResponse | null>) => {
    const queue = pinVisibilityWrites.current;
    const previous = queue.get(id);
    const writing = previous ? previous.then(send) : send();
    queue.set(id, writing);
    try {
      return await writing;
    } finally {
      if (queue.get(id) === writing) queue.delete(id);
    }
  }, []);

  const pin = useCallback(
    async (ws: Workspace, pinned: boolean): Promise<TriageResult> => {
      const id = ws.sessions[0]?.id;
      if (!id) return { workspaceId: ws.id, ok: false, skipped: true };
      reportFeatureUse("pin_toggle");
      const action = (pinActions.current.get(id) ?? 0) + 1;
      pinActions.current.set(id, action);
      const pinWrite = { readAfter: Infinity };
      setOverride(ws.id, id, { pinned, pinWrite });
      const row = await writePinOrVisibility(id, () => setSessionPin(id, pinned));
      const key = optimisticKey(ws.id, id);
      const readAfter = sessionReadWatermark();
      setOverlay((prev) => {
        const held = prev.get(key);
        if (held?.pinWrite !== pinWrite) return prev;
        const next = new Map(prev);
        next.set(
          key,
          withOverride(held, row ? { pinWrite: subscribeToReads ? { readAfter } : undefined } : { pinned: null }),
        );
        return next;
      });
      return { workspaceId: ws.id, ok: row !== null, skipped: pinActions.current.get(id) !== action };
    },
    [setOverride, subscribeToReads, writePinOrVisibility],
  );

  const archive = useCallback(
    (ws: Workspace, archived: boolean) =>
      triage("archive_toggle", ws, { archived }, { archived: null }, (id) => setSessionArchive(id, archived)),
    [triage],
  );

  const snooze = useCallback(
    (ws: Workspace, minutes: number | null) =>
      triage(
        "snooze_toggle",
        ws,
        { snoozedUntil: minutes == null ? null : makeOptimisticSnoozedUntil(minutes) },
        { snoozedUntil: undefined },
        (id) => setSessionSnooze(id, minutes),
      ),
    [triage],
  );

  const unread = useCallback(
    (ws: Workspace, markUnread: boolean) =>
      triage("unread_toggle", ws, { unread: markUnread }, { unread: null }, (id) => setSessionUnread(id, markUnread)),
    [triage],
  );

  const ignoreToggle = useCallback((sessionId: string, ignored: boolean) => {
    void setSessionIgnored(sessionId, ignored).then((row) => {
      if (row == null) reportError(ignored ? "Failed to ignore session" : "Failed to unignore session");
    });
  }, []);

  /** Each profile keeps its own Group of that path, so a header spanning profiles hides each. */
  const groupHiddenToggle = useCallback((path: string, profiles: readonly string[], hidden: boolean) => {
    void Promise.all([...new Set(profiles)].map((p) => setGroupHidden(p, path, hidden))).then((oks) => {
      if (oks.includes(false)) reportError(hidden ? "Failed to hide group" : "Failed to unhide group");
    });
  }, []);

  /** A Session hidden only by its Group unhides the Group. */
  const hideToggle = useCallback(
    (s: SessionResponse) => {
      if (s.hidden_at == null && s.hidden_group != null) {
        groupHiddenToggle(s.hidden_group, [s.profile], false);
        return;
      }
      const hidden = s.hidden_at == null;
      const pinsBefore = pinActions.current.get(s.id);
      void writePinOrVisibility(s.id, () => setSessionHidden(s.id, hidden)).then((row) => {
        if (row == null) reportError(hidden ? "Failed to hide session" : "Failed to unhide session");
        // Hide clears the pin on the Daemon, so no poll would confirm a pin still pending here.
        else if (hidden && pinActions.current.get(s.id) === pinsBefore)
          setOverlay(
            (prev) =>
              new Map([...prev].map(([k, o]) => [k, o.sessionId === s.id ? withOverride(o, { pinned: null }) : o])),
          );
      });
    },
    [groupHiddenToggle, writePinOrVisibility],
  );

  const reclaimOwnership = useCallback((sessionId: string) => {
    void reclaimSessionOwnership(sessionId).then((row) => {
      if (row == null) reportError("Failed to take ownership");
    });
  }, []);

  const pinToggle = useCallback(
    (ws: Workspace, pinned: boolean) => {
      void pin(ws, pinned).then((r) => reportFailure(r, pinned ? "Failed to pin session" : "Failed to unpin session"));
    },
    [pin],
  );

  const archiveToggle = useCallback(
    (ws: Workspace, archived: boolean) => {
      void archive(ws, archived).then((r) =>
        reportFailure(r, archived ? "Failed to archive session" : "Failed to unarchive session"),
      );
    },
    [archive],
  );

  const snoozeOne = useCallback(
    (ws: Workspace, minutes: number | null) => {
      void snooze(ws, minutes).then((r) =>
        reportFailure(r, minutes == null ? "Failed to unsnooze session" : "Failed to snooze session"),
      );
    },
    [snooze],
  );

  const unreadToggle = useCallback(
    (ws: Workspace, markUnread: boolean) => {
      void unread(ws, markUnread).then((r) =>
        reportFailure(r, markUnread ? "Failed to mark unread" : "Failed to mark read"),
      );
    },
    [unread],
  );

  // Serial: each PATCH rewrites the profile's session list, so concurrent calls would race.
  const runBulk = useCallback(async (wss: readonly Workspace[], action: (ws: Workspace) => Promise<TriageResult>) => {
    const results: TriageResult[] = [];
    for (const ws of wss) results.push(await action(ws));
    return results;
  }, []);

  const bulkPin = useCallback(
    (wss: readonly Workspace[], pinned: boolean) => runBulk(wss, (ws) => pin(ws, pinned)),
    [runBulk, pin],
  );
  const bulkArchive = useCallback(
    (wss: readonly Workspace[], archived: boolean) => runBulk(wss, (ws) => archive(ws, archived)),
    [runBulk, archive],
  );
  const bulkSnooze = useCallback(
    (wss: readonly Workspace[], minutes: number | null) => runBulk(wss, (ws) => snooze(ws, minutes)),
    [runBulk, snooze],
  );

  return {
    optimisticFor,
    pinToggle,
    archiveToggle,
    snooze: snoozeOne,
    unreadToggle,
    ignoreToggle,
    hideToggle,
    groupHiddenToggle,
    reclaimOwnership,
    bulkPin,
    bulkArchive,
    bulkSnooze,
  };
}
