import { useMemo } from "react";
import { usePersistentSessionIds } from "../hooks/usePersistentSessionIds";
import type { SessionResponse } from "../lib/types";
import { DEFAULT_PERSISTENT_TERMINALS, normalizePersistentTerminalLimit } from "../lib/persistentTerminals";
import { CreatingSessionView } from "./CreatingSessionView";
import { TerminalView } from "./TerminalView";
import { TrashedWorkerStoppedBanner } from "./acp/SessionBanners";

interface Props {
  readOnly: boolean;
  recoveryCurrentIds?: readonly string[];
  active?: boolean;
  activeSessionId: string;
  /** A create this tab opened before its list row arrived. */
  missingCreating?: boolean;
  sessions: SessionResponse[];
  persistent: boolean;
  maxPersistentTerminals?: number;
  onRestoreTrashed?: (sessionId: string) => Promise<boolean> | void;
  /** Opens the delete confirmation for a Session whose create has no known outcome. */
  onDeleteCreating?: (sessionIds: string[]) => void;
}

export function TerminalSessionStack({
  readOnly,
  recoveryCurrentIds,
  active = true,
  activeSessionId,
  missingCreating = false,
  sessions,
  persistent,
  maxPersistentTerminals = DEFAULT_PERSISTENT_TERMINALS,
  onRestoreTrashed,
  onDeleteCreating,
}: Props) {
  const limit = normalizePersistentTerminalLimit(maxPersistentTerminals);
  const sessionsById = useMemo(() => new Map(sessions.map((session) => [session.id, session])), [sessions]);
  const activeSession = sessionsById.get(activeSessionId);
  const visibleIds = usePersistentSessionIds(missingCreating ? null : activeSessionId, sessionsById, persistent, limit);

  if (!missingCreating && !activeSession) return null;

  // A Session still being created sits in the stack, so opening one keeps the kept views mounted.
  const creatingView = (session: SessionResponse, selected: boolean) =>
    selected && (
      <CreatingSessionView
        sessionId={session.id}
        idempotencyKey={session.idempotency_key}
        onDelete={onDeleteCreating}
      />
    );

  return (
    <div className="flex-1 min-h-0 overflow-hidden relative">
      {missingCreating && (
        <div className="absolute inset-0 flex flex-col min-h-0">
          <CreatingSessionView sessionId={activeSessionId} />
        </div>
      )}
      {/* Recency order would make React re-insert kept terminals, and re-insertion resets their scroll. */}
      {[...visibleIds].sort().map((sessionId) => {
        const session = sessionsById.get(sessionId);
        if (!session) return null;
        const selected = sessionId === activeSessionId;
        return (
          <div
            key={sessionId}
            aria-hidden={!selected}
            className={
              selected
                ? "absolute inset-0 flex flex-col min-h-0"
                : "absolute inset-0 flex flex-col min-h-0 invisible pointer-events-none"
            }
          >
            {session.status === "Creating" ? (
              creatingView(session, selected)
            ) : session.trashed_at ? (
              // The Daemon refuses a trashed Session, so no live terminal (and no ensure) mounts for it.
              <div className="flex-1 min-h-0 overflow-y-auto">
                <TrashedWorkerStoppedBanner
                  sessionId={session.id}
                  terminal
                  onRestore={onRestoreTrashed && !readOnly ? () => onRestoreTrashed(session.id) : undefined}
                />
              </div>
            ) : (
              <TerminalView
                session={session}
                readOnly={readOnly}
                active={active && selected}
                recoveryCurrent={recoveryCurrentIds?.includes(session.id) === true}
              />
            )}
          </div>
        );
      })}
    </div>
  );
}
