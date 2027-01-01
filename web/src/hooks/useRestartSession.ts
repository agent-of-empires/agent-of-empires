import { useCallback, useRef, useState } from "react";
import { restartSession } from "../lib/api";
import { reportError, reportInfo } from "../lib/toastBus";
import type { SessionResponse } from "../lib/types";
import { restartAgentWorker } from "./useRespawnSession";

export function useRestartSession(readSessions: () => SessionResponse[]): {
  request: (id: string) => void;
  pending: SessionResponse | null;
  confirm: () => void;
  cancel: () => void;
} {
  const [pending, setPending] = useState<SessionResponse | null>(null);
  const inFlight = useRef(new Set<string>());

  const send = useCallback(async ({ id, title, view }: SessionResponse) => {
    if (inFlight.current.has(id)) return;
    inFlight.current.add(id);
    reportInfo(`Restarting ${title.trim() || "this Session"}…`);
    const result = view === "structured" ? await restartAgentWorker(id) : await restartSession(id);
    inFlight.current.delete(id);
    if (!result.ok) {
      reportError(result.message ?? "Could not confirm the restart. Check the Session before trying again.");
    }
  }, []);

  const request = useCallback(
    (id: string) => {
      const session = readSessions().find((s) => s.id === id);
      if (!session || inFlight.current.has(id)) return;
      if (session.status === "Running" || session.status === "Waiting") setPending(session);
      else void send(session);
    },
    [readSessions, send],
  );

  const confirm = useCallback(() => {
    setPending(null);
    if (pending) void send(pending);
  }, [pending, send]);

  const cancel = useCallback(() => setPending(null), []);

  return { request, pending, confirm, cancel };
}
