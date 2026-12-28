import { useMemo, type ReactNode } from "react";
import { usePersistentSessionIds } from "../hooks/usePersistentSessionIds";
import {
  DEFAULT_PERSISTENT_STRUCTURED_VIEWS,
  normalizePersistentStructuredViewLimit,
} from "../lib/persistentStructuredViews";
import type { SessionResponse } from "../lib/types";
import { CreatingSessionView } from "./CreatingSessionView";

interface Props {
  /** False while the stack is covered (file viewer, other mobile pane). */
  active?: boolean;
  activeSessionId: string;
  /** A create this tab opened before its list row arrived. */
  missingCreating?: boolean;
  sessions: SessionResponse[];
  persistent: boolean;
  maxPersistentViews?: number;
  renderSession: (session: SessionResponse, active: boolean, selected: boolean) => ReactNode;
  /** Opens the delete confirmation for a Session whose create has no known outcome. */
  onDeleteCreating?: (sessionIds: string[]) => void;
}

export function StructuredSessionStack({
  active = true,
  activeSessionId,
  missingCreating = false,
  sessions,
  persistent,
  maxPersistentViews = DEFAULT_PERSISTENT_STRUCTURED_VIEWS,
  renderSession,
  onDeleteCreating,
}: Props) {
  const limit = normalizePersistentStructuredViewLimit(maxPersistentViews);
  const sessionsById = useMemo(() => new Map(sessions.map((session) => [session.id, session])), [sessions]);
  const visibleIds = usePersistentSessionIds(missingCreating ? null : activeSessionId, sessionsById, persistent, limit);

  if (!missingCreating && !sessionsById.has(activeSessionId)) return null;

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
      {/* Recency order would make React re-insert kept views, and re-insertion resets their scroll. */}
      {[...visibleIds].sort().map((sessionId) => {
        const session = sessionsById.get(sessionId);
        if (!session) return null;
        const selected = sessionId === activeSessionId;
        return (
          <div
            key={sessionId}
            aria-hidden={!selected}
            inert={!selected}
            className={
              selected
                ? "absolute inset-0 flex flex-col min-h-0"
                : "absolute inset-0 flex flex-col min-h-0 invisible pointer-events-none"
            }
          >
            {session.status === "Creating"
              ? creatingView(session, selected)
              : renderSession(session, active && selected, selected)}
          </div>
        );
      })}
    </div>
  );
}
