import { useCallback, useEffect, useMemo, useState } from "react";

import { fetchSessionSurfaces, type SessionSurfaces } from "../lib/api";
import {
  cardSessionIds,
  hasStructuredSurface,
  resolveSurface,
  type ResolvedSurface,
  type Surface,
  type SurfacePreference,
  type SurfaceRead,
} from "../lib/sessionSurface";
import { preferenceFor, readSurfacePreference, writeSurfacePreference } from "../lib/surfacePreference";
import type { SessionResponse } from "../lib/types";

/** How long a failed read waits before asking again, and how many times it does. */
const RETRY_MS = 1_000;
const MAX_ATTEMPTS = 3;

interface SurfaceReadState {
  key: string;
  read: SurfaceRead;
  document: SessionSurfaces | null;
}

/**
 * One Session's surface document, re-read when the Session, its runtime, its agent or a
 * failed attempt changes. The document turns on the runtime and the agent's declaration, so
 * those three are its identity; a read that failed is retried on its own because a lost
 * connection must not leave the panel on a surface this Session does not serve.
 */
export function useSessionSurfaces(session: SessionResponse | null): {
  document: SessionSurfaces | null;
  read: SurfaceRead;
} {
  const key = session === null ? null : `${session.id}\u0000${session.view ?? ""}\u0000${session.tool ?? ""}`;
  const [attempt, setAttempt] = useState(0);
  const [state, setState] = useState<SurfaceReadState | null>(null);
  useEffect(() => {
    if (!session || !key) return;
    const controller = new AbortController();
    let retry: ReturnType<typeof setTimeout> | undefined;
    void fetchSessionSurfaces(session.id, controller.signal).then((document) => {
      if (controller.signal.aborted) return;
      setState({ key, read: document ? "ready" : "failed", document });
      if (!document && attempt + 1 < MAX_ATTEMPTS) {
        retry = setTimeout(() => setAttempt((count) => count + 1), RETRY_MS);
      }
    });
    return () => {
      controller.abort();
      if (retry !== undefined) clearTimeout(retry);
    };
  }, [session, key, attempt]);
  // A read for another Session or runtime says nothing about this one.
  if (state && state.key === key) return { document: state.document, read: state.read };
  return { document: null, read: "pending" };
}

/** This device's default surface and the setter that persists it for this device alone. */
export function useSurfacePreference(): [SurfacePreference, (next: SurfacePreference) => void] {
  const [preference, setPreference] = useState<SurfacePreference>(readSurfacePreference);
  const update = useCallback((next: SurfacePreference) => {
    writeSurfacePreference(next);
    setPreference(next);
  }, []);
  return [preference, update];
}

export interface DeviceSurface extends ResolvedSurface {
  /** False where the runtime serves one surface, so the dashboard offers no choice. */
  canChoose: boolean;
  /** The pane Sessions this device has drawn as cards, for the stack's keep-alive. */
  cardSessions: ReadonlySet<string>;
  choose: (surface: Surface) => void;
}

/** The surface this device draws for a Session, and the way to choose another. */
export function useDeviceSurface(session: SessionResponse | null): DeviceSurface {
  const view = session?.view === "structured" ? "structured" : "terminal";
  const { document, read } = useSessionSurfaces(session);
  const [preference, setPreference] = useSurfacePreference();
  const resolved = useMemo(() => resolveSurface(document, preference, view, read), [document, preference, view, read]);
  // Remembered from what was drawn, so the choice outlives this render's document.
  const [cardSessions, setCardSessions] = useState<ReadonlySet<string>>(() => new Set());
  // Adjusting state from a resolved surface, not from an effect: React re-renders at once and
  // the remembered set never lags the panel this device is actually showing.
  const remembered = cardSessionIds(cardSessions, session, resolved.surface);
  if (remembered !== cardSessions) setCardSessions(remembered);
  // Both surfaces exist only on a pane runtime whose plugin feeds a transcript.
  const canChoose = !!document && document.terminal !== null && hasStructuredSurface(document);
  const choose = useCallback((surface: Surface) => setPreference(preferenceFor(surface, view)), [setPreference, view]);
  return { ...resolved, canChoose, cardSessions, choose };
}
