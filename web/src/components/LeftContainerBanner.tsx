import { useState } from "react";
import { safeGetItem, safeSetItem } from "../lib/safeStorage";
import type { SessionResponse } from "../lib/types";

/** Warns that a start left the open Session's old sandbox container behind, until dismissed in this browser. */
export function LeftContainerBanner({
  session,
}: {
  session: Pick<SessionResponse, "id" | "left_container" | "left_container_count"> | undefined;
}) {
  const [dismissed, setDismissed] = useState<string | null>(null);
  const warning = session?.left_container;
  if (!warning) return null;
  const key = `aoe:left-container:${session.id}`;
  const count = String(session.left_container_count);
  if (dismissed === key + count || safeGetItem(key) === count) return null;
  return (
    <div className="flex items-start justify-center gap-3 border-b border-status-warning/30 bg-status-warning/10 px-4 py-2 text-xs md:text-meta text-text-primary animate-fade-in">
      <span role="status" className="min-w-0 max-w-4xl break-words">
        {warning}
      </span>
      <button
        type="button"
        onClick={() => {
          safeSetItem(key, count);
          setDismissed(key + count);
        }}
        aria-label="Dismiss new sandbox container notice"
        className="min-h-8 shrink-0 cursor-pointer px-1 text-base leading-none text-text-subtle hover:text-text-primary"
      >
        &times;
      </button>
    </div>
  );
}
