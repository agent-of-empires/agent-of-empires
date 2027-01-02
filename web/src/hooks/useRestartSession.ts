import { useCallback, useRef, useState } from "react";
import { sessionActionEligible } from "../components/sidebar/sessionActionTargets";
import { restartSession } from "../lib/api";
import { reportError, reportInfo } from "../lib/toastBus";
import type { SessionResponse } from "../lib/types";
import { getLiveAcpActions } from "./acpSession/stateCache";
import { useLatestReader } from "./useLatestRef";
import { restartAgentWorker, unconfirmedRestart } from "./useRespawnSession";

export function useRestartSession(sessions: SessionResponse[]): {
  request: (id: string) => void;
  pending: SessionResponse | null;
  confirm: () => Promise<void>;
  cancel: () => void;
} {
  const readSessions = useLatestReader(sessions);
  const [pendingId, setPendingId] = useState<string | null>(null);
  const pending = sessions.find((s) => s.id === pendingId && sessionActionEligible("restart", s)) ?? null;
  if (pendingId && !pending) setPendingId(null);
  const inFlight = useRef(new Set<string>());

  const send = useCallback(async ({ id, title, view }: SessionResponse) => {
    if (inFlight.current.has(id)) return;
    inFlight.current.add(id);
    reportInfo(`Restarting ${title}…`);
    const result = view === "structured" ? await restartAgentWorker(id) : await restartSession(id);
    inFlight.current.delete(id);
    if (!result.ok) {
      reportError(result.message ?? unconfirmedRestart);
    }
  }, []);

  const request = useCallback(
    (id: string) => {
      const session = readSessions().find((s) => s.id === id);
      if (!session || inFlight.current.has(id)) return;
      // The open view can show a turn before the session list does.
      if (session.status === "Running" || session.status === "Waiting" || getLiveAcpActions(id)?.isTurnActive())
        setPendingId(id);
      else void send(session);
    },
    [readSessions, send],
  );

  const confirm = useCallback(async () => {
    setPendingId(null);
    if (pending) await send(pending);
  }, [pending, send]);

  const cancel = useCallback(() => setPendingId(null), []);

  return { request, pending, confirm, cancel };
}
