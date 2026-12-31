import { useEffect, useState } from "react";
import { acknowledgeLeftContainer, getLeftContainerAcknowledgements } from "../lib/api";
import { BUTTON_GHOST_SM, BUTTON_INLINE } from "../lib/surfaces";
import type { SessionResponse } from "../lib/types";

/** Warns until this occurrence is acknowledged for the web surface on the Daemon. */
export function LeftContainerBanner({
  session,
}: {
  session: Pick<SessionResponse, "id" | "left_container" | "left_container_count"> | undefined;
}) {
  if (!session?.left_container) return null;
  // Key state by Session so late responses cannot reach another Session.
  return (
    <SessionLeftContainerBanner
      key={session.id}
      id={session.id}
      count={session.left_container_count ?? 0}
      warning={session.left_container}
    />
  );
}

function SessionLeftContainerBanner({ id, count, warning }: { id: string; count: number; warning: string }) {
  const [acknowledged, setAcknowledged] = useState<number | null>(null);
  const [saving, setSaving] = useState<number | null>(null);
  const [failed, setFailed] = useState<number | null>(null);
  useEffect(() => {
    let active = true;
    void getLeftContainerAcknowledgements("web").then((state) => {
      if (active) setAcknowledged((known) => Math.max(known ?? 0, state?.[id] ?? 0));
    });
    return () => {
      active = false;
    };
  }, [id]);

  const dismiss = async () => {
    setSaving(count);
    setFailed(null);
    const result = await acknowledgeLeftContainer(id, { surface: "web", count });
    if (result.kind === "ok") setAcknowledged((known) => Math.max(known ?? 0, result.count));
    else setFailed((known) => Math.max(known ?? 0, count));
    setSaving((pending) => (pending === count ? null : pending));
  };

  if (acknowledged === null || acknowledged >= count) return null;
  const failure = failed === count;
  const pending = saving === count;
  return (
    <div className="flex items-start justify-center gap-3 border-b border-status-warning/30 bg-status-warning/10 px-4 py-2 text-xs md:text-meta text-text-primary animate-fade-in">
      <div className="min-w-0 max-w-4xl break-words">
        <span role="status">{warning}</span>
        {failure && (
          <p role="alert" className="text-status-error-text">
            Couldn't save this dismissal. Retry to dismiss the notice.
          </p>
        )}
      </div>
      <button
        type="button"
        onClick={() => void dismiss()}
        disabled={pending}
        aria-busy={pending}
        aria-label={failure ? "Retry dismissing new sandbox container notice" : "Dismiss new sandbox container notice"}
        className={failure ? BUTTON_INLINE : `${BUTTON_GHOST_SM} min-h-8 shrink-0`}
      >
        {failure ? "Retry" : "\u00d7"}
      </button>
    </div>
  );
}
