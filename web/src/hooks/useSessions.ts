import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { SessionResponse } from "../lib/types";
import { useIdleDecayWindowMs } from "../lib/idleDecay";
import { formatSnoozeRemainingShort } from "../lib/session";
import {
  fetchSessions,
  fetchTrashedSessions,
  NOT_SENT,
  reorderGroup,
  updateSidebarView,
  updateWorkspaceOrdering,
  type RuntimeCursor,
  type SessionMutation,
  type SessionsEnvelope,
  type SidebarView,
  type SidebarViewPatch,
  type WorkspaceOrderingPatch,
  type WriteResult,
} from "../lib/api";
import type { GroupMove, GroupOrder } from "../lib/groupOrder";
import {
  isServerDown,
  noteDaemonChanged,
  setAuthLockout,
  setServerDown,
  wasAuthRejected,
} from "../lib/connectionState";
import { reportError } from "../lib/logger";
import { pauseMs, READ_RETRY_PAUSE_MS, RESUME_RETRY_WINDOW_MS } from "../lib/readRetry";
import { LIVENESS_INTERVAL_MS, listen, RESUME_DIAL_GRACE_MS, SUSPEND_GAP_MS } from "./domEvents";
import {
  applyViewPatch,
  DEFAULT_SIDEBAR_VIEW,
  holdSettled,
  holdStarted,
  newWriteHold,
  newWriteQueue,
  pollMayReplace,
  sameList,
  sameView,
} from "../lib/sidebarView";

const POLL_INTERVAL = 3000;
const POLL_DEADLINE_MS = 15000;
const POLL_STALL_MS = 10000;

const keepIfSame = (next: string[]) => (prev: string[]) => (sameList(prev, next) ? prev : next);
const keepIfSameOrder = (next: GroupOrder) => (prev: GroupOrder) => {
  const names = Object.keys(next);
  const same =
    names.length === Object.keys(prev).length &&
    names.every((name) => Object.hasOwn(prev, name) && sameList(prev[name]!, next[name]!));
  return same ? prev : next;
};

/** The shared values a read installed; a value a local write still holds is absent. */
export interface SharedRead {
  cursor: RuntimeCursor;
  order?: string[];
  repositories?: string[];
  groups?: GroupOrder;
  sort?: SidebarView["sort"];
}

/** Admitted live-list reads, including those that do not change the rendered snapshot. */
export type SessionReadSubscribe = (
  listener: (sessions: readonly SessionResponse[], started: number) => void,
) => () => void;

// A response's arrival says nothing about when its snapshot was requested.
let sessionReadSequence = 0;
export const sessionReadWatermark = () => sessionReadSequence;

interface StopReceipt {
  cursor: RuntimeCursor;
  generation: number;
  createdAt: string;
  profile: string;
}

// Retry can still be waiting for this exact request after the dashboard starts a later one.
// Only the request and its observers own this signal; there is no per-session attempt history.
type StopReply = { kind: "refused" } | { kind: "received"; receipt: StopReceipt | undefined };

function stopRequest(sessionId: string, id: number) {
  let reply: StopReply | undefined;
  const subscribers = new Set<() => void>();
  return {
    sessionId,
    id,
    getReply: () => reply,
    subscribe(notify: () => void) {
      subscribers.add(notify);
      return () => {
        subscribers.delete(notify);
      };
    },
    finish(result: StopReply) {
      if (reply !== undefined) return;
      reply = result;
      for (const notify of subscribers) notify();
    },
  };
}

export type StopRequest = ReturnType<typeof stopRequest>;

/** A locally initiated Stop, not itself proof until a current full-row receipt confirms it. */
export interface SessionStopAttempt {
  id: number;
  request?: Pick<StopRequest, "getReply" | "subscribe">;
  runtimeEpoch: string | null;
  confirmed: boolean;
  /** A successful Stop awaiting a covering full row. */
  receipt?: StopReceipt;
  /** Metadata changed while this Stop was outstanding. Only a full read can establish order. */
  awaitingRead?: boolean;
  /** A settled attempt cannot confirm a Stop of the current lifecycle. Keep its exact identity. */
  settled?: { kind: "refused" } | { kind: "superseded"; receipt: StopReceipt };
}

function confirmedStop(attempt: SessionStopAttempt): SessionStopAttempt {
  return { id: attempt.id, runtimeEpoch: attempt.runtimeEpoch, confirmed: true };
}

function supersededStop(attempt: SessionStopAttempt, receipt: StopReceipt): SessionStopAttempt {
  return {
    id: attempt.id,
    runtimeEpoch: attempt.runtimeEpoch,
    confirmed: false,
    settled: { kind: "superseded", receipt },
  };
}

function coverStopReceipt(
  pending: SessionStopAttempt | undefined,
  row: SessionResponse,
  cursor: RuntimeCursor,
  stopped: boolean | undefined,
  held: PushedStatus | undefined,
): SessionStopAttempt | undefined {
  const receipt = pending?.receipt;
  if (
    !pending ||
    pending.confirmed ||
    pending.settled ||
    !receipt ||
    pending.runtimeEpoch !== cursor.epoch ||
    receipt.cursor.epoch !== cursor.epoch ||
    cursor.revision < receipt.cursor.revision ||
    (held && outranks(held, cursor))
  )
    return pending;
  if (stopped === false) return supersededStop(pending, receipt);
  // An incomplete observation cannot establish a lifecycle change or confirm this receipt.
  if (
    !Number.isSafeInteger(row.lifecycle_generation) ||
    typeof row.created_at !== "string" ||
    row.created_at.length === 0 ||
    typeof row.profile !== "string" ||
    row.profile.length === 0
  )
    return pending;
  if (
    row.lifecycle_generation !== receipt.generation ||
    row.created_at !== receipt.createdAt ||
    row.profile !== receipt.profile
  ) {
    // This successful attempt is settled, not pending, and cannot confirm the replacement.
    return supersededStop(pending, receipt);
  }
  return stopped === true && row.acp_worker_state === "absent" ? confirmedStop(pending) : pending;
}

// A metadata-only response can invalidate the row without lowering its ordering floor.
// A floor by itself is not evidence that a session action has reached the displayed row.
type RowCursor = RuntimeCursor & { floorOnly?: true };

interface TrashRead {
  started: number;
  cursor: RuntimeCursor;
  rows: readonly SessionResponse[];
  previous?: TrashRead;
}

interface SessionState {
  sessions: SessionResponse[];
  trashRead?: TrashRead;
  observedById: Record<string, RowCursor>;
  /** Last accepted full server row, separate from optimistic/pushed sidebar status. */
  stoppedById: Record<string, boolean | undefined>;
  stopAttemptsById: Record<string, SessionStopAttempt | undefined>;
  epoch: string | null;
  listSampledAt: number;
  pushed: ReadonlyMap<string, PushedStatus>;
  observationCurrent: boolean;
}

function crossedRowClockBoundary(row: SessionResponse, windowMs: number, before: number, now: number): boolean {
  if (windowMs > 0 && row.status === "Idle" && row.idle_entered_at) {
    const start = Date.parse(row.idle_entered_at);
    const end = start + windowMs;
    // A push or mutation can have shown the fresh tier between list samples.
    if ((start <= before && before < end) !== (start <= now && now < end) || (before < start && end <= now))
      return true;
  }
  if (
    row.snoozed_until &&
    !row.archived_at &&
    formatSnoozeRemainingShort(row.snoozed_until, before) !== formatSnoozeRemainingShort(row.snoozed_until, now)
  )
    return true;
  if (row.unused_since && !row.archived_at && !row.pinned_at && !row.snoozed_until) {
    const start = Date.parse(row.unused_since);
    return (
      Number.isFinite(start) && Math.floor((before - start) / 86_400_000) !== Math.floor((now - start) / 86_400_000)
    );
  }
  return false;
}

function sameRowMap<T>(previous: Record<string, T>, next: Record<string, T>, equal: (a: T, b: T) => boolean): boolean {
  return (
    previous === next ||
    (Object.keys(previous).length === Object.keys(next).length &&
      Object.entries(next).every(([id, value]) => Object.hasOwn(previous, id) && equal(previous[id]!, value)))
  );
}

function reuseState(previous: SessionState, next: SessionState): SessionState {
  const sameRows =
    next.sessions.length === previous.sessions.length && next.sessions.every((row, i) => row === previous.sessions[i]);
  const sameObservations = sameRowMap(
    previous.observedById,
    next.observedById,
    (a, b) => a.epoch === b.epoch && a.revision === b.revision && a.floorOnly === b.floorOnly,
  );
  const sameStopped = sameRowMap(previous.stoppedById, next.stoppedById, Object.is);
  const sameAttempts = sameRowMap(previous.stopAttemptsById, next.stopAttemptsById, Object.is);
  // An equal-revision read can restore full-row evidence without changing the displayed Session.
  if (
    sameRows &&
    sameObservations &&
    sameStopped &&
    sameAttempts &&
    previous.epoch === next.epoch &&
    previous.pushed === next.pushed &&
    previous.observationCurrent === next.observationCurrent &&
    previous.trashRead === next.trashRead
  )
    return previous;
  return {
    ...next,
    sessions: sameRows ? previous.sessions : next.sessions,
    observedById: sameObservations ? previous.observedById : next.observedById,
    stoppedById: sameStopped ? previous.stoppedById : next.stoppedById,
    stopAttemptsById: sameAttempts ? previous.stopAttemptsById : next.stopAttemptsById,
  };
}

function mergeSession(session: SessionResponse, previous: SessionResponse): SessionResponse {
  return {
    ...session,
    rate_limit: session.rate_limit === undefined ? previous.rate_limit : session.rate_limit,
    rate_limit_auto_resume: session.rate_limit_auto_resume ?? previous.rate_limit_auto_resume,
    // Omitted when false, and mutation responses never resolve it: keep the polled value.
    structured_view_off: session.structured_view_off ?? previous.structured_view_off,
    // Only the list sets it.
    queue_reason: session.queue_reason ?? previous.queue_reason,
    // Likewise only the list overlays the subagent rows.
    subagents: session.subagents ?? previous.subagents,
    subagents_total: session.subagents_total ?? previous.subagents_total,
  };
}

interface PushedStatus {
  status: SessionResponse["status"];
  cursor: RuntimeCursor;
  /** The published row's, so Last activity ranks it by the Daemon's Idle time until a list read covers the push. */
  lastIdleAt?: string;
}

/** A pushed status wins over a row observation of the same epoch only while it is newer than that observation. */
const outranks = (held: PushedStatus, observed: RuntimeCursor) =>
  held.cursor.epoch === observed.epoch && held.cursor.revision > observed.revision;

/** The Daemon's Idle stamp only moves forward, so a delayed frame never replaces a later one a mutation installed. */
const laterIdle = (row: string | null | undefined, pushed: string) =>
  row && Date.parse(row) > Date.parse(pushed) ? row : pushed;

const applyHeld = (row: SessionResponse, held: PushedStatus): SessionResponse =>
  held.lastIdleAt
    ? { ...row, status: held.status, last_idle_at: laterIdle(row.last_idle_at, held.lastIdleAt) }
    : { ...row, status: held.status };

function withPushedStatus(row: SessionResponse, observed: RuntimeCursor, held: PushedStatus | undefined) {
  return held && outranks(held, observed) ? applyHeld(row, held) : row;
}

/** A newer status-only push may invalidate a list row; wait for its covering read. */
function stoppedObservation(row: SessionResponse, cursor: RuntimeCursor, held: PushedStatus | undefined) {
  if (held && outranks(held, cursor)) return undefined;
  if (row.status !== "Stopped") return false;
  // Do not retire a Retry while this row still reports a live or stopping worker.
  return row.acp_worker_state === undefined || row.acp_worker_state === "absent" ? true : undefined;
}

export function useSessions() {
  const idleDecayWindowMs = useIdleDecayWindowMs();
  const [state, setState] = useState<SessionState>(() => ({
    sessions: [],
    observedById: {},
    stoppedById: {},
    stopAttemptsById: {},
    epoch: null,
    listSampledAt: 0,
    pushed: new Map(),
    observationCurrent: false,
  }));
  const nextStopAttempt = useRef(0);
  const [workspaceOrdering, setWorkspaceOrdering] = useState<string[]>([]);
  const [repositoryOrder, setRepositoryOrder] = useState<string[]>([]);
  const [sidebarView, setSidebarView] = useState<SidebarView>(DEFAULT_SIDEBAR_VIEW);
  // What the Daemon last served, apart from this browser's own picks shown ahead of it.
  const [polledSidebarView, setPolledSidebarView] = useState<SidebarView | null>(null);
  const [groupOrder, setGroupOrder] = useState<GroupOrder>({});
  const [hiddenGroups, setHiddenGroups] = useState<Record<string, string[]>>({});
  // This Client's own writes of each shared value, so a poll that predates one cannot undo it.
  const orderHold = useRef(newWriteHold());
  const repositoryHold = useRef(newWriteHold());
  const viewHold = useRef(newWriteHold());
  const groupHold = useRef(newWriteHold());
  const orderingWrites = useRef(newWriteQueue());
  const viewWrites = useRef(newWriteQueue());
  const groupWrites = useRef(newWriteQueue());
  // The newest pick of each view field, so a write that waited cannot overwrite a later pick.
  const viewPicks = useRef<{ seq: number; latest: Partial<Record<keyof SidebarViewPatch, number>> }>({
    seq: 0,
    latest: {},
  });
  const [error, setError] = useState(false);
  const [loaded, setLoaded] = useState(false);
  const [trashedCount, setTrashedCount] = useState(0);
  const [incomplete, setIncomplete] = useState(false);
  const [trashEpoch, setTrashEpoch] = useState<string | null>(null);
  // The last trash read failed or timed out; cleared by the next one that lands.
  const [trashError, setTrashError] = useState(false);
  // The list omits the trash; once a view asks for it, its rows ride in `state.sessions` and follow every poll.
  const trashWantedRef = useRef(false);
  const trashInFlightRef = useRef<Promise<void> | null>(null);
  const liveIdsRef = useRef(new Set<string>());
  // Rows a trash read found absent, with that read's cursor: a list read older than it must not bring them back.
  const absentRef = useRef(new Map<string, RuntimeCursor>());
  // The newest read or receipt that showed each row, kept after the row leaves the list. A list omission is not a
  // deletion (the row may be trashed), but it does not make an older trash read newer than what was seen.
  const seenRef = useRef(new Map<string, RuntimeCursor>());
  const noteSeen = useCallback((id: string, cursor: RuntimeCursor) => {
    const held = seenRef.current.get(id);
    if (!held || held.epoch !== cursor.epoch || held.revision < cursor.revision) seenRef.current.set(id, cursor);
  }, []);

  // GET admission is global; only installed rows attest individual mutation receipts.
  const floorGet = useRef<RuntimeCursor | null>(null);
  const abandonedEpochs = useRef(new Set<string>());
  // A read this Client gave up for a newer one, or one refused for sign-in, is not a failure.
  const readFailed = useRef(false);

  // A receipt from a restarted Daemon abandons the installed epoch, so a read of it still in flight cannot
  // replace what this Client just wrote.
  const noteWriteEpoch = useCallback((receipt: RuntimeCursor | null) => {
    const floor = floorGet.current;
    if (!receipt || !floor || floor.epoch === receipt.epoch || abandonedEpochs.current.has(receipt.epoch)) return;
    abandonedEpochs.current.add(floor.epoch);
  }, []);
  const sessionReadListeners = useRef(new Set<Parameters<SessionReadSubscribe>[0]>());
  const onSessionRead = useCallback<SessionReadSubscribe>((listener) => {
    sessionReadListeners.current.add(listener);
    return () => void sessionReadListeners.current.delete(listener);
  }, []);
  const notifySessionRead = useCallback(
    (sessions: readonly SessionResponse[], cursor: RuntimeCursor, started: number, gone: (id: string) => boolean) => {
      if (sessionReadListeners.current.size === 0) return;
      const observed = sessions.filter((row) => {
        if (gone(row.id)) return false;
        const seen = seenRef.current.get(row.id);
        return !seen || seen.epoch !== cursor.epoch || seen.revision <= cursor.revision;
      });
      for (const listener of sessionReadListeners.current) listener(observed, started);
    },
    [],
  );

  const trashReadListeners = useRef(new Set<Parameters<SessionReadSubscribe>[0]>());
  const onTrashRead = useCallback<SessionReadSubscribe>((listener) => {
    trashReadListeners.current.add(listener);
    return () => void trashReadListeners.current.delete(listener);
  }, []);
  const deliveredTrashRead = useRef(0);
  useLayoutEffect(() => {
    const latest = state.trashRead;
    if (!latest || latest.started <= deliveredTrashRead.current) return;
    const delivered = deliveredTrashRead.current;
    deliveredTrashRead.current = latest.started;
    const installedRows = new Set(state.sessions);
    for (let read: TrashRead | undefined = latest; read && read.started > delivered; read = read.previous) {
      const { cursor, rows, started } = read;
      if (state.epoch !== cursor.epoch || abandonedEpochs.current.has(cursor.epoch)) continue;
      // Only observations that still back a Trash row can attest its Pin value.
      const installed = rows.filter((row) => installedRows.has(row) && state.observedById[row.id] === cursor);
      if (installed.length) {
        for (const listener of trashReadListeners.current) listener(installed, started);
      }
    }
  }, [state.epoch, state.observedById, state.sessions, state.trashRead]);

  const sharedReadListeners = useRef(new Set<(read: SharedRead) => void>());
  /** Calls `listener` with each read's shared values, as installed; returns the unsubscribe. */
  const onSharedRead = useCallback((listener: (read: SharedRead) => void) => {
    const listeners = sharedReadListeners.current;
    listeners.add(listener);
    return () => void listeners.delete(listener);
  }, []);

  const injectSession = useCallback((session: SessionResponse) => {
    setState((prev) =>
      prev.sessions.some((s) => s.id === session.id) ? prev : { ...prev, sessions: [session, ...prev.sessions] },
    );
  }, []);

  /** Applies an ordering write at once and sends it; resolves with how it ended. */
  const changeOrdering = useCallback(
    async (patch: WorkspaceOrderingPatch) => {
      const holds = [];
      if (patch.order) {
        setWorkspaceOrdering(patch.order);
        holds.push(orderHold.current);
      }
      if (patch.repositories) {
        setRepositoryOrder(patch.repositories);
        holds.push(repositoryHold.current);
      }
      holds.forEach(holdStarted);
      const result = await orderingWrites.current(() => updateWorkspaceOrdering(patch));
      noteWriteEpoch(result.receipt);
      for (const hold of holds) holdSettled(hold, result.receipt);
      return result;
    },
    [noteWriteEpoch],
  );

  /** Applies a Group move at once and sends it after `after`, dropping it when that fails; the next poll then
   *  restores what the Daemon holds. The Daemon refuses it once the profile's Group order left `base`. */
  const moveGroup = useCallback(
    async (
      profile: string,
      path: string,
      move: GroupMove,
      after?: Promise<WriteResult>,
      base?: string[],
      baseSort?: SidebarView["sort"],
    ) => {
      setGroupOrder((prev) => ({ ...prev, [profile]: move.order }));
      holdStarted(groupHold.current);
      const result = await groupWrites.current(async () =>
        !after || (await after).receipt
          ? reorderGroup({ profile, path }, move.direction, move.siblings, base, baseSort)
          : NOT_SENT,
      );
      noteWriteEpoch(result.receipt);
      holdSettled(groupHold.current, result.receipt);
      return result;
    },
    [noteWriteEpoch],
  );

  /** Whether an ordering write is queued or in flight. */
  const orderingSaving = useCallback(
    () => orderHold.current.pending + repositoryHold.current.pending + groupHold.current.pending > 0,
    [],
  );

  /**
   * Applies a grouping or sort pick at once. The write is sent after the earlier picks' writes, waits for `after`,
   * and is dropped when that fails; a field picked again meanwhile is left to the newer pick. Either way the next
   * poll restores what the Daemon holds. The Daemon refuses a sort write once the sort left `baseSort`. Resolves
   * with how the write ended.
   */
  const changeSidebarView = useCallback(
    async (patch: SidebarViewPatch, after?: Promise<WriteResult>, baseSort?: SidebarView["sort"]) => {
      setSidebarView((prev) => applyViewPatch(prev, patch));
      const picks = viewPicks.current;
      const pick = ++picks.seq;
      const fields = Object.keys(patch) as (keyof SidebarViewPatch)[];
      for (const field of fields) picks.latest[field] = pick;
      holdStarted(viewHold.current);
      const result = await viewWrites.current(async () => {
        const ready = !after || (await after).receipt !== null;
        const current = fields.filter((field) => picks.latest[field] === pick);
        const send = {
          ...Object.fromEntries(current.map((field) => [field, patch[field]])),
          ...(baseSort && current.includes("sort") && { base_sort: baseSort }),
        };
        return ready && current.length > 0 ? updateSidebarView(send) : NOT_SENT;
      });
      noteWriteEpoch(result.receipt);
      holdSettled(viewHold.current, result.receipt);
      return result;
    },
    [noteWriteEpoch],
  );

  const applyResult = useCallback(
    (data: SessionsEnvelope | null, started: number, authRejected = false) => {
      setLoaded(true);
      if (data !== null) {
        setError(false);
        if (isServerDown()) {
          setServerDown(false);
          reportError("server up", { level: "info", target: "sessions.lifecycle" });
        }
        const cursor = data.cursor;
        const floor = floorGet.current;
        if (abandonedEpochs.current.has(cursor.epoch)) return;
        if (floor?.epoch === cursor.epoch && cursor.revision < floor.revision) return;
        // Before the first epoch, a failed read may be all that showed of a restart.
        const newEpoch = floor ? floor.epoch !== cursor.epoch : readFailed.current;
        if (floor && newEpoch) abandonedEpochs.current.add(floor.epoch);
        floorGet.current = cursor;
        if (newEpoch) noteDaemonChanged();
        const present = new Set(data.sessions.map((s) => s.id));
        const absent = absentRef.current;
        const gone = (id: string) => {
          const seen = absent.get(id);
          return seen?.epoch === cursor.epoch && seen.revision > cursor.revision;
        };
        for (const [id, seen] of absent) {
          if (seen.epoch !== cursor.epoch || seen.revision <= cursor.revision) absent.delete(id);
        }
        for (const [id, seen] of seenRef.current) if (seen.epoch !== cursor.epoch) seenRef.current.delete(id);
        for (const id of present) noteSeen(id, cursor);
        liveIdsRef.current = present;
        setTrashedCount(data.trashed_count ?? 0);
        setIncomplete(data.incomplete ?? false);
        const sampledAt = Date.now();
        setState((prev) => {
          const sessions = data.sessions
            .filter((s) => !gone(s.id))
            .map((s) => withPushedStatus(s, cursor, prev.pushed.get(s.id)));
          const rowById = new Map(sessions.map((s) => [s.id, s]));
          const stoppedByIdAtRead = Object.fromEntries(
            data.sessions.map((row) => [row.id, stoppedObservation(row, cursor, prev.pushed.get(row.id))]),
          );
          let pushed: Map<string, PushedStatus> | undefined;
          let awaitingEpoch = false;
          for (const [id, held] of prev.pushed) {
            const waiting = held.cursor.epoch !== cursor.epoch && !abandonedEpochs.current.has(held.cursor.epoch);
            awaitingEpoch ||= waiting;
            // A trash read must observe rows omitted by the live list.
            if (trashWantedRef.current && !present.has(id)) continue;
            if (!present.has(id) || !(outranks(held, cursor) || waiting)) {
              pushed ??= new Map(prev.pushed);
              pushed.delete(id);
            }
          }
          // Keep a newer row observation in this epoch; a list omission is not a deletion.
          const sameEpoch = prev.epoch === cursor.epoch;
          const newer = (id: string) => {
            const seen = prev.observedById[id];
            return sameEpoch && seen?.epoch === cursor.epoch && seen.revision > cursor.revision;
          };
          const previous = new Map(prev.sessions.map((s) => [s.id, s]));
          const observedById: Record<string, RowCursor> = {};
          const stoppedById: SessionState["stoppedById"] = {};
          const rows = [...rowById.values()].map((row) => {
            const held = previous.get(row.id);
            if (held && newer(row.id)) {
              observedById[row.id] = prev.observedById[row.id]!;
              stoppedById[row.id] = prev.stoppedById[row.id];
              return held;
            }
            observedById[row.id] = cursor;
            stoppedById[row.id] = stoppedByIdAtRead[row.id];
            return row;
          });
          const carried = sameEpoch
            ? prev.sessions.filter(
                (s) => !present.has(s.id) && ((trashWantedRef.current && s.trashed_at != null) || newer(s.id)),
              )
            : [];
          for (const s of carried) {
            const held = prev.observedById[s.id];
            if (held) observedById[s.id] = held;
            stoppedById[s.id] = prev.stoppedById[s.id];
          }
          const next = [...rows, ...carried].map((row) => {
            const held = previous.get(row.id);
            // A stable snapshot still needs to advance the row's time-dependent labels.
            if (held && crossedRowClockBoundary(row, idleDecayWindowMs, prev.listSampledAt, sampledAt)) {
              return row === held ? { ...row } : row;
            }
            return held && JSON.stringify(held) === JSON.stringify(row) ? held : row;
          });
          const currentPushed = pushed ?? prev.pushed;
          const stopAttemptsById: SessionState["stopAttemptsById"] = {};
          if (sameEpoch) {
            for (const row of next) {
              const attempt = prev.stopAttemptsById[row.id];
              if (!attempt) continue;
              stopAttemptsById[row.id] =
                rowById.has(row.id) && !newer(row.id)
                  ? coverStopReceipt(attempt, row, cursor, stoppedById[row.id], currentPushed.get(row.id))
                  : attempt;
            }
          }
          return reuseState(prev, {
            ...prev,
            sessions: next,
            observedById,
            stoppedById,
            stopAttemptsById,
            epoch: cursor.epoch,
            listSampledAt: sampledAt,
            pushed: currentPushed,
            observationCurrent: !awaitingEpoch,
          });
        });
        const read: SharedRead = { cursor };
        if (pollMayReplace(orderHold.current, cursor)) {
          read.order = data.workspace_ordering;
          setWorkspaceOrdering(keepIfSame(read.order));
        }
        if (pollMayReplace(repositoryHold.current, cursor)) {
          read.repositories = data.repository_order ?? [];
          setRepositoryOrder(keepIfSame(read.repositories));
        }
        if (pollMayReplace(groupHold.current, cursor)) {
          read.groups = data.group_order ?? {};
          setGroupOrder(keepIfSameOrder(read.groups));
        }
        setHiddenGroups(keepIfSameOrder(data.hidden_groups ?? {}));
        const polledView = data.sidebar_view ?? DEFAULT_SIDEBAR_VIEW;
        setPolledSidebarView((prev) => (prev && sameView(prev, polledView) ? prev : polledView));
        if (pollMayReplace(viewHold.current, cursor)) {
          const view = polledView;
          read.sort = view.sort;
          setSidebarView((prev) => (sameView(prev, view) ? prev : view));
        }
        for (const listener of sharedReadListeners.current) listener(read);
        notifySessionRead(data.sessions, cursor, started, gone);
      } else {
        setError(true);
        if (!authRejected) {
          readFailed.current = true;
          setAuthLockout(null);
          if (!isServerDown()) {
            setServerDown(true);
            reportError("server down", { level: "info", target: "sessions.lifecycle" });
          }
        }
        setState((previous) => (previous.observationCurrent ? { ...previous, observationCurrent: false } : previous));
      }
    },
    [idleDecayWindowMs, noteSeen, notifySessionRead],
  );

  // One trash read at a time, so a slow link still completes one instead of every poll superseding the last.
  const syncTrash = useCallback((): Promise<void> => {
    if (!trashWantedRef.current) return Promise.resolve();
    if (trashInFlightRef.current) return trashInFlightRef.current;
    const run = (async () => {
      try {
        const started = ++sessionReadSequence;
        const data = await fetchTrashedSessions(AbortSignal.timeout(POLL_DEADLINE_MS));
        if (!data) {
          setTrashError(true);
          return;
        }
        const { cursor } = data;
        const floor = floorGet.current;
        // Only a read of the installed epoch may change rows; the next list poll installs a newer epoch and syncs
        // again. It is not held to the newest list revision: live revisions keep advancing, and a slow read would
        // never land. Its rows are fenced one by one below instead.
        if (!floor || floor.epoch !== cursor.epoch || abandonedEpochs.current.has(cursor.epoch)) return;
        const observe = trashReadListeners.current.size > 0;
        const delivered = deliveredTrashRead.current;
        setState((prev) => {
          const live = prev.sessions.filter((s) => s.trashed_at == null);
          const present = new Set(live.map((s) => s.id));
          const previous = new Map(prev.sessions.map((s) => [s.id, s]));
          const observedById = { ...prev.observedById };
          const stoppedById = { ...prev.stoppedById };
          const dataIds = new Set(data.sessions.map((s) => s.id));
          const newer = (id: string) => {
            const seen = prev.observedById[id];
            return seen?.epoch === cursor.epoch && seen.revision > cursor.revision;
          };
          // Held trash rows this read omits: kept when observed at a newer revision, else recorded as absent.
          const omitted = prev.sessions.filter((s) => s.trashed_at != null && !present.has(s.id) && !dataIds.has(s.id));
          const kept = omitted.filter((s) => newer(s.id));
          for (const s of omitted) {
            if (newer(s.id)) continue;
            absentRef.current.set(s.id, cursor);
            delete observedById[s.id];
            delete stoppedById[s.id];
          }
          for (const id of dataIds) {
            const seen = absentRef.current.get(id);
            if (seen && seen.revision <= cursor.revision) absentRef.current.delete(id);
          }
          // A row this read lists but no held row backs is dropped when something newer was seen of it.
          const stale = (id: string) => {
            const seen = seenRef.current.get(id);
            return !previous.has(id) && seen?.epoch === cursor.epoch && seen.revision > cursor.revision;
          };
          let admitted: SessionResponse[] | undefined;
          const trashed = data.sessions
            .filter((s) => !present.has(s.id) && !stale(s.id))
            .map((s) => {
              // A receipt or read of this row that is no older than the trash read stays.
              const seen = prev.observedById[s.id];
              const held = previous.get(s.id);
              if (
                held &&
                seen?.epoch === cursor.epoch &&
                (seen.revision > cursor.revision || (seen.revision === cursor.revision && !seen.floorOnly))
              )
                return held;
              observedById[s.id] = cursor;
              stoppedById[s.id] = stoppedObservation(s, cursor, prev.pushed.get(s.id));
              noteSeen(s.id, cursor);
              const row = withPushedStatus(s, cursor, prev.pushed.get(s.id));
              if (observe) (admitted ??= []).push(row);
              return row;
            });
          // Record admissions in the state transition, not by notifying inside a replayable updater.
          const trashRead: TrashRead | undefined = admitted
            ? {
                started,
                cursor,
                rows: admitted,
                previous: prev.trashRead && prev.trashRead.started > delivered ? prev.trashRead : undefined,
              }
            : prev.trashRead;
          // Retire covered pushes in the same state update that installs their rows.
          let pushed: Map<string, PushedStatus> | undefined;
          for (const [id, held] of prev.pushed) {
            const waiting = held.cursor.epoch !== cursor.epoch && !abandonedEpochs.current.has(held.cursor.epoch);
            if (liveIdsRef.current.has(id)) continue;
            if (!dataIds.has(id) || !(outranks(held, cursor) || waiting)) {
              pushed ??= new Map(prev.pushed);
              pushed.delete(id);
            }
          }
          return reuseState(prev, {
            ...prev,
            sessions: [...live, ...trashed, ...kept],
            observedById,
            pushed: pushed ?? prev.pushed,
            stoppedById,
            trashRead,
          });
        });
        setTrashEpoch(cursor.epoch);
        setTrashError(false);
      } catch {
        setTrashError(true);
      }
    })();
    trashInFlightRef.current = run;
    // After the assignment: a failure before the first await settles `run` synchronously.
    void run.then(() => {
      trashInFlightRef.current = null;
    });
    return run;
  }, [noteSeen]);

  const loadTrash = useCallback(() => {
    trashWantedRef.current = true;
    void syncTrash();
  }, [syncTrash]);

  const refreshList = useRef<(() => void) | null>(null);
  const retryList = useRef<(() => void) | null>(null);
  useEffect(() => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    let deadline: ReturnType<typeof setTimeout> | undefined;
    let controller: AbortController | undefined;
    let refreshQueued = false;
    let lastReadStartedAt = 0;
    // When the page last came back, so a read it fails before its network is up gets a pause instead of the banner.
    let resumedAt = 0;
    let nextPollAt = 0;
    const scheduleNext = () => {
      controller = undefined;
      if (refreshQueued) {
        refreshQueued = false;
        void readList(false);
      } else {
        nextPollAt = Date.now() + POLL_INTERVAL;
        timer = setTimeout(() => void readList(true), POLL_INTERVAL);
      }
    };
    const readList = async (poll: boolean) => {
      let started = ++sessionReadSequence;
      lastReadStartedAt = Date.now();
      const request = new AbortController();
      controller = request;
      deadline = setTimeout(() => {
        request.abort();
        reportError("poll deadline", { level: "info", target: "sessions.lifecycle" });
        applyResult(null, started, wasAuthRejected(request.signal));
        scheduleNext();
      }, POLL_DEADLINE_MS);
      let data = await fetchSessions(request.signal);
      // Firefox reports a read whose connection was cut, where Chromium resends it: read once more, within the
      // same deadline, before saying down. A known auth rejection is not a connection cut. A phone's return fails
      // its first read before the network is back, so that one waits for the network first.
      if (data === null && controller === request && !wasAuthRejected(request.signal)) {
        readFailed.current = true;
        if (Date.now() - resumedAt < RESUME_RETRY_WINDOW_MS) await pauseMs(READ_RETRY_PAUSE_MS);
        if (controller === request) {
          started = ++sessionReadSequence;
          data = await fetchSessions(request.signal);
        }
      }
      if (controller !== request) return;
      clearTimeout(deadline);
      applyResult(data, started, wasAuthRejected(request.signal));
      if (poll) void syncTrash();
      scheduleNext();
    };
    refreshList.current = () => {
      if (controller) {
        refreshQueued = true;
      } else {
        clearTimeout(timer);
        void readList(false);
      }
    };
    // A read still in flight may be the one hanging, so it is dropped rather than waited on.
    const retry = () => {
      refreshQueued = false;
      clearTimeout(timer);
      clearTimeout(deadline);
      const active = controller;
      controller = undefined;
      active?.abort();
      void readList(false);
    };
    retryList.current = retry;
    const logLifecycle = (message: string) => reportError(message, { level: "info", target: "sessions.lifecycle" });
    // A suspended page's timers may not fire on return, so any return always redials and restarts the poll loop.
    // A burst of resume events is deduped by when the last read actually started.
    const onResume = (event: string) => {
      logLifecycle(`${event} ${document.visibilityState}`);
      if (document.visibilityState !== "visible") return;
      resumedAt = Date.now();
      // A read in flight across a network change may be hanging, so online always redials.
      // When the Daemon is marked down, the first resume redials even inside the grace window, but a probe it
      // just started stays in flight: a later event in the same burst must not abort it and start another.
      if (
        event !== "online" &&
        Date.now() - lastReadStartedAt < RESUME_DIAL_GRACE_MS &&
        (!isServerDown() || controller !== undefined)
      ) {
        logLifecycle("resume skip deduped");
        return;
      }
      logLifecycle(`resume retry inflight=${controller !== undefined} down=${isServerDown()}`);
      retry();
    };
    const onVisibility = () => {
      if (document.visibilityState === "hidden") {
        logLifecycle(`visibility ${document.visibilityState}`);
        return;
      }
      onResume("visibility");
    };
    const onPageshow = () => onResume("pageshow");
    const onOnline = () => onResume("online");
    const stopVisibility = listen(onVisibility, [document, "visibilitychange"]);
    const stopPageshow = listen(onPageshow, [window, "pageshow"]);
    const stopOnline = listen(onOnline, [window, "online"]);
    // Recovery must not depend on page events while visible: a skipped interval means the page was suspended, and a
    // visible page with no read started for POLL_STALL_MS has a dead poll loop. A hidden page redials on its return.
    let lastTick = Date.now();
    const watchdog = setInterval(() => {
      const now = Date.now();
      const gap = now - lastTick;
      lastTick = now;
      if (document.visibilityState !== "visible") return;
      if (
        gap > SUSPEND_GAP_MS ||
        (controller === undefined && now > nextPollAt && now - lastReadStartedAt > POLL_STALL_MS)
      ) {
        onResume("watchdog");
      }
    }, LIVENESS_INTERVAL_MS);
    void readList(true);
    return () => {
      stopOnline();
      stopVisibility();
      stopPageshow();
      clearInterval(watchdog);
      refreshList.current = null;
      retryList.current = null;
      clearTimeout(timer);
      clearTimeout(deadline);
      const active = controller;
      controller = undefined;
      active?.abort();
    };
  }, [applyResult, syncTrash]);

  // Refetches the authoritative list after the stream (re)connected or lost events.
  const refresh = useCallback(() => {
    refreshList.current?.();
    void syncTrash();
  }, [syncTrash]);

  /** Reads the list now, dropping a read still in flight instead of queueing behind it. */
  const retry = useCallback(() => retryList.current?.(), []);

  // The server sends a move only after publishing a snapshot that includes it, and stamps it with that cursor.
  const applyPushedStatus = useCallback(
    (id: string, status: SessionResponse["status"], cursor: RuntimeCursor, lastIdleAt?: string) => {
      if (abandonedEpochs.current.has(cursor.epoch)) return;
      setState((prev) => {
        const held = prev.pushed.get(id);
        if (held && held.cursor.epoch === cursor.epoch && held.cursor.revision >= cursor.revision) return prev;
        const observed = prev.observedById[id];
        if (observed?.epoch === cursor.epoch && observed.revision >= cursor.revision) return prev;
        const pushed = new Map(prev.pushed);
        const update = { status, cursor, lastIdleAt };
        pushed.set(id, update);
        return {
          ...prev,
          pushed,
          observationCurrent: prev.observationCurrent && prev.epoch === cursor.epoch,
          sessions:
            prev.epoch === cursor.epoch
              ? prev.sessions.map((s) => (s.id === id ? applyHeld(s, update) : s))
              : prev.sessions,
          // This frame has no worker row. Invalidate the older observation until the list covers it.
          stoppedById: prev.epoch === cursor.epoch ? { ...prev.stoppedById, [id]: undefined } : prev.stoppedById,
        };
      });
    },
    [],
  );

  const setSessionStatus = useCallback((id: string, status: SessionResponse["status"]) => {
    setState((prev) => ({ ...prev, sessions: prev.sessions.map((s) => (s.id === id ? { ...s, status } : s)) }));
  }, []);

  const clearDeletingStatus = useCallback((selected: SessionResponse[]) => {
    const originals = new Map(selected.map((session) => [session.id, session]));
    setState((previous) => {
      let sessions: SessionResponse[] | undefined;
      for (const [index, row] of previous.sessions.entries()) {
        const original = originals.get(row.id);
        if (
          row.status === "Deleting" &&
          original &&
          row.profile === original.profile &&
          row.created_at === original.created_at &&
          row.lifecycle_generation === original.lifecycle_generation &&
          row.trashed_at === original.trashed_at &&
          row.trash_lifecycle_id === original.trash_lifecycle_id
        ) {
          sessions ??= previous.sessions.slice();
          sessions[index] = { ...row, status: original.status };
        }
      }
      return sessions ? { ...previous, sessions } : previous;
    });
  }, []);

  const applySession = useCallback((session: SessionResponse) => {
    setState((prev) => {
      const pending = prev.stopAttemptsById[session.id];
      const cursor = prev.observedById[session.id];
      return {
        ...prev,
        stopAttemptsById:
          pending && !pending.confirmed && !pending.settled
            ? { ...prev.stopAttemptsById, [session.id]: { ...pending, awaitingRead: true } }
            : prev.stopAttemptsById,
        sessions: prev.sessions.map((s) => (s.id === session.id ? mergeSession(session, s) : s)),
        observedById: cursor
          ? { ...prev.observedById, [session.id]: { ...cursor, floorOnly: true as const } }
          : prev.observedById,
        stoppedById: { ...prev.stoppedById, [session.id]: undefined },
      };
    });
  }, []);

  const applySessionMutation = useCallback(
    ({ session, cursor }: SessionMutation, stopId?: number) => {
      const floor = floorGet.current;
      if (abandonedEpochs.current.has(cursor.epoch) || (floor && floor.epoch !== cursor.epoch)) return;
      if (!floor || cursor.revision > floor.revision) floorGet.current = cursor;
      noteSeen(session.id, cursor);
      const absentSince = absentRef.current.get(session.id);
      if (absentSince && cursor.revision >= absentSince.revision) absentRef.current.delete(session.id);
      setState((prev) => {
        const observed = prev.observedById[session.id];
        if (observed?.epoch === cursor.epoch && observed.revision >= cursor.revision) return prev;
        // A mutation response cannot resurrect an id absent from the canonical list.
        if (!prev.sessions.some((s) => s.id === session.id)) return prev;
        const pending = prev.stopAttemptsById[session.id];
        if (
          stopId !== undefined &&
          (pending?.id !== stopId ||
            pending.settled ||
            (pending.awaitingRead && prev.stoppedById[session.id] === undefined))
        ) {
          // A replaced Stop cannot install a row. Its receipt may also predate an unversioned Pin.
          // Keep the cursor floor, but wait for a full read before attesting the worker again.
          return {
            ...prev,
            observedById: { ...prev.observedById, [session.id]: { ...cursor, floorOnly: true as const } },
            stoppedById: { ...prev.stoppedById, [session.id]: undefined },
          };
        }
        return {
          ...prev,
          sessions: prev.sessions.map((s) =>
            s.id === session.id ? withPushedStatus(mergeSession(session, s), cursor, prev.pushed.get(session.id)) : s,
          ),
          observedById: { ...prev.observedById, [session.id]: cursor },
          stoppedById: {
            ...prev.stoppedById,
            [session.id]: stoppedObservation(session, cursor, prev.pushed.get(session.id)),
          },
          epoch: cursor.epoch,
        };
      });
    },
    [noteSeen],
  );

  // Partial status pushes do not refresh recovery admission. Wait for a full canonical row.
  const recoveryCurrentIds = !state.observationCurrent
    ? []
    : state.sessions
        .filter((session) => {
          const observed = state.observedById[session.id];
          const held = state.pushed.get(session.id);
          return (
            !!observed &&
            !observed.floorOnly &&
            observed.epoch === state.epoch &&
            (!held || (held.cursor.epoch === observed.epoch && !outranks(held, observed)))
          );
        })
        .map((session) => session.id);

  const beginStopAttempt = useCallback((id: string) => {
    const request = stopRequest(id, ++nextStopAttempt.current);
    setState((prev) => ({
      ...prev,
      stopAttemptsById: {
        ...prev.stopAttemptsById,
        [id]: { id: request.id, request, runtimeEpoch: prev.epoch, confirmed: false },
      },
    }));
    return request;
  }, []);

  // A definite refusal settles this attempt without proving a Stop. A lost response cannot.
  const refuseStopAttempt = useCallback((id: string, request: StopRequest) => {
    if (request.sessionId !== id) return;
    request.finish({ kind: "refused" });
    // A provisional receipt fenced by a push can still be refused in the current slot.
    // The signal never retroactively changes a received reply in another episode.
    setState((prev) => {
      const pending = prev.stopAttemptsById[id];
      if (pending?.request !== request || pending.confirmed || pending.settled) return prev;
      return {
        ...prev,
        stopAttemptsById: {
          ...prev.stopAttemptsById,
          [id]: { id: pending.id, runtimeEpoch: pending.runtimeEpoch, confirmed: false, settled: { kind: "refused" } },
        },
      };
    });
  }, []);

  const completeStopAttempt = useCallback(
    (id: string, request: StopRequest, mutation: SessionMutation | null) => {
      if (request.sessionId !== id || !mutation || mutation.session.id !== id || mutation.cursor.revision === 0n)
        return;
      const identifiedReceipt =
        stoppedObservation(mutation.session, mutation.cursor, undefined) === true &&
        mutation.session.acp_worker_state === "absent" &&
        Number.isSafeInteger(mutation.session.lifecycle_generation) &&
        typeof mutation.session.created_at === "string" &&
        mutation.session.created_at.length > 0 &&
        typeof mutation.session.profile === "string" &&
        mutation.session.profile.length > 0
          ? {
              cursor: mutation.cursor,
              generation: mutation.session.lifecycle_generation,
              createdAt: mutation.session.created_at,
              profile: mutation.session.profile,
            }
          : undefined;
      request.finish({ kind: "received", receipt: identifiedReceipt });
      if (request.getReply()?.kind === "refused") return;
      const attempt = request.id;
      applySessionMutation(mutation, attempt);
      setState((prev) => {
        const pending = prev.stopAttemptsById[id];
        const observed = prev.observedById[id];
        const current = prev.sessions.find((row) => row.id === id);
        if (
          pending?.id !== attempt ||
          pending.confirmed ||
          pending.settled ||
          pending.runtimeEpoch === null ||
          pending.runtimeEpoch !== prev.epoch ||
          mutation.cursor.epoch !== prev.epoch ||
          observed?.epoch !== prev.epoch ||
          observed.revision < mutation.cursor.revision ||
          !current ||
          stoppedObservation(mutation.session, mutation.cursor, undefined) !== true
        )
          return prev;
        const held = prev.pushed.get(id);
        // A covering read may beat the Stop response. Settle the successful receipt against
        // that row now, using precisely the same fence as a later covering poll.
        if (observed.revision > mutation.cursor.revision) {
          const receipt = pending.receipt ?? identifiedReceipt;
          if (receipt) {
            const candidate = { ...pending, receipt };
            // A metadata answer or pushed status may make the current row incomplete even though
            // its cursor floor is known. Wait for a covering full row instead of comparing it.
            const covered =
              prev.stoppedById[id] === undefined
                ? candidate
                : coverStopReceipt(candidate, current, observed, prev.stoppedById[id], held);
            return { ...prev, stopAttemptsById: { ...prev.stopAttemptsById, [id]: covered } };
          }
          // Preserve the existing conservative fallback for a legacy/incomplete response.
          if (
            !Number.isSafeInteger(mutation.session.lifecycle_generation) ||
            current.lifecycle_generation !== mutation.session.lifecycle_generation ||
            current.created_at !== mutation.session.created_at ||
            current.profile !== mutation.session.profile
          )
            return prev;
        }
        if (prev.stoppedById[id] === true && stoppedObservation(mutation.session, mutation.cursor, held) === true)
          return {
            ...prev,
            stopAttemptsById: { ...prev.stopAttemptsById, [id]: confirmedStop(pending) },
          };
        // A status-only push or a legacy metadata answer may fence the successful receipt.
        // Keep only a fully identified candidate, never confirm it from an unknown observation.
        if (
          !pending.receipt &&
          identifiedReceipt &&
          (prev.stoppedById[id] === undefined || (held && outranks(held, mutation.cursor)))
        ) {
          return {
            ...prev,
            stopAttemptsById: { ...prev.stopAttemptsById, [id]: { ...pending, receipt: identifiedReceipt } },
          };
        }
        return prev;
      });
    },
    [applySessionMutation],
  );

  const observedById = useMemo(() => {
    const rows = { ...state.observedById };
    for (const id of Object.keys(rows)) {
      if (rows[id]?.floorOnly) delete rows[id];
    }
    return rows;
  }, [state.observedById]);

  return {
    sessions: state.sessions,
    recoveryCurrentIds,
    observedById,
    stoppedById: state.stoppedById,
    stopAttemptsById: state.stopAttemptsById,
    beginStopAttempt,
    completeStopAttempt,
    refuseStopAttempt,
    runtimeEpoch: state.epoch,
    workspaceOrdering,
    repositoryOrder,
    sidebarView,
    polledSidebarView,
    groupOrder,
    hiddenGroups,
    moveGroup,
    changeOrdering,
    orderingSaving,
    changeSidebarView,
    onSharedRead,
    onSessionRead,
    onTrashRead,
    error,
    loaded,
    trashedCount,
    incomplete,
    // A restart installs a new epoch whose trash is unread, so a link to a trashed session must wait for it.
    trashLoaded: trashEpoch !== null && trashEpoch === state.epoch,
    trashError,
    loadTrash,
    injectSession,
    setSessionStatus,
    clearDeletingStatus,
    applySession,
    applySessionMutation,
    refresh,
    retry,
    applyPushedStatus,
  };
}
