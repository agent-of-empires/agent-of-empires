import { useCallback, useEffect, useRef } from "react";
import type { RuntimeCursor } from "../lib/api";
import type { SessionResponse } from "../lib/types";
import type { StatusSoundEvent } from "../lib/statusSounds";
import { useServerDown } from "../lib/connectionState";
import { retryDelayMs } from "../lib/wsBackoff";
import { acpSocketProtocols } from "./acpSession/useAcpConnection";
import { listen } from "./domEvents";
import { useLatestRef } from "./useLatestRef";
import { useSnapshotStore } from "./useSnapshotStore";

export interface SessionStatusStreamHandlers {
  /** `cursor` is the snapshot that already includes the move. */
  onStatus: (id: string, status: SessionResponse["status"], cursor: RuntimeCursor) => void;
  onSoundDue: (id: string, event: StatusSoundEvent) => void;
  /** The stream is (re)established or lost events; refetch the full list. */
  onResync: () => void;
}

const SOUND_EVENTS: readonly string[] = ["waiting", "idle", "error"];

// A resume fires visibilitychange, pageshow and online together; only the first may redial.
const RESUME_DIAL_GRACE_MS = 2000;
// A shorter hide leaves the stream intact, so redialing it would cost a needless resync.
const RESUME_HIDDEN_MIN_MS = 5000;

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
    let dialedAt = 0;

    const connect = () => {
      timer = undefined;
      dialedAt = Date.now();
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
        let frame: { kind?: string; id?: string; status?: string; event?: string; epoch?: string; revision?: string };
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
          h.onStatus(frame.id, frame.status as SessionResponse["status"], {
            epoch: frame.epoch,
            revision: BigInt(frame.revision!),
          });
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
    // Set while a hide long enough to suspend the page has not been answered by a resume yet.
    let suspended = false;
    // A socket the browser still reports open can be dead after a suspend, so a resume redials it.
    const resume = () => {
      if (document.visibilityState !== "visible") return;
      suspended = false;
      if (Date.now() - dialedAt < RESUME_DIAL_GRACE_MS) return;
      redial();
    };
    const onVisibility = () => {
      if (document.visibilityState === "hidden") {
        hiddenAt = Date.now();
        return;
      }
      if (document.visibilityState !== "visible") return;
      // Only a hide long enough to suspend the page can have left the stream dead.
      suspended = hiddenAt !== 0 && Date.now() - hiddenAt >= RESUME_HIDDEN_MIN_MS;
      hiddenAt = 0;
      if (suspended) resume();
    };
    const onNetwork = () => {
      // The events of one wake arrive together; a network flap on a page that never hid leaves a live
      // stream alone, and its onclose redials a dead one.
      if (suspended) resume();
    };
    const stopVisibility = listen(onVisibility, [document, "visibilitychange"]);
    const stopNetwork = listen(onNetwork, [window, "pageshow"], [window, "online"]);

    connect();
    return () => {
      stopped = true;
      stopVisibility();
      stopNetwork();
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
