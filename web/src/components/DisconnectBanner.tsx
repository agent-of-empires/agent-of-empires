import type { ConnectionBannerState } from "../hooks/useConnectionBanner";
import { useOnline } from "../hooks/useOnline";
import { StrokeIcon } from "./icons";
import { BUTTON_INLINE } from "../lib/surfaces";
import type { AuthLockout } from "../lib/connectionState";

type DisconnectBannerProps =
  | { state: Extract<ConnectionBannerState, "reconnected"> }
  /** `onRetry` is Try again: retry now instead of waiting for the next poll. */
  | { state: Extract<ConnectionBannerState, "down">; onRetry: () => void };

/** Full-width banner shown when the Daemon is unreachable. */
export function DisconnectBanner(props: DisconnectBannerProps) {
  if (props.state === "reconnected") {
    return (
      <div
        role="status"
        className="bg-status-running/10 border-b border-status-running/30 px-4 py-2 flex items-center justify-center gap-2 text-[13px] md:text-body text-status-running animate-fade-in"
      >
        <StrokeIcon size={14} strokeWidth="2">
          <polyline points="20 6 9 17 4 12" />
        </StrokeIcon>
        Reconnected
      </div>
    );
  }
  return <DownBanner onRetry={props.onRetry} />;
}

/** The Daemon is up but refusing auth attempts after too many failures. */
export function AuthLockoutBanner({ lockout }: { lockout: AuthLockout }) {
  return (
    <div
      role="alert"
      className="bg-status-error/10 border-b border-status-error/30 px-4 py-2 flex items-center justify-center gap-2 text-[13px] md:text-body text-status-error animate-fade-in"
    >
      <span className="w-1.5 h-1.5 rounded-full bg-status-error shrink-0" />
      <span>{lockout.message}</span>
    </div>
  );
}

function DownBanner({ onRetry }: { onRetry: () => void }) {
  const online = useOnline();
  return (
    <div
      role="alert"
      className="bg-status-error/10 border-b border-status-error/30 px-4 py-2 flex items-center justify-center gap-2 text-[13px] md:text-body text-status-error animate-fade-in"
    >
      <span className="w-1.5 h-1.5 rounded-full bg-status-error animate-pulse shrink-0" />
      <span>{online ? "Daemon unreachable. Reconnecting…" : "Offline. Reconnecting…"}</span>
      <button type="button" onClick={onRetry} className={`${BUTTON_INLINE} ml-1 -my-1`}>
        Try again
      </button>
    </div>
  );
}
