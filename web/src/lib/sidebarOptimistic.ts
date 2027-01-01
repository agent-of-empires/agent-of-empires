import type { SessionResponse, Workspace } from "./types";
import { resolveEffectiveSnoozedUntil, snoozeTimestampCloseEnough } from "./sidebarSort";

/** Wall-clock target for an optimistic snooze: `Date.now() + minutes *
 *  60_000` as an RFC3339 ISO string. Sits outside any component so the
 *  `Date.now()` call doesn't trip `react-hooks/purity`; the event handler
 *  that calls it is itself a closure, not a render. The exact value is
 *  throwaway (the server's response on the next poll is the source of
 *  truth), so a few ms of jitter is harmless. See #1581. */
export function makeOptimisticSnoozedUntil(minutes: number): string {
  return new Date(Date.now() + minutes * 60_000).toISOString();
}

/** Optimistic triage override for one row. `null` falls through to the server value; for `snoozedUntil`, `undefined` falls through and `null` means unsnoozed. */
export interface OptimisticTriage {
  pinned: boolean | null;
  /** Identity of the pin write and the last read already started when it settled. */
  pinWrite?: { readAfter: number };
  archived: boolean | null;
  /** The session every override here was issued for; only the rows that show it render the entry. */
  sessionId: string | null;
  snoozedUntil: string | null | undefined;
  unread: boolean | null;
}

/** Frozen singleton so rows without an override share one identity and memoized rows don't re-render. */
export const EMPTY_OPTIMISTIC: OptimisticTriage = Object.freeze({
  pinned: null,
  archived: null,
  sessionId: null,
  snoozedUntil: undefined,
  unread: null,
});

/** The same aggregates the row renders with: any-session pin/archive, first session's snooze. */
export function serverTriageOf(ws: Workspace): {
  isPinned: boolean;
  isArchived: boolean;
  snoozedUntil: string | null;
  unread: boolean;
} {
  return {
    isPinned: ws.sessions.some((s) => s.pinned_at != null),
    isArchived: ws.sessions.some((s) => s.archived_at != null),
    snoozedUntil: ws.sessions.find((s) => s.snoozed_until)?.snoozed_until ?? null,
    unread: ws.sessions.some((s) => s.unread === true),
  };
}

export function effectivePinnedOf(optimistic: OptimisticTriage, serverPinned: boolean): boolean {
  return optimistic.pinned ?? serverPinned;
}

export function effectiveArchivedOf(optimistic: OptimisticTriage, serverArchived: boolean): boolean {
  return optimistic.archived ?? serverArchived;
}

export function effectiveSnoozedUntilOf(
  optimistic: OptimisticTriage,
  serverSnoozedUntil: string | null | undefined,
): string | null | undefined {
  return resolveEffectiveSnoozedUntil(optimistic.snoozedUntil, serverSnoozedUntil);
}

export function effectiveUnreadOf(optimistic: OptimisticTriage, serverUnread: boolean): boolean {
  return optimistic.unread ?? serverUnread;
}

/** Overlay keys pair a workspace with the session its pending action targets; ids contain no separator. */
const KEY_SEP = "\u0000";

export function optimisticKey(workspaceId: string, sessionId: string | null): string {
  return `${workspaceId}${KEY_SEP}${sessionId ?? ""}`;
}

/** A row's pending overrides: the aggregate it renders, plus each target session's own entry when several apply. */
export interface RowOptimistic extends OptimisticTriage {
  /** Keyed by target session id; absent while only one session of the row has a pending action. */
  bySession?: ReadonlyMap<string, OptimisticTriage>;
}

/** The overrides a row may render: a pending action belongs only to the session it was issued for. */
export function optimisticForRow(map: ReadonlyMap<string, OptimisticTriage>, workspace: Workspace): RowOptimistic {
  const untargeted = map.get(optimisticKey(workspace.id, null));
  if (untargeted) return untargeted;
  const bySession = new Map<string, OptimisticTriage>();
  for (const session of workspace.sessions) {
    const override = map.get(optimisticKey(workspace.id, session.id));
    if (override) bySession.set(session.id, override);
  }
  if (bySession.size === 0) return EMPTY_OPTIMISTIC;
  // Keep the stored entry as the row's identity while it is the only one pending.
  if (bySession.size === 1) return bySession.values().next().value!;
  return { ...mergeTriage([...bySession.values()]), bySession };
}

/** A row renders as one aggregate: a pending archive, pin or unread on any target shows on the combined row. */
function mergeTriage(entries: readonly OptimisticTriage[]): OptimisticTriage {
  const tri = (of: (e: OptimisticTriage) => boolean | null) =>
    entries.some((e) => of(e) === true) ? true : entries.some((e) => of(e) === false) ? false : null;
  return {
    pinned: tri((e) => e.pinned),
    archived: tri((e) => e.archived),
    sessionId: null,
    snoozedUntil:
      entries.find((e) => e.snoozedUntil != null)?.snoozedUntil ??
      entries.find((e) => e.snoozedUntil !== undefined)?.snoozedUntil ??
      undefined,
    unread: tri((e) => e.unread),
  };
}

/** A boolean clears once it matches the server; a snooze clears when both are unsnoozed or the deadlines are close enough. */
function fieldCaughtUp<T>(override: T | null, server: T): boolean {
  return override !== null && override === server;
}

function snoozeCaughtUp(override: string | null | undefined, server: string | null): boolean {
  if (override === undefined) return false;
  if (override === null) return server == null;
  return server != null && snoozeTimestampCloseEnough(override, server);
}

function reconcileOverride(
  override: OptimisticTriage,
  serverPinned: boolean,
  serverArchived: boolean,
  serverSnoozedUntil: string | null,
  serverUnread: boolean,
  readStarted = 0,
): OptimisticTriage | null {
  const canConfirmPin = !override.pinWrite || readStarted > override.pinWrite.readAfter;
  const pinned = canConfirmPin && fieldCaughtUp(override.pinned, serverPinned) ? null : override.pinned;
  const archived = fieldCaughtUp(override.archived, serverArchived) ? null : override.archived;
  const snoozedUntil = snoozeCaughtUp(override.snoozedUntil, serverSnoozedUntil) ? undefined : override.snoozedUntil;
  const unread = fieldCaughtUp(override.unread, serverUnread) ? null : override.unread;
  if (pinned === null && archived === null && snoozedUntil === undefined && unread === null) return null;
  if (
    pinned === override.pinned &&
    archived === override.archived &&
    snoozedUntil === override.snoozedUntil &&
    unread === override.unread
  )
    return override;
  return withOverride(override, { pinned, archived, snoozedUntil, unread });
}

/** A read can confirm an override even when it leaves the rendered snapshot unchanged. */
export function reconcileSessionRead(
  map: Map<string, OptimisticTriage>,
  sessions: readonly SessionResponse[],
  started: number,
): Map<string, OptimisticTriage> {
  if (map.size === 0) return map;
  const byId = new Map(sessions.map((s) => [s.id, s]));
  let next: Map<string, OptimisticTriage> | undefined;
  for (const [key, override] of map) {
    const row = override.sessionId == null ? undefined : byId.get(override.sessionId);
    if (!row) continue;
    const reconciled = reconcileOverride(
      override,
      row.pinned_at != null,
      row.archived_at != null,
      row.snoozed_until ?? null,
      row.unread === true,
      started,
    );
    if (reconciled === override) continue;
    next ??= new Map(map);
    if (reconciled) next.set(key, reconciled);
    else next.delete(key);
  }
  return next ?? map;
}

/** Drop overrides the server caught up to. Returns the same map when nothing changed, avoiding render loops. */
export function reconcileOptimistic(
  map: ReadonlyMap<string, OptimisticTriage>,
  workspaces: readonly Workspace[],
): Map<string, OptimisticTriage> {
  if (map.size === 0) return map as Map<string, OptimisticTriage>;
  // A workspace can arrive as several slices (one per group or status bucket); the override
  // reconciles against its target session wherever that slice appears.
  const sessionsById = new Map<string, Map<string, SessionResponse>>();
  for (const ws of workspaces) {
    let sessions = sessionsById.get(ws.id);
    if (!sessions) sessionsById.set(ws.id, (sessions = new Map()));
    for (const s of ws.sessions) sessions.set(s.id, s);
  }
  let changed = false;
  const next = new Map<string, OptimisticTriage>();
  for (const [key, override] of map) {
    const [workspaceId] = key.split(KEY_SEP);
    const sessions = sessionsById.get(workspaceId!);
    // Keep a vanished workspace's override so a mid-refresh row doesn't flicker back to stale state.
    if (!sessions) {
      next.set(key, override);
      continue;
    }
    const target = override.sessionId == null ? undefined : sessions.get(override.sessionId);
    // Nothing renders an override whose target session left the workspace.
    if (override.sessionId != null && !target) {
      changed = true;
      continue;
    }
    const all = [...sessions.values()];
    const serverPinned = target ? target.pinned_at != null : all.some((s) => s.pinned_at != null);
    const serverArchived = target ? target.archived_at != null : all.some((s) => s.archived_at != null);
    const serverSnoozedUntil = target
      ? (target.snoozed_until ?? null)
      : (all.find((s) => s.snoozed_until)?.snoozed_until ?? null);
    const serverUnread = target ? target.unread === true : all.some((s) => s.unread === true);
    const reconciled = reconcileOverride(override, serverPinned, serverArchived, serverSnoozedUntil, serverUnread);
    if (reconciled !== override) changed = true;
    if (reconciled) next.set(key, reconciled);
  }
  return changed ? next : (map as Map<string, OptimisticTriage>);
}

export function withOverride(prev: OptimisticTriage | undefined, patch: Partial<OptimisticTriage>): OptimisticTriage {
  const pinned = patch.pinned !== undefined ? patch.pinned : (prev?.pinned ?? null);
  const pinWrite = "pinWrite" in patch ? patch.pinWrite : prev?.pinWrite;
  return {
    pinned,
    ...(pinned !== null && pinWrite && { pinWrite }),
    archived: patch.archived !== undefined ? patch.archived : (prev?.archived ?? null),
    sessionId: patch.sessionId !== undefined ? patch.sessionId : (prev?.sessionId ?? null),
    snoozedUntil: "snoozedUntil" in patch ? patch.snoozedUntil : (prev?.snoozedUntil ?? undefined),
    unread: patch.unread !== undefined ? patch.unread : (prev?.unread ?? null),
  };
}
