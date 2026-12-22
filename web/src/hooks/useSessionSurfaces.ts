import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";

import { fetchSessionSurfaces, type SessionSurfaces } from "../lib/api";
import {
  usePluginUiConfigRevision,
  usePluginUiEntries,
  usePluginUiGeneration,
  usePluginUiRegistryRevision,
} from "../lib/pluginUiContext";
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
  preferenceFor,
  readSurfacePreference,
  subscribeSurfacePreference,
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
  /** The capability revision that produced this read. */
  capability: string;
  read: SurfaceRead;
  document: SessionSurfaces | null;
}

export interface SessionSurfacesState {
  document: SessionSurfaces | null;
  read: SurfaceRead;
  /** The capability revision that produced the current document. */
  revision: string;
  /** The current capability revision, which is newer than `revision` while a re-read runs. */
  capability: string;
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

type SurfaceRecoveryListener = (identity: string, document: SessionSurfaces, capability: string) => void;
const surfaceRecoveryListeners = new Set<SurfaceRecoveryListener>();

export function surfaceCapabilityRevision(
  entries: readonly { plugin_id: string }[],
  generation: number,
  registryRevision: number,
  configRevision: number,
): string {
  return `${pluginKey(entries)}\u0000${generation}\u0000${registryRevision}\u0000${configRevision}`;
}

/** Reads the current surface capability revision without re-rendering callers that only compare it later. */
export function useSurfaceCapabilityReader(): () => string {
  const entries = usePluginUiEntries();
  const generation = usePluginUiGeneration();
  const registryRevision = usePluginUiRegistryRevision();
  const configRevision = usePluginUiConfigRevision();
  const revision = surfaceCapabilityRevision(entries, generation, registryRevision, configRevision);
  const revisionRef = useRef(revision);
  useLayoutEffect(() => {
    revisionRef.current = revision;
  }, [revision]);
  return useCallback(() => revisionRef.current, []);
}

export function sessionSurfaceIdentity(session: SessionResponse | null): string | null {
  return session === null
    ? null
    : [session.id, session.view ?? "", session.tool ?? "", session.agent_profile?.v ?? ""].join("\u0000");
}

/** Hands a switch read to any mounted renderer holding that Session at the same capabilities. */
export function publishSessionSurfaces(session: SessionResponse, document: SessionSurfaces, capability: string): void {
  const identity = sessionSurfaceIdentity(session);
  if (identity === null) return;
  for (const listener of surfaceRecoveryListeners) listener(identity, document, capability);
}

/**
 * One Session's surface document. The identity is the Session, its runtime and its agent, so
 * a poll that changes only the status cannot re-read and a read for another Session says
 * nothing about this one. The trigger is the active plugin set, the registry revision and the
 * effective configuration revision, which makes a document stale without making it wrong:
 * until a re-read answers, the last one still stands, so one lost poll does not take this
 * device's cards away. A failed read is retried.
 */
export function useSessionSurfaces(session: SessionResponse | null): SessionSurfacesState {
  const plugins = usePluginUiEntries();
  const generation = usePluginUiGeneration();
  const registryRevision = usePluginUiRegistryRevision();
  const configRevision = usePluginUiConfigRevision();
  const identity = sessionSurfaceIdentity(session);
  const expectedRuntime: SessionSurfaces["runtime"] =
    session !== null && sessionRuntime(session) === "structured" ? "worker" : "pane";
  const trigger = surfaceCapabilityRevision(plugins, generation, registryRevision, configRevision);
  const id = session?.id ?? null;
  const [cursor, setCursor] = useState<ReadCursor>({
    identity,
    trigger,
    attempt: 0,
  });
  // A new identity or plugin set starts its own retries.
  if (cursor.identity !== identity || cursor.trigger !== trigger) setCursor({ identity, trigger, attempt: 0 });
  const [state, setState] = useState<SurfaceReadState | null>(null);
  useEffect(() => {
    if (!id || !identity) return;
    const controller = new AbortController();
    let retry: ReturnType<typeof setTimeout> | undefined;
    void fetchSessionSurfaces(id, controller.signal).then((document) => {
      if (controller.signal.aborted) return;
      // A document whose runtime disagrees with this row belongs to a newer row; discard it
      // and retry so the panel stays on the surface the row can render until the poll catches up.
      const answered = document && document.runtime === expectedRuntime ? document : null;
      setState((previous) =>
        answered
          ? { identity, capability: trigger, read: "ready", document: answered }
          : previous && previous.identity === identity && previous.document
            ? previous
            : { identity, capability: trigger, read: "failed", document: null },
      );
      if (!answered && cursor.attempt + 1 < MAX_ATTEMPTS) {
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
  }, [id, identity, expectedRuntime, trigger, cursor]);
  useEffect(() => {
    const listener: SurfaceRecoveryListener = (recoveredIdentity, document, capability) => {
      if (recoveredIdentity !== identity || document.runtime !== expectedRuntime || capability !== trigger) {
        return;
      }
      setState({ identity, capability: trigger, read: "ready", document });
    };
    surfaceRecoveryListeners.add(listener);
    return () => {
      surfaceRecoveryListeners.delete(listener);
    };
  }, [identity, expectedRuntime, trigger]);
  // A lost connection is the usual cause of a failed read, so ask again when it returns
  // rather than leaving the panel on the runtime's surface until the next navigation.
  useEffect(() => {
    const retry = () => setCursor((current) => ({ ...current, attempt: 0 }));
    window.addEventListener("online", retry);
    return () => window.removeEventListener("online", retry);
  }, []);
  if (state && state.identity === identity) {
    return {
      document: state.document,
      read: state.read,
      revision: state.capability,
      capability: trigger,
    };
  }
  return { document: null, read: "pending", revision: trigger, capability: trigger };
}

/** This device's default surface and the setter that persists it for this device alone. */
export function useSurfacePreference(): [SurfacePreference, (next: SurfacePreference) => void] {
  const preference = useSyncExternalStore(subscribeSurfacePreference, readSurfacePreference, readSurfacePreference);
  const update = useCallback((next: SurfacePreference) => writeSurfacePreference(next), []);
  return [preference, update];
}

export interface DeviceSurface {
  /** The surface this device draws for the Session. */
  surface: Surface;
  /** This device's default surface, which every Session it draws cards for follows. */
  preference: SurfacePreference;
  /** False where the runtime serves one surface, so the dashboard offers no choice. */
  canChoose: boolean;
  /** Whether this Session's surface document has answered. */
  read: SurfaceRead;
  /** The Session's surface document, when its runtime matches this row. */
  document: SessionSurfaces | null;
  /** The pane Sessions this device has drawn as cards, for the stack's keep-alive. */
  cardSessions: ReadonlySet<string>;
  /** The remembered panes a tap can predict cards for: those confirmed at the current capability revision. */
  predictedCards: ReadonlySet<string>;
  choose: (surface: Surface) => void;
  /** Persist this device's default surface, for any Session the dashboard switches. */
  setPreference: (preference: SurfacePreference) => void;
}

/** The surface this device draws for a Session, and the way to choose another. */
export function useDeviceSurface(session: SessionResponse | null): DeviceSurface {
  const view = sessionRuntime(session ?? {});
  const { document, read, revision, capability } = useSessionSurfaces(session);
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
  // The capability revision that confirmed each remembered pane still draws cards. A plugin
  // or configuration change can withdraw a feed while the pane is not open, so an older
  // confirmation no longer predicts cards for a tap.
  const [confirmedAt, setConfirmedAt] = useState<ReadonlyMap<string, string>>(() => new Map());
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
  const confirmed =
    sessionId !== null &&
    view === "terminal" &&
    read === "ready" &&
    resolved === "structured" &&
    remembered.has(sessionId);
  let nextConfirmedAt = confirmedAt;
  if (confirmed) {
    if (confirmedAt.get(sessionId) !== revision) nextConfirmedAt = new Map(confirmedAt).set(sessionId, revision);
  } else if (sessionId !== null && read !== "pending" && !remembered.has(sessionId) && confirmedAt.has(sessionId)) {
    const dropped = new Map(confirmedAt);
    dropped.delete(sessionId);
    nextConfirmedAt = dropped;
  }
  if (nextConfirmedAt !== confirmedAt) setConfirmedAt(nextConfirmedAt);
  // What the rest of the dashboard may keep alive. Remembered pane ids belong only to an
  // explicit cards preference: an auto preference follows each Session's runtime, so a worker
  // selected in between must not re-expose pane ids the device would draw as terminals.
  const drawnAsCards = useMemo(
    () => (preference === "structured" ? cardSessions : EMPTY_SESSIONS),
    [preference, cardSessions],
  );
  // A tap can predict cards only for a pane whose cards the current capability revision
  // confirmed. An unconfirmed pane is unknown, so the tap still raises the keyboard its
  // terminal may need.
  const predictedCards = useMemo(() => {
    if (preference !== "structured") return EMPTY_SESSIONS;
    const confirmed = new Set<string>();
    for (const id of cardSessions) {
      if (confirmedAt.get(id) === capability) confirmed.add(id);
    }
    return confirmed.size === cardSessions.size ? cardSessions : confirmed;
  }, [preference, cardSessions, confirmedAt, capability]);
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
    read,
    document,
    cardSessions: drawnAsCards,
    predictedCards,
    choose,
    setPreference,
  };
}
