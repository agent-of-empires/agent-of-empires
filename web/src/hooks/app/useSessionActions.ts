// Stop and start a Session: each shows the new status before the Daemon answers.

import { useCallback, useState } from "react";
import { startSession, stopSessionWithReceipt, type SessionMutation } from "../../lib/api";
import { toastBus } from "../../lib/toastBus";
import type { SessionResponse, SessionStatus } from "../../lib/types";
import { useLatestReader } from "../useLatestRef";
import type { StopRequest } from "../useSessions";

interface Deps {
  sessions: SessionResponse[];
  setSessionStatus: (id: string, status: SessionStatus) => void;
  beginStopAttempt: (id: string) => StopRequest;
  completeStopAttempt: (id: string, attempt: StopRequest, mutation: SessionMutation | null) => void;
  refuseStopAttempt: (id: string, attempt: StopRequest) => void;
  refreshSessions: () => void;
}

export function useSessionActions({
  sessions,
  setSessionStatus,
  beginStopAttempt,
  completeStopAttempt,
  refuseStopAttempt,
  refreshSessions,
}: Deps) {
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
    const attempt = beginStopAttempt(sessionId);
    setSessionStatus(sessionId, "Stopped");

    const result = await stopSessionWithReceipt(sessionId);
    if (!result || "refused" in result) {
      if (result && stoppingSession.view === "structured") refuseStopAttempt(sessionId, attempt);
      setSessionStatus(sessionId, "Error");
      toastBus.handler?.error("Failed to stop session");
      refreshSessions();
      return;
    }
    toastBus.handler?.info("Session stopped");
    completeStopAttempt(sessionId, attempt, result.mutation);
    refreshSessions();
  }, [stoppingSession, setSessionStatus, beginStopAttempt, completeStopAttempt, refuseStopAttempt, refreshSessions]);

  const readSessions = useLatestReader(sessions);
  const start = useCallback(
    async (sessionId: string) => {
      const dormant = readSessions().find((s) => s.id === sessionId)?.dormant;
      // Optimistic Starting; the status poller reconciles to the real state.
      if (!dormant) setSessionStatus(sessionId, "Starting");
      const result = await startSession(sessionId);
      if (!result.ok) {
        // A refused start (archived or trashed) left the session as it was.
        if (!dormant) setSessionStatus(sessionId, result.refused ? "Stopped" : "Error");
        toastBus.handler?.error(result.message ?? "Failed to start session");
        return;
      }
      toastBus.handler?.info(result.session.message ?? "Session started");
    },
    [setSessionStatus, readSessions],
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
