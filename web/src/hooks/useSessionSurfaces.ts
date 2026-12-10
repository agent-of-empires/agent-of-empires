import { useCallback, useEffect, useState } from "react";

import { fetchSessionSurfaces, type SessionSurfaces } from "../lib/api";
import { readSurfacePreference, writeSurfacePreference } from "../lib/surfacePreference";
import type { SurfacePreference } from "../lib/sessionSurface";

/**
 * One Session's surface document, re-read when the Session or its runtime changes.
 * The document changes on a runtime or agent switch only, so this is one request per
 * switch rather than a poll; a null while a read is in flight resolves to the
 * dashboard's own rule.
 */
export function useSessionSurfaces(sessionId: string | null, runtime: string | null): SessionSurfaces | null {
  const [surfaces, setSurfaces] = useState<SessionSurfaces | null>(null);
  useEffect(() => {
    setSurfaces(null);
    if (!sessionId) return;
    const controller = new AbortController();
    void fetchSessionSurfaces(sessionId, controller.signal).then((document) => {
      if (!controller.signal.aborted) setSurfaces(document);
    });
    return () => controller.abort();
  }, [sessionId, runtime]);
  return surfaces;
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
