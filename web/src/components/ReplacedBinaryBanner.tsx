import { useState } from "react";
import { restartDaemon, type ReplacedBinaryStatus, type ServerAbout } from "../lib/api";
import { isQuickTunnelHost } from "../lib/quickTunnel";
import { BUTTON_INLINE } from "../lib/surfaces";
import { CopyCommand, RESTART_COMMAND } from "./UpdateBanner";

type Refusal = "daemon-changed" | "not-started" | "failed" | "unconfirmed";

const GATEWAY_STATUSES = [0, 502, 503, 504];

const REFUSAL_TEXT: Record<Refusal, string> = {
  "daemon-changed": "The restart didn't start because the Daemon changed. Check the banner and try again.",
  "not-started": "The restart didn't start. Check the banner and try again.",
  failed: "The restart couldn't start. Try again.",
  unconfirmed: "The Daemon didn't answer, so the restart may have begun. If this banner stays, try again.",
};

function versions(status: ReplacedBinaryStatus, daemonVersion: string): string {
  if (status.app_version !== daemonVersion) return `v${daemonVersion} → v${status.app_version}`;
  return `schema ${status.daemon_schema_version} → schema ${status.schema_version}`;
}

/** Offers the Daemon restart that moves a Daemon still running an older aoe binary onto the one that replaced it. */
export function ReplacedBinaryBanner({
  replaced,
  restartRequested,
  onRestartAccepted,
  onRefresh,
}: {
  replaced: {
    status: ReplacedBinaryStatus;
    daemonVersion: string;
    restartable: boolean;
  };
  restartRequested: boolean;
  onRestartAccepted: () => void;
  onRefresh: () => Promise<ServerAbout | null>;
}) {
  const { status, daemonVersion, restartable } = replaced;
  const [sending, setSending] = useState(false);
  const [askingFor, setAskingFor] = useState<number | null>(null);
  const [confirmedReport, setConfirmedReport] = useState<number | null>(null);
  // A 409 report_changed belongs to the report its re-read brings.
  const [refusal, setRefusal] = useState<{ kind: Refusal; report: number } | null>(null);
  if (status.restarting && refusal) setRefusal(null);
  const quickTunnel = isQuickTunnelHost(window.location.hostname);
  const asking = askingFor === status.report_id;
  const shownRefusal = refusal?.report === status.report_id ? refusal.kind : null;

  const send = async () => {
    const report = status.report_id;
    const refuse = (kind: Refusal, about?: ServerAbout | null) =>
      setRefusal({ kind, report: about?.replaced_binary?.report_id ?? report });
    setRefusal(null);
    setSending(true);
    const result = await restartDaemon(report);
    if (result.ok) onRestartAccepted();
    else if (result.status === 409) {
      refuse(result.code === "report_changed" ? "daemon-changed" : "not-started", await onRefresh());
    } else if (GATEWAY_STATUSES.includes(result.status) || (result.status >= 500 && result.code === null)) {
      // Every Daemon refusal carries a code, so a 5xx without one came from a proxy and the request may have landed.
      const about = await onRefresh();
      if (about?.replaced_binary?.restarting) onRestartAccepted();
      else refuse(about ? "not-started" : "unconfirmed", about);
    } else if (result.status !== 401 && result.code !== "elevation_required") {
      // The fetch interceptor answers these two with a sign-in or elevation prompt.
      refuse("failed");
    }
    setSending(false);
  };

  const onRestart = () => {
    if (quickTunnel && confirmedReport !== status.report_id) setAskingFor(status.report_id);
    else void send();
  };

  const onConfirm = () => {
    setAskingFor(null);
    setConfirmedReport(status.report_id);
    void send();
  };

  const canRestartHere = restartable && status.can_restart;
  const offersCommand = !status.restarting && !canRestartHere;
  const lineClass = "flex flex-wrap items-center gap-x-2 gap-y-1.5";

  return (
    <div
      role="status"
      aria-label="Out of date: the aoe binary was replaced"
      className="bg-status-waiting/10 border-b border-status-waiting/30 py-2 px-4 sm:px-12 flex justify-center text-xs md:text-meta text-text-primary animate-fade-in"
    >
      <div className="flex min-w-0 gap-3 max-sm:w-full">
        <span className="flex h-8 shrink-0 items-center" aria-hidden="true">
          <span className="w-1.5 h-1.5 rounded-full bg-status-waiting" />
        </span>
        <div className="min-w-0 flex flex-col gap-1.5">
          <div data-banner-line className={lineClass}>
            <span>
              Out of date: <span className="font-mono">{versions(status, daemonVersion)}</span>. A newer aoe binary
              replaced the one this Daemon runs.{!offersCommand && " Sessions keep running."}
            </span>
          </div>
          {status.restart_failure && (
            <div data-banner-line className={lineClass}>
              <span>
                The last restart failed: <span className="font-mono">{status.restart_failure}</span>. See
              </span>
              <CopyCommand command="aoe logs" />
              <span>on the machine running AoE.</span>
            </div>
          )}
          {shownRefusal && (
            <div data-banner-line className={lineClass}>
              <span>{REFUSAL_TEXT[shownRefusal]}</span>
            </div>
          )}
          {status.restarting ? (
            <div data-banner-line className={lineClass}>
              <span>Restarting…</span>
            </div>
          ) : offersCommand ? (
            <div data-banner-line className={lineClass}>
              <span>On the machine running AoE, restart it with the new binary:</span>
              <CopyCommand command={RESTART_COMMAND} />
              <span>or through its service manager.</span>
            </div>
          ) : (
            <div data-banner-line className={lineClass}>
              {asking ? (
                <>
                  <span>This tunnel gets a new address when the Daemon restarts. After it does, run</span>
                  <CopyCommand command="aoe serve --status" />
                  <span>on the machine running AoE to see it.</span>
                  <button type="button" onClick={onConfirm} className={BUTTON_INLINE}>
                    Restart anyway
                  </button>
                  <button type="button" onClick={() => setAskingFor(null)} className={BUTTON_INLINE}>
                    Cancel
                  </button>
                </>
              ) : (
                <button
                  type="button"
                  disabled={sending || restartRequested}
                  onClick={onRestart}
                  className={BUTTON_INLINE}
                >
                  Restart
                </button>
              )}
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
