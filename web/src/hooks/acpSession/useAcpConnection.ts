// ACP WebSocket lifecycle: replay catch-up, backoff reconnect, liveness watchdog, and older-history paging.

import { useCallback, useEffect, useRef, useState, type Dispatch, type RefObject } from "react";
import {
  emptyAcpState,
  isProviderSwitchOutcome,
  type ProviderSwitchOutcome,
  type AcpFrame,
  type AcpState,
  type ReducedState,
  type TranscriptDelta,
  type TranscriptRow,
  type ActivityRow,
} from "../../lib/acpTypes";
import { fetchProviderSwitchOutcome } from "../../lib/api";
import { getOrCreateDeviceBindingSecret } from "../../lib/deviceBinding";
import { getToken } from "../../lib/token";
import { hiddenLongEnough, listen } from "../domEvents";
import { useLatestRef } from "../useLatestRef";
import { useOnline } from "../useOnline";
import { toActivityRows, transcriptDeltaAction, type Action } from "./reducer";
import { fetchOlderPage, fetchReplay, recoverFromLostCursor, reloadTailAfterBoundedReset } from "./replay";
import { RUNTIME_PROTOCOL_VERSION } from "../../lib/generated/runtimeProtocol";
import { cacheGet } from "./stateCache";

export type ConnectionStatus = "connecting" | "open" | "closed" | "error";

export const ACP_MAX_RETRIES = 7;
const ACP_RETRY_BASE_MS = 1000;
const ACP_RETRY_CAP_MS = 30000;
/** Backoff 1s, 2s, 4s, 8s, 16s, then 30s. */
export function acpRetryDelayMs(attempt: number): number {
  return Math.min(ACP_RETRY_CAP_MS, ACP_RETRY_BASE_MS * 2 ** Math.max(0, attempt - 1));
}

// The server sends a heartbeat every 30s. A proxy RST can leave a socket OPEN but dead, so a
// socket silent past this window is redialed. It stays under the daemon's 90s pong reaper.
const ACP_WS_WATCHDOG_INTERVAL_MS = 15000;
export const ACP_WS_STALE_MS = 75000;

// Each dial phase (replay catch-up, then socket handshake) gets this long. Mobile networks can leave
// a request or handshake hanging for minutes after a resume, which would stall the whole retry loop.
export const ACP_DIAL_TIMEOUT_MS = 10000;

type ServerMessage =
  | AcpFrame
  | { kind: "lagged"; skipped?: number }
  | { kind: "cursor_outside_retained_history" }
  | { kind: "heartbeat" }
  | { kind: "provider_switch_outcome"; outcome: ProviderSwitchOutcome }
  | { kind: "provider_switch_unavailable"; switch_id: string; reason: string }
  | { kind: "protocol"; version?: number }
  | {
      kind: "reduced_state";
      seq?: number;
      state?: ReducedState;
      unchanged?: string[];
    }
  | {
      kind: "transcript_snapshot";
      rows?: TranscriptRow[];
      seq?: number;
      /** Exclusive lower event bound of `rows`. */
      base_seq?: number;
      /** A bounded reset: rows at or below `base_seq` are older history to page over REST. */
      has_more_history?: boolean;
    }
  | { kind: "transcript_delta"; seq?: number; delta?: TranscriptDelta };

function closeQuietly(ws: WebSocket): void {
  try {
    ws.close();
  } catch {
    // Already closed.
  }
}

export function acpSocketProtocols(): string[] {
  const token = getToken();
  let bindingSecret: string | null = null;
  try {
    bindingSecret = getOrCreateDeviceBindingSecret();
  } catch {
    // Storage or crypto unavailable; the server rejects the upgrade and login surfaces why.
  }
  const protocols = ["aoe-auth"];
  if (token) protocols.push(token);
  if (bindingSecret) protocols.push(`aoe-device.${bindingSecret}`);
  return protocols;
}

export function useAcpConnection(
  sessionId: string | null,
  sessionIdRef: RefObject<string | null>,
  state: AcpState,
  dispatch: Dispatch<Action>,
) {
  const [status, setStatus] = useState<ConnectionStatus>("connecting");
  const [reconnecting, setReconnecting] = useState(false);
  const [retryCount, setRetryCount] = useState(0);
  const [hasMoreOlder, setHasMoreOlder] = useState(false);
  const [loadingOlder, setLoadingOlder] = useState(false);
  const [hasEverOpened, setHasEverOpened] = useState(false);
  // A replay delivered events while the socket was not open, so history is live over HTTP only.
  const [replayedWhileDown, setReplayedWhileDown] = useState(false);
  // The current dial has delivered an authoritative reduced_state; until then cached pending state may be stale.
  const [snapshotSeen, setSnapshotSeen] = useState(false);

  const lastSeqRef = useLatestRef(state.lastSeq);
  const oldestSeqRef = useLatestRef(state.oldestSeq);
  const hasMoreOlderRef = useLatestRef(hasMoreOlder);
  const loadingOlderRef = useRef(false);
  const olderAbortRef = useRef<AbortController | null>(null);
  const wsRef = useRef<WebSocket | null>(null);
  // True while a dial is replaying, before its socket exists.
  const dialingRef = useRef(false);
  const hiddenAtRef = useRef(0);
  const retryCountRef = useRef(0);
  const retryTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const connectRef = useRef<(() => void) | null>(null);
  // Bumped per dial; handlers of a superseded dial must not touch the current socket.
  const dialGenRef = useRef(0);
  // Aborted when a newer replay, a dial timeout or teardown supersedes the in-flight one.
  const replayAbortRef = useRef<AbortController | null>(null);
  const lastServerMsgRef = useRef(0);
  // Last applied frame or submit, polled by the force-end-turn affordance without re-rendering.
  const lastActivityRef = useRef(0);
  // Setters behind a ref: the socket handlers below are not an external-store subscription.
  const settersRef = useRef({
    setStatus,
    setReconnecting,
    setRetryCount,
    setHasEverOpened,
    setReplayedWhileDown,
    setLoadingOlder,
    setSnapshotSeen,
    setHasMoreOlder,
  });

  const clearRetryTimers = useCallback(() => {
    if (retryTimerRef.current) {
      clearTimeout(retryTimerRef.current);
      retryTimerRef.current = null;
    }
  }, []);

  const redial = useCallback(() => {
    retryCountRef.current = 0;
    setReconnecting(false);
    setRetryCount(0);
    clearRetryTimers();
    connectRef.current?.();
  }, [clearRetryTimers]);

  const tryAutoReconnect = useCallback(() => {
    if (dialingRef.current) return;
    const ready = wsRef.current?.readyState;
    if (ready === WebSocket.CONNECTING) return;
    // An OPEN socket only counts as alive while it keeps hearing from the server.
    if (ready === WebSocket.OPEN && Date.now() - lastServerMsgRef.current < ACP_WS_STALE_MS) return;
    redial();
  }, [redial]);

  useEffect(() => {
    const id = setInterval(() => {
      if (wsRef.current?.readyState === WebSocket.OPEN) tryAutoReconnect();
    }, ACP_WS_WATCHDOG_INTERVAL_MS);
    return () => clearInterval(id);
  }, [tryAutoReconnect]);

  const isOnline = useOnline();

  useEffect(() => {
    const onHide = () => {
      if (hiddenAtRef.current === 0) hiddenAtRef.current = Date.now();
    };
    const onResume = () => {
      if (document.visibilityState !== "visible") return;
      const hiddenAt = hiddenAtRef.current;
      hiddenAtRef.current = 0;
      // A socket the browser still reports OPEN or CONNECTING can be dead after a suspend.
      if (hiddenLongEnough(hiddenAt)) redial();
      else tryAutoReconnect();
    };
    const onVisibility = () => {
      if (document.visibilityState === "hidden") {
        onHide();
        return;
      }
      onResume();
    };
    const stopVisibility = listen(onVisibility, [document, "visibilitychange"]);
    const stopPagehide = listen(onHide, [window, "pagehide"]);
    const stopPageshow = listen(onResume, [window, "pageshow"]);
    return () => {
      stopVisibility();
      stopPagehide();
      stopPageshow();
    };
  }, [redial, tryAutoReconnect]);

  const prevOnlineRef = useRef(isOnline);
  useEffect(() => {
    if (!prevOnlineRef.current && isOnline) tryAutoReconnect();
    prevOnlineRef.current = isOnline;
  }, [isOnline, tryAutoReconnect]);

  const loadOlder = useCallback(async () => {
    const sid = sessionIdRef.current;
    const before = oldestSeqRef.current;
    if (!sid || before <= 0 || loadingOlderRef.current || !hasMoreOlderRef.current) return;
    loadingOlderRef.current = true;
    setLoadingOlder(true);
    const controller = new AbortController();
    olderAbortRef.current = controller;
    try {
      const more = await fetchOlderPage(sid, before, dispatch, controller.signal);
      if (more !== null && !controller.signal.aborted) setHasMoreOlder(more);
    } catch {
      // Keep hasMoreOlder; the next scroll-up retries.
    } finally {
      // A reset aborts this load and already cleared the loading state for the new history.
      if (!controller.signal.aborted) {
        loadingOlderRef.current = false;
        setLoadingOlder(false);
      }
    }
  }, [dispatch, sessionIdRef, oldestSeqRef, hasMoreOlderRef]);

  const [trackedSessionId, setTrackedSessionId] = useState(sessionId);
  if (sessionId !== trackedSessionId) {
    setTrackedSessionId(sessionId);
    setStatus(sessionId ? "connecting" : "closed");
    setReconnecting(false);
    setRetryCount(0);
    setHasMoreOlder(false);
    setLoadingOlder(false);
    setHasEverOpened(false);
    setReplayedWhileDown(false);
    setSnapshotSeen(false);
  }

  useEffect(() => {
    const cached = sessionId ? cacheGet(sessionId) : undefined;
    loadingOlderRef.current = false;
    olderAbortRef.current?.abort();
    lastSeqRef.current = cached?.lastSeq ?? 0;
    oldestSeqRef.current = cached?.oldestSeq ?? 0;
    if (!sessionId) return;
    dispatch({ kind: "hydrate", state: cached ?? emptyAcpState() });
    retryCountRef.current = 0;
    let cancelled = false;
    const {
      setStatus,
      setReconnecting,
      setLoadingOlder,
      setRetryCount,
      setHasEverOpened,
      setReplayedWhileDown,
      setSnapshotSeen,
      setHasMoreOlder,
    } = settersRef.current;

    const scheduleReconnect = () => {
      if (cancelled) return;
      if (retryCountRef.current >= ACP_MAX_RETRIES) {
        setReconnecting(false);
        setRetryCount(retryCountRef.current);
        return;
      }
      const attempt = ++retryCountRef.current;
      setReconnecting(true);
      setRetryCount(attempt);
      clearRetryTimers();
      retryTimerRef.current = setTimeout(() => connectRef.current?.(), acpRetryDelayMs(attempt));
    };

    // A reset starts a new history: an older page read from the old one must not land on it.
    const resetAware: Dispatch<Action> = (action) => {
      if (action.kind === "reset" || action.kind === "drop_rows") {
        olderAbortRef.current?.abort();
        loadingOlderRef.current = false;
        setLoadingOlder(false);
      }
      dispatch(action);
    };

    const startReplay = (): {
      done: Promise<void>;
      abort: () => void;
      delivered: () => boolean;
    } => {
      replayAbortRef.current?.abort();
      const controller = new AbortController();
      replayAbortRef.current = controller;
      // Pages land one by one, so a later failure or the dial timeout must not hide what already did. Only a
      // frame past the starting cursor counts: the forward request re-reads an overlap window of known events.
      const startSeq = lastSeqRef.current;
      let delivered = false;
      const track: Dispatch<Action> = (action) => {
        if (action.kind === "frames" && action.frames.some((frame) => frame.seq > startSeq)) delivered = true;
        resetAware(action);
      };
      return {
        done: fetchReplay(sessionId, lastSeqRef, oldestSeqRef.current, track, setHasMoreOlder, controller.signal),
        abort: () => controller.abort(),
        delivered: () => delivered,
      };
    };

    // While a lost-cursor tail reload is in flight it is the ordered baseline: the socket snapshot is held as a
    // fallback and live actions wait, so neither lands before the tail.
    let recovering = false;
    let awaitingSnapshot = false;
    let fallback: { rows: ActivityRow[]; seq?: number } | null = null;
    let held: { action: Action; seq?: number }[] = [];
    // Head of the committed tail's rows. Deltas at or below it are already rendered, including socket catch-up replays.
    let rowsWatermark = -1;
    let tailOldest = 0;
    let recoveryGen = 0;
    let tailTimer: ReturnType<typeof setTimeout> | undefined;
    const clearRecovery = () => {
      clearTimeout(tailTimer);
      recoveryGen += 1;
      recovering = false;
      awaitingSnapshot = false;
      fallback = null;
      held = [];
      rowsWatermark = -1;
      tailOldest = 0;
    };
    // A snapshot read at or before the tail's head can hold older copies of rows the tail already has.
    const snapshotAction = (rows: ActivityRow[], seq?: number): Action => ({
      kind: "transcript_snapshot",
      rows,
      keepExisting: seq !== undefined && seq <= rowsWatermark,
    });
    const gated = (action: Action, seq?: number) => {
      if (seq !== undefined && seq <= rowsWatermark) return;
      if (recovering) held.push({ action, seq });
      else dispatch(action);
    };

    // Held live actions replay in order once recovery ends, with the held snapshot merged around the tail first.
    // `boundBase` marks a bounded reset: rows the tail failed to replace are stale, so they go before the snapshot.
    const startTailRecovery = (
      reload: (signal: AbortSignal, onCommitted: (rowsHead: number, oldestSeq: number) => void) => Promise<boolean>,
      boundBase?: number,
    ) => {
      replayAbortRef.current?.abort();
      const controller = new AbortController();
      replayAbortRef.current = controller;
      clearRecovery();
      const gen = recoveryGen;
      recovering = true;
      let finished = false;
      const finish = (committed: boolean) => {
        if (cancelled || gen !== recoveryGen || finished) return;
        finished = true;
        clearTimeout(tailTimer);
        recovering = false;
        const unbridged = boundBase !== undefined && !committed;
        if (unbridged) resetAware({ kind: "drop_rows" });
        // A snapshot ending below the tail (even adjacent to it) would append its older rows after the newer ones.
        const snap = fallback;
        const belowTail = committed && snap?.seq !== undefined && tailOldest > snap.seq;
        if (snap && !belowTail) dispatch(snapshotAction(snap.rows, snap.seq));
        fallback = null;
        // Without the tail, base_seq is the only hint of where older history ends.
        if (unbridged) {
          dispatch({ kind: "frames", frames: [], oldestSeq: boundBase + 1 });
          setHasMoreOlder(true);
        }
        const queued = held;
        held = [];
        // The committed tail already holds every row up to its head, so replaying an older delta would reorder it.
        queued.forEach(({ action, seq }) => {
          if (seq !== undefined && seq <= rowsWatermark) return;
          dispatch(action);
        });
      };
      // A stalled tail request must not hold the transcript; aborting it lets the snapshot fallback apply.
      tailTimer = setTimeout(() => controller.abort(), ACP_DIAL_TIMEOUT_MS);
      const onCommitted = (rowsHead: number, oldestSeq: number) => {
        if (cancelled || gen !== recoveryGen) return;
        rowsWatermark = rowsHead;
        tailOldest = oldestSeq;
        finish(true);
      };
      void reload(controller.signal, onCommitted).then(finish);
    };

    // REST repairs a missed projection, but must never overwrite a socket snapshot
    // received while the read was in flight (revisions only order one operation).
    let outcomeEpoch = 0;
    let outcomeRead: AbortController | null = null;
    // Distinct switch ids have no comparable clock across HTTP and WS. A
    // REST fallback ahead of the socket is provisional until that stream sees
    // its id; verify a conflicting socket snapshot with a fresh latest read.
    let restOutcomeId: string | null = null;
    let socketOutcomeId: string | null = null;
    const refreshOutcome = () => {
      outcomeRead?.abort();
      const controller = new AbortController();
      outcomeRead = controller;
      const epoch = outcomeEpoch;
      void fetchProviderSwitchOutcome(sessionId, "latest", controller.signal).then(
        (outcome) => {
          if (cancelled || controller.signal.aborted || epoch !== outcomeEpoch) return;
          restOutcomeId = outcome && outcome.switch_id !== socketOutcomeId ? outcome.switch_id : null;
          dispatch(outcome ? { kind: "provider_switch_outcome", outcome } : { kind: "provider_switch_unavailable" });
        },
        () => {
          // Keep the last durable snapshot; connection status reports transport loss.
        },
      );
    };

    const handleMessage = (data: ServerMessage) => {
      const kind = typeof data === "object" && data !== null && "kind" in data ? data.kind : undefined;
      switch (kind) {
        case "provider_switch_outcome": {
          if (!("outcome" in data) || !isProviderSwitchOutcome(data.outcome)) return;
          const { outcome } = data;
          if (outcome.session_id !== sessionId) return;
          outcomeEpoch += 1;
          socketOutcomeId = outcome.switch_id;
          if (restOutcomeId && restOutcomeId !== socketOutcomeId) {
            refreshOutcome();
            return;
          }
          restOutcomeId = null;
          dispatch({ kind: "provider_switch_outcome", outcome });
          return;
        }
        case "provider_switch_unavailable": {
          if ("switch_id" in data && typeof data.switch_id === "string" && "reason" in data) {
            outcomeEpoch += 1;
            dispatch({
              kind: "provider_switch_unavailable",
              switchId: data.switch_id,
              temporary: data.reason !== "not_recorded",
            });
          }
          return;
        }
        case "heartbeat":
          return;
        case "lagged":
          refreshOutcome();
          dispatch({ kind: "native_authority_pending" });
          setSnapshotSeen(false);
          dispatch({
            kind: "lagged",
            skipped: (data as { skipped?: number }).skipped ?? 0,
          });
          void startReplay();
          return;
        case "cursor_outside_retained_history":
          refreshOutcome();
          startTailRecovery((signal, onCommitted) =>
            recoverFromLostCursor(sessionId, lastSeqRef, resetAware, setHasMoreOlder, signal, onCommitted),
          );
          awaitingSnapshot = true;
          return;
        case "reduced_state": {
          const {
            state: reduced,
            unchanged,
            seq,
          } = data as { seq?: number; state?: ReducedState; unchanged?: string[] };
          if (!reduced) return;
          lastActivityRef.current = Date.now();
          setSnapshotSeen(true);
          dispatch({
            kind: "reduced_state",
            state: reduced,
            unchanged: unchanged ?? [],
            seq,
          });
          return;
        }
        case "transcript_snapshot": {
          const {
            rows: raw,
            seq,
            base_seq: baseSeq,
            has_more_history: hasMoreHistory,
          } = data as {
            rows?: TranscriptRow[];
            seq?: number;
            base_seq: number;
            has_more_history?: boolean;
          };
          const rows = toActivityRows(raw ?? [], sessionId);
          lastActivityRef.current = Date.now();
          if (hasMoreHistory) {
            // The rows held may leave a gap below base_seq, so the tail replaces them and older rows page in.
            awaitingSnapshot = false;
            startTailRecovery(
              (signal, onCommitted) =>
                reloadTailAfterBoundedReset(sessionId, lastSeqRef, resetAware, setHasMoreOlder, signal, onCommitted),
              baseSeq,
            );
            fallback = { rows, seq };
            return;
          }
          if (awaitingSnapshot) {
            awaitingSnapshot = false;
            if (recovering) {
              fallback = { rows, seq };
              return;
            }
          }
          dispatch(snapshotAction(rows, seq));
          return;
        }
        case "transcript_delta": {
          const { delta, seq } = data as { delta?: TranscriptDelta; seq?: number };
          const act = delta ? transcriptDeltaAction(delta, sessionId) : null;
          if (!act) return;
          lastActivityRef.current = Date.now();
          gated(act, seq);
          return;
        }
      }
      if (typeof data === "object" && data !== null && "session_id" in data && "event" in data) {
        lastActivityRef.current = Date.now();
        gated({ kind: "frame", frame: data as AcpFrame });
      }
    };

    const connect = () => {
      if (cancelled) return;
      clearRetryTimers();
      outcomeRead?.abort();
      restOutcomeId = null;
      socketOutcomeId = null;
      dialGenRef.current += 1;
      clearRecovery();
      dialingRef.current = true;
      if (wsRef.current) {
        closeQuietly(wsRef.current);
        wsRef.current = null;
      }
      const myGen = dialGenRef.current;
      const isCurrentDial = () => !cancelled && dialGenRef.current === myGen;
      setStatus("connecting");
      setSnapshotSeen(false);
      dispatch({ kind: "native_authority_pending" });
      void (async () => {
        // Replay is best effort and the socket's `since=` covers the gap, so a hung fetch must not block the dial.
        // On timeout the replay is aborted so a late snapshot cannot overwrite rows the socket has since updated.
        const replay = startReplay();
        let replayTimer: ReturnType<typeof setTimeout> | undefined;
        await Promise.race([
          replay.done,
          new Promise<void>((resolve) => {
            replayTimer = setTimeout(() => {
              replay.abort();
              resolve();
            }, ACP_DIAL_TIMEOUT_MS);
          }),
        ]);
        clearTimeout(replayTimer);
        if (!isCurrentDial()) return;
        if (replay.delivered()) setReplayedWhileDown(true);
        dialingRef.current = false;
        const protocol = window.location.protocol === "https:" ? "wss" : "ws";
        const url = `${protocol}://${window.location.host}/sessions/${encodeURIComponent(sessionId)}/acp/ws?since=${lastSeqRef.current}&handoffs=1&protocol=${RUNTIME_PROTOCOL_VERSION}`;
        const ws = new WebSocket(url, acpSocketProtocols());
        wsRef.current = ws;
        let opened = false;
        const handshakeTimer = setTimeout(() => {
          if (!isCurrentDial() || opened) return;
          ws.onclose = null;
          closeQuietly(ws);
          wsRef.current = null;
          dialingRef.current = false;
          setStatus("closed");
          scheduleReconnect();
        }, ACP_DIAL_TIMEOUT_MS);
        // The socket counts as open only once the daemon's hello names this bundle's protocol.
        const markOpen = () => {
          clearTimeout(handshakeTimer);
          opened = true;
          refreshOutcome();
          setStatus("open");
          setHasEverOpened(true);
          setReplayedWhileDown(false);
          lastServerMsgRef.current = Date.now();
          retryCountRef.current = 0;
          setReconnecting(false);
          setRetryCount(0);
        };
        ws.onopen = () => {
          if (!isCurrentDial()) closeQuietly(ws);
        };
        ws.onerror = () => {
          if (!isCurrentDial()) return;
          setStatus("error");
          dispatch({ kind: "native_authority_pending" });
          setSnapshotSeen(false);
        };
        ws.onclose = () => {
          clearTimeout(handshakeTimer);
          if (!isCurrentDial()) return;
          dispatch({ kind: "native_authority_pending" });
          setStatus("closed");
          setSnapshotSeen(false);
          wsRef.current = null;
          scheduleReconnect();
        };
        let refused = false;
        const refuse = () => {
          refused = true;
          closeQuietly(ws);
        };
        ws.onmessage = (ev) => {
          if (!isCurrentDial() || refused) return;
          let data: ServerMessage;
          try {
            data = JSON.parse(ev.data) as ServerMessage;
          } catch {
            // An unparseable first frame is not a hello; later malformed frames are ignored.
            if (!opened) refuse();
            return;
          }
          if (!opened) {
            // A peer that sends anything but a matching hello is a different protocol.
            if (
              typeof data === "object" &&
              data !== null &&
              "kind" in data &&
              data.kind === "protocol" &&
              data.version === RUNTIME_PROTOCOL_VERSION
            )
              markOpen();
            else refuse();
            return;
          }
          lastServerMsgRef.current = Date.now();
          try {
            handleMessage(data);
          } catch {
            // Ignore malformed frames.
          }
        };
      })();
    };
    connectRef.current = connect;
    connect();

    return () => {
      cancelled = true;
      outcomeRead?.abort();
      dialingRef.current = false;
      clearTimeout(tailTimer);
      dialGenRef.current += 1;
      replayAbortRef.current?.abort();
      replayAbortRef.current = null;
      clearRetryTimers();
      if (wsRef.current) closeQuietly(wsRef.current);
      wsRef.current = null;
      connectRef.current = null;
    };
  }, [sessionId, dispatch, clearRetryTimers, lastSeqRef, oldestSeqRef]);

  const manualReconnect = useCallback(() => {
    setReconnecting(false);
    redial();
  }, [redial]);

  return {
    status,
    reconnecting,
    retryCount,
    manualReconnect,
    hasEverOpened,
    replayedWhileDown,
    snapshotSeen,
    loadOlder,
    hasMoreOlder,
    loadingOlder,
    lastActivityRef,
  };
}
