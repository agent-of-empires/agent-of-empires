import { useEffect, useState } from "react";
import { CREATE_OUTCOME_UNKNOWN, fetchCreateProgress } from "../lib/api";
import { useCreatingSession } from "../lib/creatingSessions";
import type { CreateProgress } from "../lib/types";
import { CreateProgressView } from "./session-wizard/CreateProgressView";

const POLL_MS = 700;

interface Props {
  sessionId: string;
  /** The row's key, polled here when no wizard in this tab is polling it. */
  idempotencyKey?: string | null;
  /** Opens the delete confirmation; omitted where the Session can't be deleted. */
  onDelete?: (sessionIds: string[]) => void;
}

/** A Session still being created: its stage and `on_create` output, or, once the Daemon says no
 *  create is behind the row, that its outcome is unknown. */
export function CreatingSessionView({ sessionId, idempotencyKey, onDelete }: Props) {
  const entry = useCreatingSession(sessionId);
  const probeKey = entry ? null : (idempotencyKey ?? null);
  const [probed, setProbed] = useState<{ key: string; answer: CreateProgress | typeof CREATE_OUTCOME_UNKNOWN }>();
  useEffect(() => {
    if (!probeKey) return;
    let alive = true;
    const poll = () =>
      void fetchCreateProgress(probeKey).then((answer) => {
        if (!alive || !answer) return;
        setProbed({ key: probeKey, answer });
        if (answer === CREATE_OUTCOME_UNKNOWN) clearInterval(timer);
      });
    const timer = setInterval(poll, POLL_MS);
    poll();
    return () => {
      alive = false;
      clearInterval(timer);
    };
  }, [probeKey]);
  const answer = probed?.key === probeKey ? probed?.answer : undefined;

  if (answer === CREATE_OUTCOME_UNKNOWN) {
    return (
      <div
        data-testid="creating-session-unknown"
        role="alert"
        className="flex-1 min-h-0 flex flex-col items-center justify-center gap-3 p-6 text-center text-text-secondary"
      >
        <p className="text-sm">
          This Session's creation did not finish, so whether it was created is unknown. The server may have restarted
          while it was being set up.
        </p>
        {onDelete && (
          <button
            type="button"
            onClick={() => onDelete([sessionId])}
            className="rounded-md px-3 py-1.5 text-sm text-text-primary bg-surface-700/50 hover:bg-surface-700 cursor-pointer transition-colors"
          >
            Delete
          </button>
        )}
      </div>
    );
  }
  return (
    <div data-testid="creating-session" className="flex-1 min-h-0 flex flex-col p-4 md:p-6">
      <CreateProgressView progress={entry?.progress ?? answer ?? null} waitingForUpdate={entry?.waitingForUpdate} />
    </div>
  );
}
