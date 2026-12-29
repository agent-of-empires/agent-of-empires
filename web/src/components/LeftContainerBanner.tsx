import { useEffect, useState } from "react";
import { getWebUiState, patchWebUiState } from "../lib/api";
import type { SessionResponse } from "../lib/types";

// Kept by the Daemon, which also drops it with the Session (`forget_left_containers`).
const dismissalKey = (sessionId: string) => `left-container:${sessionId}`;

/** Warns that a start left the open Session's old sandbox container behind, until dismissed in any browser. */
export function LeftContainerBanner({
  session,
}: {
  session: Pick<SessionResponse, "id" | "left_container" | "left_container_count"> | undefined;
}) {
  // The `left_container_count` dismissed last, once the Daemon said it for this Session.
  const [dismissed, setDismissed] = useState<{ id: string; count?: string } | null>(null);
  const warning = session?.left_container;
  const id = warning ? session.id : undefined;
  useEffect(() => {
    if (!id) return;
    let active = true;
    void getWebUiState().then((state) => {
      if (active) setDismissed({ id, count: state?.[dismissalKey(id)] });
    });
    return () => {
      active = false;
    };
  }, [id]);
  const count = String(session?.left_container_count);
  if (!id || dismissed?.id !== id || dismissed.count === count) return null;
  return (
    <div className="flex items-start justify-center gap-3 border-b border-status-warning/30 bg-status-warning/10 px-4 py-2 text-xs md:text-meta text-text-primary animate-fade-in">
      <span role="status" className="min-w-0 max-w-4xl break-words">
        {warning}
      </span>
      <button
        type="button"
        onClick={() => {
          setDismissed({ id, count });
          void patchWebUiState({ [dismissalKey(id)]: count });
        }}
        aria-label="Dismiss new sandbox container notice"
        className="min-h-8 shrink-0 cursor-pointer px-1 text-base leading-none text-text-subtle hover:text-text-primary"
      >
        &times;
      </button>
    </div>
  );
}
