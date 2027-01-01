import { useState } from "react";
import type { TerminalBanner } from "../hooks/useConnectionBanner";
import { BUTTON_INLINE } from "../lib/surfaces";
import { Spinner } from "./Dialog";

// Connection banners for every terminal surface: Reconnecting while the socket redials, and a manual retry once
// the budget is spent.

interface Props {
  banner: TerminalBanner;
  exitedText: string;
  onRetry: () => void;
  onRestart?: () => Promise<unknown> | void;
  observeAllowed?: boolean;
}

export function TerminalConnectionBanners({ banner, exitedText, onRetry, onRestart, observeAllowed = true }: Props) {
  const [restarting, setRestarting] = useState(false);
  const restart = () => {
    const pending = onRestart?.();
    if (!pending) return;
    setRestarting(true);
    const done = () => setRestarting(false);
    void pending.then(done, done);
  };
  if (banner === "exited") {
    return (
      <div className="bg-status-error/10 border-b border-status-error/30 px-4 py-1.5 flex items-center gap-2 shrink-0">
        <span className="text-xs md:text-meta text-status-error">{exitedText}</span>
        {onRestart && (
          <button
            type="button"
            onClick={restart}
            disabled={restarting}
            aria-busy={restarting}
            className={BUTTON_INLINE}
          >
            {restarting && <Spinner />}
            Restart
          </button>
        )}
      </div>
    );
  }
  if (banner === "reconnecting") {
    return (
      <div className="bg-status-warning/15 border-b border-status-warning/30 px-4 py-1.5 flex items-center gap-2 shrink-0">
        <span className="text-xs md:text-meta text-status-warning-text">Reconnecting…</span>
      </div>
    );
  }
  if (banner === "lost") {
    return (
      <div className="bg-status-error/10 border-b border-status-error/30 px-4 py-1.5 flex items-center gap-2 shrink-0">
        <span className="text-xs md:text-meta text-status-error">Connection lost</span>
        <button type="button" onClick={onRetry} disabled={!observeAllowed} className={BUTTON_INLINE}>
          Retry
        </button>
      </div>
    );
  }
  return null;
}
