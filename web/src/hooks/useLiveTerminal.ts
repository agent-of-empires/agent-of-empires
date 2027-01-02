import { useCallback, useEffect, useEffectEvent, useLayoutEffect, useRef, useState } from "react";
import { useSnapshotStore } from "./useSnapshotStore";
import { hiddenLongEnough, listen, RESUME_DIAL_GRACE_MS } from "./domEvents";
import { getOrCreateDeviceBindingSecret } from "../lib/deviceBinding";
import { getToken } from "../lib/token";
import { buttonMouseBytes, wheelMouseBytes } from "../lib/liveMouse";
import { createFrameInflater, supportsFrameDeflate, type FrameInflater } from "../lib/frameStream";
import { MAX_RETRIES, retryDelayMs } from "../lib/wsBackoff";
import { reportTelemetrySeen } from "../lib/api";
import type { LiveClientMessage, LivePane0, LiveServerMessage, RecoveryPasteOutcome } from "../lib/generated/liveWire";

export type { LiveCursor, LivePane0 as LivePaneRect } from "../lib/generated/liveWire";

const encodeControl = (message: LiveClientMessage) => JSON.stringify(message);

// Mirrors CLOSE_CODE_PTY_DEAD in src/server/pane.rs.
const CLOSE_CODE_PTY_DEAD = 4001;
const MAX_PENDING_INPUT_BYTES = 64 * 1024;
// A close handshake can stall for a minute on a dead network, so a redial stops waiting for it.
const REDIAL_CLOSE_TIMEOUT_MS = 2000;
// A resumed socket silent for this long is dead, whatever its readyState claims.
const RESUME_PROBE_MS = 3000;
// An old daemon may not answer, and a silent socket can remain OPEN.
const RECOVERY_PASTE_TIMEOUT_MS = 30_000;

export interface LiveStats {
  frames: number;
  patches: number;
  wireBytes: number;
  resyncs: number;
}

type FrameMessage = Extract<LiveServerMessage, { type: "frame" }>;

export type LiveFrame = Omit<FrameMessage, "type" | "seq" | "pane0"> & {
  lines?: string[];
  seq?: number;
  receivedAt?: number;
  pane0?: LivePane0 | null;
};

export interface LiveTerminalState {
  connected: boolean;
  reconnecting: boolean;
  retryCount: number;
  frame: LiveFrame | null;
  reading: boolean;
  isOwner: boolean;
  ownerKnown: boolean;
  /** Which kind of window holds control, when this socket isn't the owner and the Daemon says (#5543). */
  ownerKind: LiveOwnerKind | null;
  transport: "grid" | "snapshot" | null;
  launchAtDial?: string;
  agentLaunchAt?: string;
  /** Why the server is on the snapshot fallback, when it said. */
  transportReason: "pipe_owned" | null;
  /** The agent exited and left a dead pane; redialing cannot help until it is restarted. */
  paneDead: boolean;
  stats: LiveStats;
}

const INITIAL_STATE: LiveTerminalState = {
  connected: false,
  reconnecting: false,
  retryCount: 0,
  frame: null,
  reading: false,
  isOwner: false,
  ownerKnown: false,
  ownerKind: null,
  transport: null,
  transportReason: null,
  paneDead: false,
  stats: { frames: 0, patches: 0, wireBytes: 0, resyncs: 0 },
};

export type LiveOwnerKind = "web" | "tui";
type InputFailure = "disconnected" | "not_owner" | "unconfirmed";

/** `size_owner.owner` arrives with #5543; any other value reads as unknown. */
function ownerKindOf(msg: object): LiveOwnerKind | null {
  const owner = (msg as { owner?: unknown }).owner;
  return owner === "web" || owner === "tui" ? owner : null;
}

export function useLiveTerminal(
  targetId: string | null,
  readOnly: boolean,
  wsPath: string = "live-ws",
  onClipboard?: (text: string) => void,
  /** The server confirmed this socket's grid transport, so it holds the pane pipe. */
  onGridTransport?: () => void,
  onInputFailure?: (reason: InputFailure) => void,
  agent?: { errorHeld: boolean; starting: boolean; launchAt?: string; recoveryOnly?: boolean },
) {
  const { state, read, setState } = useSnapshotStore(() => INITIAL_STATE);
  const handleClipboard = useEffectEvent((text: string, launchAt?: string) => {
    if (readOnly || agent?.errorHeld || !text) return;
    if (agent?.launchAt === state.launchAtDial || agent?.launchAt === launchAt) onClipboard?.(text);
  });
  const handleGridTransport = useEffectEvent(() => onGridTransport?.());
  const handleInputFailure = useEffectEvent((reason: InputFailure) => onInputFailure?.(reason));
  const wsRef = useRef<WebSocket | null>(null);
  const recoveryRequestId = useRef(0);
  const recoveryPaste = useRef<{
    ws: WebSocket;
    id: number;
    finish: (outcome: RecoveryPasteOutcome) => void;
  } | null>(null);
  const retryTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const retryCountRef = useRef(0);
  // The live socket a user redial closed; its onclose reconnects instead of backing off.
  const redialRef = useRef<WebSocket | null>(null);
  // A tap arms the next socket to open, including retries while write access remains.
  const claimOnOpenRef = useRef(false);
  const connectRef = useRef<(() => void) | null>(null);
  const desiredRef = useRef<{
    resize: { cols: number; rows: number } | null;
    window: number | null;
    fast: boolean;
  }>({ resize: null, window: null, fast: true });
  const readingRef = useRef(false);
  const telemetrySeenRef = useRef(false);
  // Binary keystrokes and JSON paste messages, in send order.
  const pendingInputRef = useRef<(Uint8Array<ArrayBuffer> | string)[]>([]);
  const firstSocketRef = useRef<WebSocket | null>(null);
  // Hold input until the server confirms this connection owns the pane.
  const ownerKnownRef = useRef(false);
  const claimAfterResizeRef = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  const pendingClaimRef = useRef<(() => void) | null>(null);
  const cancelDeferredClaim = useCallback(() => {
    clearTimeout(claimAfterResizeRef.current);
    claimAfterResizeRef.current = undefined;
    pendingClaimRef.current = null;
  }, []);
  const sessionId = agent?.errorHeld && !agent.recoveryOnly && !state.paneDead ? null : targetId;
  const recoveryWriterRef = useRef<WebSocket | null>(null);
  const [canRetryExistingWriter, setCanRetryExistingWriter] = useState(false);
  const previousRecoveryMode = useRef(false);
  const agentRef = useRef(agent);
  const readOnlyRef = useRef(readOnly);
  useLayoutEffect(() => {
    const wasRecoveryOnly = agentRef.current?.recoveryOnly;
    agentRef.current = agent;
    const listed = agent?.launchAt;
    const replaced =
      state.connected &&
      listed &&
      (state.launchAtDial || state.transport) &&
      listed !== state.launchAtDial &&
      (!state.transport || listed !== state.agentLaunchAt);
    if (!agent?.recoveryOnly || replaced || !state.connected || !state.isOwner) {
      recoveryWriterRef.current = null;
    } else if (
      !wasRecoveryOnly &&
      !readOnlyRef.current &&
      ownerKnownRef.current &&
      wsRef.current?.readyState === WebSocket.OPEN
    ) {
      recoveryWriterRef.current = wsRef.current;
    }
    setCanRetryExistingWriter(recoveryWriterRef.current !== null);
    readOnlyRef.current = readOnly || !!agent?.errorHeld || !!replaced;
    if (readOnlyRef.current) {
      pendingInputRef.current = [];
      if (readOnly) desiredRef.current.resize = null;
      claimOnOpenRef.current = false;
      cancelDeferredClaim();
    }
  }, [
    readOnly,
    agent,
    state.connected,
    state.launchAtDial,
    state.transport,
    state.agentLaunchAt,
    state.isOwner,
    cancelDeferredClaim,
  ]);

  const sendIfOpen = useCallback((data: string | ArrayBufferView<ArrayBuffer>) => {
    const ws = wsRef.current;
    if (ws?.readyState === WebSocket.OPEN) ws.send(data);
  }, []);

  const sendMutationIfOpen = useCallback(
    (data: string | ArrayBufferView<ArrayBuffer>) => {
      if (!readOnlyRef.current) sendIfOpen(data);
    },
    [sendIfOpen],
  );

  /** Waits for `ws` to close so the server releases its size claim, then redials; a stalled close still
   *  redials on the deadline. The next socket's claim is whatever a tap armed. */
  const closeAndRedial = useCallback(
    (ws: WebSocket, reconnecting: boolean) => {
      redialRef.current = ws;
      setState((prev) => ({ ...prev, retryCount: 0 }));
      retryTimerRef.current = setTimeout(() => {
        if (redialRef.current !== ws) return;
        redialRef.current = null;
        setState((prev) => ({
          ...prev,
          connected: false,
          isOwner: false,
          ownerKnown: false,
          ownerKind: null,
          retryCount: 0,
          ...(reconnecting ? { reconnecting: true } : {}),
        }));
        connectRef.current?.();
      }, REDIAL_CLOSE_TIMEOUT_MS);
      ws.close();
    },
    [setState],
  );

  const setWindowInternal = useCallback(
    (lines: number) => {
      if (desiredRef.current.window === lines) return;
      desiredRef.current.window = lines;
      sendIfOpen(encodeControl({ type: "window", lines }));
    },
    [sendIfOpen],
  );

  useEffect(() => {
    if (!sessionId) {
      pendingInputRef.current = [];
      ownerKnownRef.current = false;
      setState(() => INITIAL_STATE);
      return;
    }

    wsRef.current?.close();
    pendingInputRef.current = [];
    ownerKnownRef.current = false;
    if (retryTimerRef.current) clearTimeout(retryTimerRef.current);
    retryCountRef.current = 0;
    redialRef.current = null;
    setState(() => INITIAL_STATE);

    let disposed = false;
    firstSocketRef.current = null;
    let resumeWindowEnd = 0;
    // Bumped on every hide, so a hide voids the redial an earlier resume asked for.
    let resumeEpoch = 0;
    // Epoch of the resume redial still waiting for its socket's close, -1 when none is pending.
    let resumeRedial = -1;
    // When the page was hidden, 0 while it is visible.
    let hiddenAt = 0;
    let dialedAt = 0;
    // The socket a resume is waiting on: a frame proves it alive, silence replaces it.
    let probedSocket: WebSocket | null = null;
    let probeTimer: ReturnType<typeof setTimeout> | null = null;
    const stopProbe = () => {
      if (probeTimer) clearTimeout(probeTimer);
      probeTimer = null;
      probedSocket = null;
    };
    const probeAlive = (ws: WebSocket) => {
      if (probedSocket === ws) return;
      stopProbe();
      probedSocket = ws;
      probeTimer = setTimeout(() => {
        probeTimer = null;
        probedSocket = null;
        if (disposed || wsRef.current !== ws || agentRef.current?.recoveryOnly) return;
        // A redial already waited for this socket's close and settled its claim; the verdict is moot.
        if (redialRef.current === ws) return;
        if (retryTimerRef.current) clearTimeout(retryTimerRef.current);
        retryCountRef.current = 0;
        resumeRedial = resumeEpoch;
        // The socket never confirmed the ownership it last reported, so its replacement may not take
        // the pane from a viewer that holds it now.
        closeAndRedial(ws, true);
      }, RESUME_PROBE_MS);
      // A resync republishes even when the frame is unchanged, so any frame proves the socket alive.
      ws.send(encodeControl({ type: "resync" }));
    };
    const stats: LiveStats = { frames: 0, patches: 0, wireBytes: 0, resyncs: 0 };
    let inflater: FrameInflater | null = null;
    const disposeInflater = () => {
      inflater?.dispose();
      inflater = null;
    };

    const discardPendingInput = (reason: InputFailure = "disconnected") => {
      if (pendingInputRef.current.length === 0) return;
      pendingInputRef.current = [];
      handleInputFailure(reason);
    };

    function connect() {
      if (disposed || agentRef.current?.recoveryOnly) return;
      dialedAt = Date.now();
      // A dial that answers this resume keeps its grace open for the resume's later events.
      if (resumeRedial === resumeEpoch) resumeWindowEnd = Date.now() + RESUME_DIAL_GRACE_MS;
      resumeRedial = -1;
      disposeInflater();
      discardPendingInput();
      ownerKnownRef.current = false;
      // A replaced socket's onclose returns early, so its ownership must not outlive it here.
      setState((prev) => ({
        ...prev,
        launchAtDial: agentRef.current?.launchAt,
        isOwner: false,
        ownerKnown: false,
        ownerKind: null,
      }));
      const proto = location.protocol === "https:" ? "wss:" : "ws:";
      const url = wsPath.startsWith("/")
        ? `${proto}//${location.host}${wsPath}`
        : `${proto}//${location.host}/sessions/${sessionId}/${wsPath}`;
      const token = getToken();
      let bindingSecret: string | null = null;
      try {
        bindingSecret = getOrCreateDeviceBindingSecret();
      } catch {
        // Storage or crypto unavailable; let the server reject.
      }
      const protocols: string[] = ["aoe-auth"];
      if (token) protocols.push(token);
      if (bindingSecret) protocols.push(`aoe-device.${bindingSecret}`);
      const ws = new WebSocket(url, protocols);
      ws.binaryType = "arraybuffer";
      firstSocketRef.current ??= ws;
      wsRef.current = ws;

      const flushPendingInput = () => {
        if (readOnlyRef.current || wsRef.current !== ws || !ownerKnownRef.current || ws.readyState !== WebSocket.OPEN)
          return;
        const pending = pendingInputRef.current;
        pendingInputRef.current = [];
        for (const data of pending) ws.send(data);
      };

      ws.onopen = () => {
        if (wsRef.current !== ws) return;
        if (!readOnlyRef.current && !telemetrySeenRef.current) {
          telemetrySeenRef.current = true;
          reportTelemetrySeen("web_terminal");
        }
        setState((prev) => ({
          ...prev,
          connected: true,
          reconnecting: false,
          paneDead: false,
          transport: null,
          transportReason: null,
        }));
        const desired = desiredRef.current;
        if (!readOnlyRef.current) {
          ws.send(encodeControl({ type: claimOnOpenRef.current ? "claim" : "claim_if_vacant" }));
          claimOnOpenRef.current = false;
          if (desired.resize) ws.send(encodeControl({ type: "resize", ...desired.resize }));
        }
        if (desired.window != null) {
          ws.send(encodeControl({ type: "window", lines: desired.window }));
        }
        ws.send(encodeControl({ type: "cadence", fast: desired.fast }));
        ws.send(encodeControl({ type: "caps", deflate: supportsFrameDeflate(), patch: true }));
      };

      let hasReceivedData = false;
      let lastSeq: number | null = null;
      let resyncPending = false;
      const handleMessageText = (text: string) => {
        if (wsRef.current !== ws) return;
        let msg: LiveServerMessage;
        try {
          msg = JSON.parse(text) as LiveServerMessage;
        } catch {
          return;
        }
        if (msg.type === "size_owner") {
          const owner = msg.is_owner;
          const ownerKind = owner ? null : ownerKindOf(msg);
          ownerKnownRef.current = true;
          setState((prev) =>
            prev.isOwner === owner && prev.ownerKnown && prev.ownerKind === ownerKind
              ? prev
              : { ...prev, isOwner: owner, ownerKnown: true, ownerKind },
          );
          if (owner) flushPendingInput();
          else discardPendingInput("not_owner");
          return;
        }
        if (msg.type === "transport") {
          const transport = msg.grid ? "grid" : "snapshot";
          const transportReason = msg.grid ? null : (msg.reason ?? null);
          const agentLaunchAt = msg.agent_launch_at;
          setState((prev) =>
            prev.transport === transport &&
            prev.transportReason === transportReason &&
            prev.agentLaunchAt === agentLaunchAt
              ? prev
              : { ...prev, transport, transportReason, agentLaunchAt },
          );
          if (msg.grid) handleGridTransport();
          return;
        }
        if (msg.type === "recovery_paste_result") {
          const pending = recoveryPaste.current;
          if (pending?.ws === ws && pending.id === msg.request_id) pending.finish(msg.outcome);
          return;
        }
        if (msg.type === "input_unconfirmed") {
          handleInputFailure("unconfirmed");
          return;
        }
        if (msg.type === "clipboard") {
          handleClipboard(msg.text, msg.agent_launch_at);
          return;
        }
        if (msg.type !== "frame" && msg.type !== "patch") return;
        if (!hasReceivedData) {
          hasReceivedData = true;
          retryCountRef.current = 0;
        }
        let content: string;
        let lines: string[];
        if (msg.type === "patch") {
          const prev = read().frame;
          if (prev?.lines == null || lastSeq == null || msg.base !== lastSeq) {
            if (!resyncPending) {
              resyncPending = true;
              stats.resyncs += 1;
              ws.send(encodeControl({ type: "resync" }));
            }
            return;
          }
          lines = applyPatch(prev.lines, msg.shift, msg.lines);
          content = lines.join("\n") + "\n";
          stats.patches += 1;
        } else {
          content = msg.content;
          lines = frameLines(content);
          resyncPending = false;
          stats.frames += 1;
        }
        lastSeq = msg.seq;
        const incoming: LiveFrame = {
          content,
          lines,
          seq: msg.seq,
          receivedAt: performance.now(),
          rows: msg.rows,
          history: msg.history,
          cursor: msg.cursor,
          altScreen: msg.altScreen,
          mouse: msg.mouse,
          mouseSgr: msg.mouseSgr,
          pane0: msg.pane0,
          wrapped: msg.wrapped,
        };
        // Keep the capture window covering the full history while reading, or old lines fall out.
        if (readingRef.current) {
          const full = Math.min(4000, incoming.rows + incoming.history);
          if (full > (desiredRef.current.window ?? 0)) setWindowInternal(full);
        }
        setState((prev) => ({
          ...prev,
          retryCount: retryCountRef.current,
          frame: incoming,
          stats: { ...stats },
        }));
      };

      ws.onmessage = (event: MessageEvent) => {
        if (wsRef.current !== ws) return;
        if (probedSocket === ws) stopProbe();
        if (typeof event.data === "string") {
          stats.wireBytes += event.data.length;
          handleMessageText(event.data);
        } else if (event.data instanceof ArrayBuffer) {
          stats.wireBytes += event.data.byteLength;
          inflater ??= createFrameInflater(handleMessageText, () => ws.close());
          inflater.push(event.data);
        }
      };

      ws.onclose = (event: CloseEvent) => {
        const pending = recoveryPaste.current;
        if (pending?.ws === ws) pending.finish("unconfirmed");
        if (disposed || wsRef.current !== ws) return;
        cancelDeferredClaim();
        discardPendingInput();
        disposeInflater();
        if (probedSocket === ws) stopProbe();
        ownerKnownRef.current = false;
        const paneDead = event.code === CLOSE_CODE_PTY_DEAD;
        const redial = redialRef.current === ws;
        redialRef.current = null;
        if (redial && retryTimerRef.current) clearTimeout(retryTimerRef.current);
        setState((prev) => ({
          ...prev,
          connected: false,
          isOwner: false,
          ownerKnown: false,
          ownerKind: null,
          paneDead,
        }));
        if (agentRef.current?.recoveryOnly || paneDead) {
          retryCountRef.current = MAX_RETRIES;
        } else if (redial) {
          connect();
          return;
        }
        if (retryCountRef.current < MAX_RETRIES) {
          retryCountRef.current += 1;
          const count = retryCountRef.current;
          setState((prev) => ({ ...prev, reconnecting: true, retryCount: count }));
          retryTimerRef.current = setTimeout(connect, retryDelayMs(count));
        } else {
          // The retries are spent, so a tap's claim dies with them instead of taking a pane on a later dial.
          claimOnOpenRef.current = false;
          setState((prev) => ({
            ...prev,
            reconnecting: false,
            retryCount: retryCountRef.current,
          }));
        }
      };
    }
    connectRef.current = connect;
    connect();

    // A suspended page can leave its socket reporting OPEN or CONNECTING while it is dead, so a resume
    // asks an OPEN socket to prove itself and replaces a CONNECTING one outright.
    const tryAutoReconnect = (resumed = false) => {
      // A pending redial reconnects from its socket's onclose, after the server releases the old claim.
      if (redialRef.current || agentRef.current?.recoveryOnly) return;
      if (read().paneDead && (agentRef.current?.errorHeld || agentRef.current?.starting)) return;
      const ws = wsRef.current;
      const readyState = ws?.readyState;
      const now = Date.now();
      const live = readyState === WebSocket.OPEN || readyState === WebSocket.CONNECTING;
      // A socket this resume dialed is the redial it asked for, even once it opens: the events of one
      // resume arrive seconds apart.
      if (resumed && live && (now < resumeWindowEnd || now - dialedAt < RESUME_DIAL_GRACE_MS)) return;
      if (resumed) resumeWindowEnd = now + RESUME_DIAL_GRACE_MS;
      if (readyState === WebSocket.OPEN && ws) {
        // An OPEN socket that answers is alive and keeps everything it holds, so a resume only ever
        // replaces one that stays silent.
        if (resumed) probeAlive(ws);
        return;
      }
      if (readyState === WebSocket.CONNECTING && !resumed) return;
      if (retryTimerRef.current) clearTimeout(retryTimerRef.current);
      retryCountRef.current = 0;
      if (ws && readyState === WebSocket.CONNECTING) {
        // It never claimed the pane, so nothing has to be released.
        ws.onopen = null;
        ws.onmessage = null;
        ws.onclose = null;
        ws.close();
      }
      connect();
    };
    const onResume = () => {
      // A hidden page redials when it becomes visible, not on the network event it saw meanwhile.
      if (document.visibilityState !== "visible") return;
      // A pagehide-only resume consumes the hide so the next short hide is measured on its own.
      hiddenAt = 0;
      tryAutoReconnect(true);
    };
    const onHide = () => {
      // A hide gives the next show its own dial, even inside this resume's grace.
      if (hiddenAt !== 0) return;
      hiddenAt = Date.now();
      resumeEpoch += 1;
      resumeWindowEnd = 0;
    };
    const onVisibility = () => {
      if (document.visibilityState === "hidden") {
        onHide();
        return;
      }
      if (document.visibilityState !== "visible") return;
      // Only a hide long enough to suspend the page can have left an OPEN socket dead, and only its resume or a
      // network resume replaces a dial that never opened.
      const suspended = hiddenLongEnough(hiddenAt);
      hiddenAt = 0;
      tryAutoReconnect(suspended);
    };
    const stopVisibility = listen(onVisibility, [document, "visibilitychange"]);
    const stopPagehide = listen(onHide, [window, "pagehide"]);
    const stopNetwork = listen(onResume, [window, "online"], [window, "pageshow"]);

    return () => {
      disposed = true;
      recoveryPaste.current?.finish("unconfirmed");
      claimOnOpenRef.current = false;
      cancelDeferredClaim();
      disposeInflater();
      stopProbe();
      stopVisibility();
      stopPagehide();
      stopNetwork();
      if (retryTimerRef.current) clearTimeout(retryTimerRef.current);
      const ws = wsRef.current;
      if (ws) {
        ws.onopen = null;
        ws.onmessage = null;
        ws.onclose = null;
        ws.close();
      }
      wsRef.current = null;
      connectRef.current = null;
    };
  }, [sessionId, wsPath, setState, read, setWindowInternal, closeAndRedial, cancelDeferredClaim]);

  const recoveryOnly = agent?.recoveryOnly === true;
  const reconnectAfterRecovery = useEffectEvent(() => {
    const wasRecoveryOnly = previousRecoveryMode.current;
    previousRecoveryMode.current = recoveryOnly;
    if (!wasRecoveryOnly || recoveryOnly || !sessionId || read().paneDead) return;
    const ws = wsRef.current;
    if (!ws || ws.readyState === WebSocket.CLOSED) connectRef.current?.();
  });
  // Returning to ordinary terminal mode restores its dial, without replacing an existing socket.
  useEffect(() => {
    reconnectAfterRecovery();
  }, [recoveryOnly, sessionId]);

  /** Whether `message` was sent or queued for the owner confirmation. */
  const sendInput = useCallback(
    (message: Uint8Array<ArrayBuffer> | string): boolean => {
      if (readOnlyRef.current) return false;
      const ws = wsRef.current;
      if (!ws || (ws.readyState !== WebSocket.CONNECTING && ws.readyState !== WebSocket.OPEN)) return false;
      const isOwner = read().isOwner;
      if (ownerKnownRef.current && isOwner && ws.readyState === WebSocket.OPEN) {
        ws.send(message);
        return true;
      }
      // Only the first socket can queue input: a redial might bind to a different pane.
      if (ws !== firstSocketRef.current || ownerKnownRef.current) return false;
      const size = (item: Uint8Array | string) =>
        typeof item === "string" ? new TextEncoder().encode(item).byteLength : item.byteLength;
      const pending = pendingInputRef.current;
      const used = pending.reduce((total, item) => total + size(item), 0);
      if (size(message) > MAX_PENDING_INPUT_BYTES - used) return false;
      pending.push(message);
      return true;
    },
    [read],
  );

  const sendData = useCallback((data: string) => sendInput(new TextEncoder().encode(data)), [sendInput]);

  /** tmux pastes `text` (bracketed only if the pane asked for it), then presses Enter when `submit`. */
  const sendPaste = useCallback(
    (text: string, submit: boolean) => sendInput(encodeControl({ type: "paste", text, submit })),
    [sendInput],
  );

  /** Sends only to a confirmed owner over an open socket and never queues, for input that mustn't replay later. */
  const sendNow = useCallback(
    (message: Uint8Array<ArrayBuffer> | string): boolean => {
      const ws = wsRef.current;
      if (readOnlyRef.current || !ownerKnownRef.current || !read().isOwner || ws?.readyState !== WebSocket.OPEN)
        return false;
      ws.send(message);
      return true;
    },
    [read],
  );

  /** Compose is sent only to the current owner and is never queued for a later socket. */
  const submitPaste = useCallback(
    (text: string) => sendNow(encodeControl({ type: "paste", text, submit: true })),
    [sendNow],
  );

  // Recovery may use only the already-owned writer; never open, claim, or queue for it.
  const submitRecoveryPaste = useCallback(
    (text: string, expected: string) => {
      const ws = recoveryWriterRef.current;
      if (
        !agentRef.current?.recoveryOnly ||
        recoveryPaste.current ||
        !ws ||
        ws !== wsRef.current ||
        ws.readyState !== WebSocket.OPEN ||
        !ownerKnownRef.current ||
        !read().isOwner
      )
        return false;
      const id = (recoveryRequestId.current = (recoveryRequestId.current + 1) >>> 0);
      // The dashboard also runs on browsers without Promise.withResolvers.
      return new Promise<RecoveryPasteOutcome>((resolve) => {
        const finish = (outcome: RecoveryPasteOutcome) => {
          clearTimeout(timeout);
          recoveryPaste.current = null;
          resolve(outcome);
        };
        const timeout = setTimeout(() => finish("unconfirmed"), RECOVERY_PASTE_TIMEOUT_MS);
        recoveryPaste.current = { ws, id, finish };
        ws.send(
          encodeControl({ type: "paste", text, submit: true, recovery_expected: expected, recovery_request_id: id }),
        );
      });
    },
    [read],
  );

  /** Like `sendData`, but never queued (`sendNow`): a key whose effect stacks, such as a mode-cycling Shift+Tab. */
  const sendKeysNow = useCallback((data: string) => sendNow(new TextEncoder().encode(data)), [sendNow]);

  // The Daemon resizes the pane to this socket's last reported grid when it grants a claim.
  const claim = useCallback(() => {
    cancelDeferredClaim();
    sendMutationIfOpen(encodeControl({ type: "claim" }));
  }, [cancelDeferredClaim, sendMutationIfOpen]);
  /** Claims once the view's next grid report goes out, so the claim resizes the pane to that grid only; a view
   *  that reports nothing within `deadlineMs` claims with the grid it last reported. */
  const claimAfterResize = useCallback(
    (deadlineMs: number) => {
      if (readOnlyRef.current) return;
      clearTimeout(claimAfterResizeRef.current);
      claimAfterResizeRef.current = setTimeout(claim, deadlineMs);
      pendingClaimRef.current = claim;
    },
    [claim],
  );

  const forwardWheel = useCallback(
    (up: boolean, sgr: boolean, col: number, row: number, count = 1) => {
      const safe = Number.isFinite(count) ? Math.floor(count) : 1;
      let remaining = Math.max(1, Math.min(256, safe));
      const single = wheelMouseBytes(up, sgr, col, row);
      while (remaining > 0) {
        const n = Math.min(32, remaining);
        remaining -= n;
        if (n === 1) {
          sendMutationIfOpen(single);
        } else {
          const batch = new Uint8Array(single.length * n);
          for (let i = 0; i < n; i++) batch.set(single, i * single.length);
          sendMutationIfOpen(batch);
        }
      }
    },
    [sendMutationIfOpen],
  );

  const forwardButton = useCallback(
    (baseButton: number, release: boolean, motion: boolean, sgr: boolean, col: number, row: number) =>
      sendMutationIfOpen(buttonMouseBytes(baseButton, release, motion, sgr, col, row)),
    [sendMutationIfOpen],
  );

  const sendResize = useCallback(
    (cols: number, rows: number) => {
      if (readOnlyRef.current) return;
      const prev = desiredRef.current.resize;
      if (!prev || prev.cols !== cols || prev.rows !== rows) {
        desiredRef.current.resize = { cols, rows };
        sendIfOpen(encodeControl({ type: "resize", cols, rows }));
      }
      pendingClaimRef.current?.();
    },
    [sendIfOpen],
  );

  const setWindow = useCallback((lines: number) => setWindowInternal(lines), [setWindowInternal]);

  const setCadence = useCallback(
    (fast: boolean) => {
      if (desiredRef.current.fast === fast) return;
      desiredRef.current.fast = fast;
      sendIfOpen(encodeControl({ type: "cadence", fast }));
    },
    [sendIfOpen],
  );

  const enterReading = useCallback(
    (rows: number) => {
      if (readingRef.current) return;
      readingRef.current = true;
      const latest = read().frame;
      const full = Math.min(4000, Math.max(rows, latest ? latest.rows + latest.history : rows));
      setWindowInternal(full);
      setState((prev) => ({ ...prev, reading: true }));
    },
    [read, setState, setWindowInternal],
  );

  const returnToLive = useCallback(
    (rows: number) => {
      if (!readingRef.current) return;
      readingRef.current = false;
      if (rows > 0) setWindowInternal(rows);
      setState((prev) => ({ ...prev, reading: false }));
    },
    [setState, setWindowInternal],
  );

  const redialNow = useCallback(
    (claim: boolean) => {
      if (agentRef.current?.recoveryOnly) return;
      const ws = wsRef.current;
      // Only a tap arms a claim, so a Reconnect or a resume redial leaves one it did not ask for alone.
      if (claim) claimOnOpenRef.current = true;
      // A redial already waits on this socket's close; the claim above is what its replacement sends.
      if (ws && redialRef.current === ws) return;
      if (retryTimerRef.current) clearTimeout(retryTimerRef.current);
      retryCountRef.current = 0;
      // Wait for onclose so the server releases this socket's size claim before the redial asks for it.
      if (ws?.readyState === WebSocket.OPEN) {
        closeAndRedial(ws, false);
        return;
      }
      setState((prev) => ({
        ...prev,
        connected: false,
        reconnecting: true,
        retryCount: 0,
      }));
      if (!ws || ws.readyState === WebSocket.CLOSED) connectRef.current?.();
      else ws.close();
    },
    [setState, closeAndRedial],
  );

  const manualReconnect = useCallback(() => redialNow(false), [redialNow]);

  /** Redials and takes control on the new socket: a vacant-lock claim could lose to another visible tab. */
  const reconnectAndClaim = useCallback(() => {
    if (readOnlyRef.current) return;
    redialNow(true);
  }, [redialNow]);

  const captureSocket = useCallback(() => {
    const socket = wsRef.current;
    return () =>
      socket !== null && socket === wsRef.current && socket.readyState <= WebSocket.OPEN && !readOnlyRef.current;
  }, []);

  return {
    state,
    captureSocket,
    sendData,
    sendPaste,
    submitPaste,
    submitRecoveryPaste,
    canRetryExistingWriter,
    sendKeysNow,
    forwardWheel,
    forwardButton,
    sendResize,
    setWindow,
    setCadence,
    enterReading,
    returnToLive,
    manualReconnect,
    reconnectAndClaim,
    claim,
    claimAfterResize,
    maxRetries: MAX_RETRIES,
  };
}

export function frameLines(content: string): string[] {
  const lines = content.split("\n");
  if (lines.length > 1 && lines[lines.length - 1] === "") lines.pop();
  return lines;
}

export function applyPatch(prev: readonly string[], shift: number, changed: readonly [number, string][]): string[] {
  const n = prev.length;
  const k = Math.max(0, Math.min(n, Math.trunc(shift)));
  const next = prev.slice(k).concat(prev.slice(0, k).map(() => ""));
  for (const [i, row] of changed) {
    if (i >= 0 && i < n) next[i] = row;
  }
  return next;
}
