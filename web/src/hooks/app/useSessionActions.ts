// Stop and start a Session: each shows the new status before the Daemon answers.

import { useCallback, useState } from "react";
import { startSession, stopSession } from "../../lib/api";
import { toastBus } from "../../lib/toastBus";
import type { SessionResponse, SessionStatus } from "../../lib/types";

interface Deps {
  sessions: SessionResponse[];
  setSessionStatus: (id: string, status: SessionStatus) => void;
}

export function useSessionActions({ sessions, setSessionStatus }: Deps) {
  // Stop asks first: this is the Session the dialog is open for.
  const [stoppingSessionId, setStoppingSessionId] = useState<string | null>(null);
  const stoppingSession = stoppingSessionId ? (sessions.find((s) => s.id === stoppingSessionId) ?? null) : null;
  const cancelStop = useCallback(() => setStoppingSessionId(null), []);

  const confirmStop = useCallback(async () => {
    if (!stoppingSession) return;
    const sessionId = stoppingSession.id;

    // Close the dialog and show "Stopped" immediately; the 2s status poller
    // reconciles the true state and corrects this if the request fails.
    setStoppingSessionId(null);
    setSessionStatus(sessionId, "Stopped");

    const result = await stopSession(sessionId);
    if (!result) {
      setSessionStatus(sessionId, "Error");
      toastBus.handler?.error("Failed to stop session");
      return;
    }
    toastBus.handler?.info("Session stopped");
  }, [stoppingSession, setSessionStatus]);

  const start = useCallback(
    async (sessionId: string) => {
      // Optimistic Starting; the status poller reconciles to the real state.
      setSessionStatus(sessionId, "Starting");
      const result = await startSession(sessionId);
      if (!result.ok) {
        // A refused start (archived or trashed) left the session as it was.
        setSessionStatus(sessionId, result.refused ? "Stopped" : "Error");
        toastBus.handler?.error(result.message ?? "Failed to start session");
        return;
      }
      toastBus.handler?.info(result.session.message ?? "Session started");
    },
    [setSessionStatus],
  );

  return {
    stoppingSessionId,
    stoppingSession,
    requestStop: setStoppingSessionId,
    cancelStop,
    confirmStop,
    start,
  };
}
