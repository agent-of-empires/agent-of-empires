import { useCallback, useEffect, useMemo, useState } from "react";

import { fetchSessionSurfaces, type SessionSurfaces } from "../lib/api";
import { usePluginUiEntries, usePluginUiGeneration } from "../lib/pluginUiContext";
import {
  cardSessionIds,
  hasStructuredSurface,
  preferredSurface,
  resolveSurface,
  sessionRuntime,
  type Surface,
  type SurfacePreference,
  type SurfaceRead,
} from "../lib/sessionSurface";
import {
  SURFACE_PREFERENCE_KEY,
  preferenceFor,
  readSurfacePreference,
  writeSurfacePreference,
} from "../lib/surfacePreference";
import type { SessionResponse } from "../lib/types";

/** How long a failed read waits before asking again, and how many times it does. */
const RETRY_MS = 1_000;
const MAX_ATTEMPTS = 3;

/** The ids reported while this device's preference names the runtime's own surface. */
const EMPTY_SESSIONS: ReadonlySet<string> = new Set();

interface SurfaceReadState {
  identity: string;
  read: SurfaceRead;
  document: SessionSurfaces | null;
}

/** What to read, and how many attempts it has taken. */
interface ReadCursor {
  identity: string | null;
  trigger: string;
  attempt: number;
}

/**
 * The plugins the document's declaration comes from. Every poll delivers fresh entries, so
 * this is a string: it re-reads when a plugin is installed or removed, not on each poll.
 */
function pluginKey(entries: readonly { plugin_id: string }[]): string {
  return [...new Set(entries.map((entry) => entry.plugin_id))].sort().join("\u0000");
}

/**
 * One Session's surface document. The identity is the Session, its runtime and its agent, so
 * a poll that changes only the status cannot re-read and a read for another Session says
 * nothing about this one. The trigger is the active plugin set, which makes a document stale
 * without making it wrong: until a re-read answers, the last one still stands, so one lost
 * poll does not take this device's cards away. A failed read is retried.
 */
export function useSessionSurfaces(session: SessionResponse | null): {
  document: SessionSurfaces | null;
  read: SurfaceRead;
} {
  const plugins = usePluginUiEntries();
  const generation = usePluginUiGeneration();
  const identity =
    session === null
      ? null
      : [session.id, session.view ?? "", session.tool ?? "", session.agent_profile?.v ?? ""].join("\u0000");
  const trigger = `${pluginKey(plugins)}\u0000${generation}`;
  const id = session?.id ?? null;
  const [cursor, setCursor] = useState<ReadCursor>({
    identity,
    trigger,
    attempt: 0,
  });
  // A new identity or plugin set starts its own retries.
  if (cursor.identity !== identity || cursor.trigger !== trigger) setCursor({ identity, trigger, attempt: 0 });
  // Row runtime: what this session row currently says. A response whose runtime
  // disagrees came from another client's change that the session poll has not
  // reported yet, so it must not re-paint this panel until the row catches up.
  const rowRuntime = session === null ? null : session.view === "structured" ? "worker" : "pane";
  const [state, setState] = useState<SurfaceReadState | null>(null);
  useEffect(() => {
    if (!id || !identity) return;
    const controller = new AbortController();
    let retry: ReturnType<typeof setTimeout> | undefined;
    void fetchSessionSurfaces(id, controller.signal).then((document) => {
      if (controller.signal.aborted) return;
      let usable = document;
      setState((previous) => {
        if (!document) {
          return previous && previous.identity === identity && previous.document
            ? previous
            : { identity, read: "failed", document: null };
        }
        // Discard a response whose runtime disagrees with this row: with `auto`
        // the runtime's own rule draws this Session, so a stale worker answer
        // must not put cards on a pane row that still says terminal.
        if (rowRuntime !== null && document.runtime !== rowRuntime) {
          usable = null;
          return previous && previous.identity === identity && previous.document
            ? previous
            : { identity, read: "failed", document: null };
        }
        return { identity, read: "ready", document };
      });
      if (!usable && cursor.attempt + 1 < MAX_ATTEMPTS) {
        retry = setTimeout(
          () =>
            setCursor((current) => ({
              ...current,
              attempt: current.attempt + 1,
            })),
          RETRY_MS,
        );
      }
    });
    return () => {
      controller.abort();
      if (retry !== undefined) clearTimeout(retry);
    };
  }, [id, identity, cursor, rowRuntime]);
  // A lost connection is the usual cause of a failed read, so ask again when it returns
  // rather than leaving the panel on the runtime's surface until the next navigation.
  useEffect(() => {
    const retry = () => setCursor((current) => ({ ...current, attempt: 0 }));
    window.addEventListener("online", retry);
    return () => window.removeEventListener("online", retry);
  }, []);
  if (state && state.identity === identity) return { document: state.document, read: state.read };
  return { document: null, read: "pending" };
}

/** This device's default surface and the setter that persists it for this device alone. */
export function useSurfacePreference(): [SurfacePreference, (next: SurfacePreference) => void] {
  const [preference, setPreference] = useState<SurfacePreference>(readSurfacePreference);
  const update = useCallback((next: SurfacePreference) => {
    writeSurfacePreference(next);
    setPreference(next);
  }, []);
  // The default covers every Session in this browser, so another tab's choice reaches this
  // one without a reload. Storage events fire only in the tabs that did not write.
  useEffect(() => {
    const sync = (event: StorageEvent) => {
      if (event.key !== null && event.key !== SURFACE_PREFERENCE_KEY) return;
      setPreference(readSurfacePreference());
    };
    window.addEventListener("storage", sync);
    return () => window.removeEventListener("storage", sync);
  }, []);
  return [preference, update];
}

export interface DeviceSurface {
  /** The surface this device draws for the Session. */
  surface: Surface;
  /** This device's default surface, which every Session it draws cards for follows. */
  preference: SurfacePreference;
  /** False where the runtime serves one surface, so the dashboard offers no choice. */
  canChoose: boolean;
  /** The pane Sessions this device has drawn as cards, for the stack's keep-alive. */
  cardSessions: ReadonlySet<string>;
  choose: (surface: Surface) => void;
}

/** The surface this device draws for a Session, and the way to choose another. */
export function useDeviceSurface(session: SessionResponse | null): DeviceSurface {
  const view = sessionRuntime(session ?? {});
  const { document, read } = useSessionSurfaces(session);
  const [preference, setPreference] = useSurfacePreference();
  // What this device last drew, so a re-read keeps the panel instead of swapping it while
  // the document is in flight. Keyed by Session and runtime: another Session's surface says
  // nothing, and a Session that changed runtime has not been drawn in its new one.
  const [drawn, setDrawn] = useState<{
    key: string | null;
    surface: Surface;
  } | null>(null);
  const sessionId = session?.id ?? null;
  const drawnKey = sessionId === null ? null : `${sessionId}\u0000${view}`;
  // Remembered from what was drawn, so the choice outlives this render's document.
  const [cardSessions, setCardSessions] = useState<ReadonlySet<string>>(() => new Set());
  // A read in flight keeps the panel this device already shows: what it drew last for this
  // Session and runtime, else the cards it is already keeping while the preference names them.
  const lastDrawn = drawn?.key === drawnKey ? drawn.surface : null;
  const cardsEligible =
    sessionId !== null && cardSessions.has(sessionId) && preferredSurface(preference, view) === "structured";
  const pendingSurface =
    lastDrawn === "terminal" || (lastDrawn === "structured" && cardsEligible)
      ? lastDrawn
      : cardsEligible
        ? "structured"
        : null;
  const resolved = useMemo(
    () => resolveSurface(document, preference, view, read, pendingSurface),
    [document, preference, view, read, pendingSurface],
  );
  // Adjusting state from a resolved surface, not from an effect: React re-renders at once and
  // the remembered set never lags the panel this device is actually showing.
  const remembered = cardSessionIds(cardSessions, session, resolved, read !== "pending");
  if (remembered !== cardSessions) setCardSessions(remembered);
  // What the rest of the dashboard may predict from. Remembered pane ids belong only to an
  // explicit cards preference: an auto preference follows each Session's runtime, so a worker
  // selected in between must not re-expose pane ids the device would draw as terminals.
  const drawnAsCards = useMemo(
    () => (preference === "structured" ? cardSessions : EMPTY_SESSIONS),
    [preference, cardSessions],
  );
  if (read === "ready" && (drawn?.key !== drawnKey || drawn.surface !== resolved)) {
    setDrawn({ key: drawnKey, surface: resolved });
  }
  // Both surfaces exist only on a pane runtime whose plugin feeds a transcript.
  const canChoose = !!document && document.terminal !== null && hasStructuredSurface(document);
  const choose = useCallback((surface: Surface) => setPreference(preferenceFor(surface, view)), [setPreference, view]);
  return {
    surface: resolved,
    preference,
    canChoose,
    cardSessions: drawnAsCards,
    choose,
  };
}
