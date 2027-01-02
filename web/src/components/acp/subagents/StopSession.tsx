// Stop for a whole session or one sub-agent, confirmed before it is sent.

import { Square } from "lucide-react";
import { useState, type ReactNode } from "react";

import { getLiveAcpActions, NATIVE_INPUT_UNCONFIRMED } from "../../../hooks/acpSession/stateCache";
import { reportError } from "../../../lib/toastBus";

/** Interrupts the main agent, which stops every sub-agent with it. */
export function StopSession({ sessionId, running }: { sessionId: string; running: number }) {
  const stop = async () => {
    try {
      const actions = getLiveAcpActions(sessionId);
      const message = actions ? await actions.cancelPrompt() : NATIVE_INPUT_UNCONFIRMED;
      if (message) reportError(message);
    } catch {
      reportError("Could not interrupt the session. Try again.");
    }
  };
  return (
    <ConfirmStop
      target={sessionId}
      title="Interrupt the session and stop running sub-agents"
      confirmLabel="Interrupt session"
      onStop={stop}
    >
      This interrupts the main agent and all {running > 0 ? `${running} ` : ""}running sub-agent
      {running === 1 ? "" : "s"}. Work already written to disk stays.
    </ConfirmStop>
  );
}

/** Stops one sub-agent and leaves the main agent running. */
export function StopSubagent({ childId, cancel }: { childId: string; cancel: (childId: string) => Promise<void> }) {
  return (
    <ConfirmStop
      target={childId}
      title="Stop this sub-agent"
      confirmLabel="Stop sub-agent"
      onStop={() => cancel(childId)}
    >
      This stops this sub-agent only. Work already written to disk stays.
    </ConfirmStop>
  );
}

function ConfirmStop({
  target,
  title,
  confirmLabel,
  onStop,
  children,
}: {
  target: string;
  title: string;
  confirmLabel: string;
  onStop: () => Promise<void>;
  children: ReactNode;
}) {
  // Holds the target the confirmation was opened for, so switching targets closes it.
  const [confirmingFor, setConfirmingFor] = useState<string | null>(null);
  const confirming = confirmingFor === target;
  const [busy, setBusy] = useState(false);
  const stop = async () => {
    setBusy(true);
    try {
      await onStop();
    } finally {
      setBusy(false);
      setConfirmingFor(null);
    }
  };
  return (
    <>
      <button
        type="button"
        title={title}
        onClick={() => setConfirmingFor(target)}
        className={[
          "inline-flex items-center gap-1 rounded-md border border-surface-600 bg-surface-800 px-2 py-0.5",
          "text-[11px] md:text-meta text-text-secondary transition-colors",
          "hover:border-rose-700/60 hover:bg-rose-950/30 hover:text-rose-300 light-theme:hover:bg-status-error/10 light-theme:hover:text-status-error-text",
        ].join(" ")}
      >
        <Square className="h-3 w-3 fill-current" strokeWidth={0} />
        Stop
      </button>
      {confirming && (
        <div
          role="alertdialog"
          aria-label="Confirm stop"
          className="basis-full rounded-md border border-rose-700/50 bg-rose-950/20 light-theme:bg-status-error/10 px-3 py-2 text-meta text-text-secondary"
        >
          <p>{children}</p>
          <div className="mt-2 flex gap-2">
            <button
              type="button"
              disabled={busy}
              onClick={() => void stop()}
              className="rounded border border-rose-700/60 px-2 py-0.5 text-rose-300 hover:bg-rose-950/40 light-theme:text-status-error-text light-theme:hover:bg-surface-900 disabled:opacity-50"
            >
              {confirmLabel}
            </button>
            <button
              type="button"
              disabled={busy}
              onClick={() => setConfirmingFor(null)}
              className="px-2 py-0.5 hover:text-text-bright disabled:opacity-50"
            >
              Cancel
            </button>
          </div>
        </div>
      )}
    </>
  );
}
