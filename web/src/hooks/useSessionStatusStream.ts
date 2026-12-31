import { useCallback, useEffect, useRef } from "react";
import type { RuntimeCursor } from "../lib/api";
import type { SessionResponse } from "../lib/types";
import type { StatusSoundEvent } from "../lib/statusSounds";
import { useServerDown } from "../lib/connectionState";
import { retryDelayMs } from "../lib/wsBackoff";
import { acpSocketProtocols } from "./acpSession/useAcpConnection";
import { hiddenLongEnough, listen, LIVENESS_INTERVAL_MS, SUSPEND_GAP_MS } from "./domEvents";
import { useLatestRef } from "./useLatestRef";
import { useSnapshotStore } from "./useSnapshotStore";

export interface SessionStatusStreamHandlers {
  /** `cursor` is the snapshot that already includes the move. */
  /** `lastIdleAt` is the published row's, from the same snapshot as `cursor`. */
  onStatus: (id: string, status: SessionResponse["status"], cursor: RuntimeCursor, lastIdleAt?: string) => void;
  onSoundDue: (id: string, event: StatusSoundEvent) => void;
  /** The stream is (re)established or lost events; refetch the full list. */
  onResync: () => void;
}

const SOUND_EVENTS: readonly string[] = ["waiting", "idle", "error"];

/** Null while the stream is open. */
export interface StreamOutage {
  /** When the stream went down, or the page loaded before it first opened; it names the outage until it reopens. */
  since: number;
  /** When its grace started: a Daemon that answers again restarts it, as time spent unreachable is the banner's. */
  graceFrom: number;
}

export interface SessionStatusStream {
  outage: StreamOutage | null;
  /** Drops the socket and redials at once with the backoff reset, then refetches the list. */
  reconnect: () => void;
}

/** Applies server-pushed status moves as they happen; the polled list stays authoritative for everything else. */
export function useSessionStatusStream(handlers: SessionStatusStreamHandlers): SessionStatusStream {
  const handlersRef = useLatestRef(handlers);
  const { state: outage, setState: setOutage } = useSnapshotStore<StreamOutage | null>(() => {
    const now = Date.now();
    return { since: now, graceFrom: now };
  });
  const redialRef = useRef<() => void>(() => {});
  const reachableRef = useRef<() => void>(() => {});
  const serverDown = useServerDown();

  useEffect(() => {
    let ws: WebSocket | null = null;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let attempt = 0;
    let stopped = false;
    let lastTick = Date.now();

    const connect = () => {
      timer = undefined;
      const protocol = window.location.protocol === "https:" ? "wss" : "ws";
      const socket = new WebSocket(
        `${protocol}://${window.location.host}/api/sessions/status/ws`,
        acpSocketProtocols(),
      );
      ws = socket;
      socket.onopen = () => {
        if (!stopped && ws === socket) setOutage(() => null);
      };
      socket.onmessage = (e) => {
        if (stopped || ws !== socket) return;
        let frame: {
          kind?: string;
          id?: string;
          status?: string;
          last_idle_at?: unknown;
          event?: string;
          epoch?: string;
          revision?: string;
        };
        try {
          frame = JSON.parse(String(e.data));
        } catch {
          return;
        }
        const h = handlersRef.current;
        if (frame.kind === "ready") {
          attempt = 0;
          h.onResync();
        } else if (frame.kind === "resync") {
          h.onResync();
        } else if (
          frame.kind === "status" &&
          frame.id &&
          frame.status &&
          frame.epoch &&
          /^\d+$/.test(frame.revision ?? "")
        ) {
          h.onStatus(
            frame.id,
            frame.status as SessionResponse["status"],
            { epoch: frame.epoch, revision: BigInt(frame.revision!) },
            typeof frame.last_idle_at === "string" ? frame.last_idle_at : undefined,
          );
        } else if (frame.kind === "sound_due" && frame.id && SOUND_EVENTS.includes(frame.event ?? "")) {
          h.onSoundDue(frame.id, frame.event as StatusSoundEvent);
        }
      };
      socket.onclose = () => {
        if (stopped || ws !== socket) return;
        ws = null;
        markClosed();
        timer = setTimeout(connect, retryDelayMs(++attempt));
      };
    };

    const markClosed = () => {
      const now = Date.now();
      setOutage((o) => o ?? { since: now, graceFrom: now });
    };

    const redial = () => {
      const old = ws;
      ws = null;
      old?.close();
      markClosed();
      clearTimeout(timer);
      attempt = 0;
      lastTick = Date.now();
      connect();
    };
    redialRef.current = redial;
    reachableRef.current = () => {
      const now = Date.now();
      setOutage((o) => (o === null ? null : { ...o, graceFrom: now }));
      // Otherwise it would wait out a backoff of up to 10s.
      if (timer !== undefined) redial();
    };

    let hiddenAt = 0;
    const hide = () => {
      if (hiddenAt === 0) hiddenAt = Date.now();
    };
    // A socket the browser still reports open can be dead after a suspend, even one that opened while
    // hidden, so every suspend-length resume redials.
    const resume = () => {
      if (document.visibilityState !== "visible") return;
      if (hiddenAt === 0) return;
      const hiddenStarted = hiddenAt;
      hiddenAt = 0;
      if (!hiddenLongEnough(hiddenStarted)) return;
      redial();
    };
    const onVisibility = () => {
      if (document.visibilityState === "hidden") {
        hide();
        return;
      }
      if (document.visibilityState !== "visible") return;
      resume();
    };
    const stopVisibility = listen(onVisibility, [document, "visibilitychange"]);
    const stopPagehide = listen(hide, [window, "pagehide"]);
    // A page back from the bfcache can show a pageshow or an online without a visibilitychange, so both
    // reach the same resume decision.
    const stopNetwork = listen(resume, [window, "pageshow"], [window, "online"]);
    // A resumed page may skip every page event, so a skipped interval also means the page was suspended.
    const watchdog = setInterval(() => {
      const now = Date.now();
      const gap = now - lastTick;
      lastTick = now;
      if (gap <= SUSPEND_GAP_MS) return;
      if (document.visibilityState !== "visible") return;
      hiddenAt = 0;
      redial();
    }, LIVENESS_INTERVAL_MS);

    connect();
    return () => {
      stopped = true;
      stopVisibility();
      stopPagehide();
      stopNetwork();
      clearInterval(watchdog);
      clearTimeout(timer);
      ws?.close();
    };
  }, [handlersRef, setOutage]);

  useEffect(() => {
    if (!serverDown) reachableRef.current();
  }, [serverDown]);

  const reconnect = useCallback(() => {
    redialRef.current();
    handlersRef.current.onResync();
  }, [handlersRef]);

  return { outage, reconnect };
}
