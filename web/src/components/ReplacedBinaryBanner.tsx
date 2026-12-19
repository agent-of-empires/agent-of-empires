import { useState } from "react";
import { restartDaemon, type ReplacedBinaryStatus, type ServerAbout } from "../lib/api";
import { isQuickTunnelHost } from "../lib/quickTunnel";
import { BUTTON_INLINE } from "../lib/surfaces";
import { CopyCommand, RESTART_COMMAND } from "./UpdateBanner";

type Refusal = "daemon-changed" | "not-started" | "failed" | null;

const GATEWAY_STATUSES = [0, 502, 503, 504];

const REFUSAL_TEXT: Record<NonNullable<Refusal>, string> = {
  "daemon-changed": "The restart didn't start because the Daemon changed. Check the banner and try again.",
  "not-started": "The restart didn't start. Check the banner and try again.",
  failed: "The restart couldn't start. Try again.",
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
  const [asking, setAsking] = useState(false);
  const [confirmedReport, setConfirmedReport] = useState<number | null>(null);
  const [refusal, setRefusal] = useState<Refusal>(null);
  const quickTunnel = isQuickTunnelHost(window.location.hostname);

  const send = async () => {
    setRefusal(null);
    setSending(true);
    const result = await restartDaemon(status.report_id);
    if (result.ok) onRestartAccepted();
    else if (result.status === 409) {
      setRefusal(result.code === "report_changed" ? "daemon-changed" : "not-started");
      void onRefresh();
    } else if (result.status === 500) setRefusal("failed");
    else if (GATEWAY_STATUSES.includes(result.status)) {
      const about = await onRefresh();
      if (about?.replaced_binary?.restarting) onRestartAccepted();
      else if (about) setRefusal("not-started");
    }
    setSending(false);
  };

  const onRestart = () => {
    if (quickTunnel && confirmedReport !== status.report_id) setAsking(true);
    else void send();
  };

  const onConfirm = () => {
    setAsking(false);
    setConfirmedReport(status.report_id);
    void send();
  };

  const canRestartHere = restartable && status.can_restart;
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
              replaced the one this Daemon runs. Sessions keep running.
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
          {refusal && !status.restarting && (
            <div data-banner-line className={lineClass}>
              <span>{REFUSAL_TEXT[refusal]}</span>
            </div>
          )}
          {status.restarting ? (
            <div data-banner-line className={lineClass}>
              <span>Restarting…</span>
            </div>
          ) : canRestartHere ? (
            <div data-banner-line className={lineClass}>
              {asking ? (
                <>
                  <span>This tunnel gets a new address when the Daemon restarts. After it does, run</span>
                  <CopyCommand command="aoe serve --status" />
                  <span>on the machine running AoE to see it.</span>
                  <button type="button" onClick={onConfirm} className={BUTTON_INLINE}>
                    Restart anyway
                  </button>
                  <button type="button" onClick={() => setAsking(false)} className={BUTTON_INLINE}>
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
          ) : (
            <div data-banner-line className={lineClass}>
              <span>On the machine running AoE, restart it with the new binary:</span>
              <CopyCommand command={RESTART_COMMAND} />
              <span>or through its service manager.</span>
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
