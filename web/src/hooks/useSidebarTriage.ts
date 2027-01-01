import { useCallback, useEffect, useState, useSyncExternalStore } from "react";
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

export interface SessionPinActions {
  getSnapshot(): ReadonlyMap<string, OptimisticTriage>;
  subscribe(listener: () => void): () => void;
  confirmRead(sessions: readonly SessionResponse[], started: number): void;
  pin(id: string, pinned: boolean): Promise<{ ok: boolean; skipped: boolean }>;
  hide(id: string, hidden: boolean): Promise<SessionResponse | null>;
}

/** One owner per dashboard, independent of which action menu is mounted. */
export function createSessionPinActions(): SessionPinActions {
  let pending = new Map<string, OptimisticTriage>();
  // The PATCH receipt arms confirmation without changing the rendered pin snapshot.
  const readAfter = new WeakMap<OptimisticTriage, number>();
  const listeners = new Set<() => void>();
  const writes = new Map<string, Promise<SessionResponse | null>>();

  function publish(next: Map<string, OptimisticTriage>) {
    pending = next;
    for (const listener of listeners) listener();
  }

  function clear(id: string, intent: OptimisticTriage | undefined) {
    if (!intent || pending.get(id) !== intent) return;
    const next = new Map(pending);
    next.delete(id);
    publish(next);
  }

  // Pin clears Hide and Hide clears Pin. Send both in intent order per Session.
  async function write(id: string, send: () => Promise<SessionResponse | null>) {
    const previous = writes.get(id);
    const writing = previous ? previous.then(send) : send();
    writes.set(id, writing);
    try {
      return await writing;
    } finally {
      if (writes.get(id) === writing) writes.delete(id);
    }
  }

  return {
    getSnapshot: () => pending,
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    confirmRead(sessions: readonly SessionResponse[], started) {
      if (pending.size === 0) return;
      let next: Map<string, OptimisticTriage> | undefined;
      for (const row of sessions) {
        const intent = pending.get(row.id);
        // The first admitted read after the receipt may already reflect another Client's write.
        if (intent && started > (readAfter.get(intent) ?? Infinity)) {
          next ??= new Map(pending);
          next.delete(row.id);
        }
      }
      if (next) publish(next);
    },
    async pin(id: string, pinned: boolean) {
      reportFeatureUse("pin_toggle");
      const intent = withOverride(undefined, { sessionId: id, pinned });
      publish(new Map(pending).set(id, intent));
      const row = await write(id, () => setSessionPin(id, pinned));
      const superseded = pending.get(id) !== intent;
      if (row) readAfter.set(intent, sessionReadWatermark());
      else clear(id, intent);
      return { ok: row !== null, skipped: superseded };
    },
    async hide(id: string, hidden: boolean) {
      const pinBefore = pending.get(id);
      const row = await write(id, () => setSessionHidden(id, hidden));
      if (row && hidden) clear(id, pinBefore);
      return row;
    },
  };
}

export function useSidebarTriage(
  workspaces: readonly Workspace[],
  subscribeToReads?: SessionReadSubscribe,
  sharedPins?: SessionPinActions,
) {
  const [localPins] = useState(() => sharedPins ?? createSessionPinActions());
  const pins = sharedPins ?? localPins;
  const pendingPins = useSyncExternalStore(pins.subscribe, pins.getSnapshot);
  const [overlay, setOverlay] = useState<Map<string, OptimisticTriage>>(() => new Map());
  const reconcileRead = useCallback(
    (sessions: readonly SessionResponse[], started: number) => {
      setOverlay((prev) => reconcileSessionRead(prev, sessions));
      if (!sharedPins) pins.confirmRead(sessions, started);
    },
    [pins, sharedPins],
  );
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
    (workspace: Workspace): RowOptimistic => optimisticForRow(overlay, workspace, pendingPins),
    [overlay, pendingPins],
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

  const pin = useCallback(
    async (ws: Workspace, pinned: boolean): Promise<TriageResult> => {
      const id = ws.sessions[0]?.id;
      if (!id) return { workspaceId: ws.id, ok: false, skipped: true };
      return { workspaceId: ws.id, ...(await pins.pin(id, pinned)) };
    },
    [pins],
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
      void pins.hide(s.id, hidden).then((row) => {
        if (row == null) reportError(hidden ? "Failed to hide session" : "Failed to unhide session");
      });
    },
    [groupHiddenToggle, pins],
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
