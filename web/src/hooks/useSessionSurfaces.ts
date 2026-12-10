import { useCallback, useEffect, useMemo, useState } from "react";

import { fetchSessionSurfaces, type SessionSurfaces } from "../lib/api";
import {
  hasStructuredSurface,
  resolveSurface,
  type ResolvedSurface,
  type Surface,
  type SurfacePreference,
} from "../lib/sessionSurface";
import { preferenceFor, readSurfacePreference, writeSurfacePreference } from "../lib/surfacePreference";
import type { SessionResponse } from "../lib/types";

/**
 * One Session's surface document, re-read when the Session or its runtime changes.
 * The document changes on a runtime or agent switch only, so this is one request per
 * switch rather than a poll; a null while a read is in flight resolves to the
 * dashboard's own rule.
 */
export function useSessionSurfaces(sessionId: string | null, runtime: string | null): SessionSurfaces | null {
  const key = sessionId === null ? null : `${sessionId}\u0000${runtime ?? ""}`;
  const [read, setRead] = useState<{ key: string; document: SessionSurfaces | null } | null>(null);
  useEffect(() => {
    if (!sessionId || !key) return;
    const controller = new AbortController();
    void fetchSessionSurfaces(sessionId, controller.signal).then((document) => {
      if (!controller.signal.aborted) setRead({ key, document });
    });
    return () => controller.abort();
  }, [sessionId, key]);
  // A document read for another Session or runtime says nothing about this one.
  return read && read.key === key ? read.document : null;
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
  choose: (surface: Surface) => void;
}

/** The surface this device draws for a Session, and the way to choose another. */
export function useDeviceSurface(session: SessionResponse | null): DeviceSurface {
  const view = session?.view === "structured" ? "structured" : "terminal";
  const surfaces = useSessionSurfaces(session?.id ?? null, session?.view ?? null);
  const [preference, setPreference] = useSurfacePreference();
  const resolved = useMemo(() => resolveSurface(surfaces, preference, view), [surfaces, preference, view]);
  // Both surfaces exist only on a pane runtime whose plugin feeds a transcript.
  const canChoose = !!surfaces && surfaces.terminal !== null && hasStructuredSurface(surfaces);
  const choose = useCallback((surface: Surface) => setPreference(preferenceFor(surface, view)), [setPreference, view]);
  return { ...resolved, canChoose, choose };
}
