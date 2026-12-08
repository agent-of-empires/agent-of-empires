import { useEffect, useRef } from "react";
import type { ConnectionBannerState } from "../hooks/useConnectionBanner";
import { useOnline } from "../hooks/useOnline";
import { StrokeIcon } from "./icons";
import { BUTTON_INLINE } from "../lib/surfaces";

/** Full-width banner shown when the Daemon is unreachable. */
export function DisconnectBanner({
  state,
  onRetry,
  onOnline,
}: {
  state: ConnectionBannerState;
  /** Try again: retry now instead of waiting for the next poll. */
  onRetry?: () => void;
  /** The network came back while the banner shows. */
  onOnline?: () => void;
}) {
  if (state === "reconnected") {
    return (
      <div
        role="status"
        className="bg-status-running/10 border-b border-status-running/30 px-4 py-2 flex items-center justify-center gap-2 text-[13px] text-status-running animate-fade-in"
      >
        <StrokeIcon size={14} strokeWidth="2">
          <polyline points="20 6 9 17 4 12" />
        </StrokeIcon>
        Reconnected
      </div>
    );
  }
  return <DownBanner onRetry={onRetry} onOnline={onOnline} />;
}

function DownBanner({ onRetry, onOnline }: { onRetry?: () => void; onOnline?: () => void }) {
  const online = useOnline();
  const wasOnline = useRef(online);
  useEffect(() => {
    if (!wasOnline.current && online) onOnline?.();
    wasOnline.current = online;
  }, [online, onOnline]);

  return (
    <div
      role="alert"
      className="bg-status-error/10 border-b border-status-error/30 px-4 py-2 flex items-center justify-center gap-2 text-[13px] text-status-error animate-fade-in"
    >
      <span className="w-1.5 h-1.5 rounded-full bg-status-error animate-pulse shrink-0" />
      <span>{online ? "Daemon unreachable. Reconnecting…" : "Offline. Reconnecting…"}</span>
      <button type="button" onClick={onRetry} className={`${BUTTON_INLINE} ml-1 -my-1`}>
        Try again
      </button>
    </div>
  );
}
