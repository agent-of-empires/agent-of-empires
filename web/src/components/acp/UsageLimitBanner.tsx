import { useEffect, useState, useSyncExternalStore } from "react";
import { Link } from "react-router-dom";

import { type RespawnState, useRespawnSession } from "../../hooks/useRespawnSession";
import type { AcpState, AuthStatus } from "../../lib/acpTypes";
import { useAgentDisplayNames } from "../../lib/agentDisplayName";
import { useAgentProfile } from "../../lib/agentProfileContext";
import { fetchAccountTargets, fetchAgents, switchSessionAccount } from "../../lib/api";
import {
  clearPendingSwitchAccount,
  getPendingSwitchAccount,
  getSwitchingAccount,
  setSwitchingAccount,
  subscribePendingSwitchAccount,
} from "../../lib/switchAccountTrigger";
import { reportError } from "../../lib/toastBus";
import { formatDurationSecondsShort } from "../sidebar/format";
import { BUTTON_INLINE, BUTTON_PRIMARY_SM, BUTTON_SECONDARY_SM } from "../../lib/surfaces";
import type { AgentInfo, PoolExhausted } from "../../lib/types";
import { NoFreeAccount, SwitchAccountModal } from "./SwitchAccountModal";
import { SwitchAgentModal } from "./SwitchAgentModal";

/** The agent's rate-limit wording without transport prefixes or the trailing
 *  `{"errorKind":...}` fingerprint the connection-end path appends. */
function rateLimitWording(status: string): string {
  return status
    .replace(/[\s:]*\{[\s\S]*\}\s*$/, "")
    .replace(/^(?:\w+ connection failed:\s*)?(?:Internal error:?\s*)?/, "")
    .trim();
}

const SECONDARY = `${BUTTON_SECONDARY_SM} shrink-0`;
// Hover rings rather than changing the fill.
const PRIMARY = `${BUTTON_PRIMARY_SM.replace("hover:bg-brand-hover", "hover:ring-2 hover:ring-brand-600/50")} shrink-0`;

/** Shown above the composer while the Agent's usage limit pauses the Session. */
export function UsageLimitBanner({
  agent,
  rateLimit,
  autoResume,
  retriesExhausted,
  resumeState,
  resumeError,
  onResume,
  onSwitchAgent,
  onSwitchAccount,
  failoverTo,
  poolExhausted,
  switchListFailed = false,
  accountListFailed = false,
  settingsHref,
}: {
  agent: string | null;
  rateLimit: NonNullable<AcpState["rateLimit"]>;
  /** Unknown when undefined: then nothing is said about auto-resume. */
  autoResume: boolean | undefined;
  retriesExhausted: boolean;
  resumeState: RespawnState;
  resumeError: string | null;
  onResume: () => void;
  /** Omitted when no other installed Agent could take over. */
  onSwitchAgent?: () => void;
  /** Omitted when no other account could keep the conversation. */
  onSwitchAccount?: () => void;
  /** The account the daemon is already moving this Session to; replaces every manual action, which would race it. */
  failoverTo?: string;
  /** Set while no other failover account is free, which is why nothing switches. */
  poolExhausted?: PoolExhausted;
  /** Why the Agents to switch to couldn't be listed. */
  switchListFailed?: boolean;
  /** Why the accounts to switch to couldn't be listed. */
  accountListFailed?: boolean;
  /** Where the auto-resume toggle lives; null where Settings can't be edited. */
  settingsHref: string | null;
}) {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const tick = setInterval(() => setNow(Date.now()), 60_000);
    return () => clearInterval(tick);
  }, []);

  const agentName = useAgentDisplayNames();
  const name = agent ? agentName(agent) : null;
  const parsed = rateLimit.resets_at ? new Date(rateLimit.resets_at) : null;
  const reset = parsed && !Number.isNaN(parsed.getTime()) ? parsed : null;
  const lifted = reset !== null && now >= reset.getTime();
  const time = reset?.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
  const resumeNow = lifted && autoResume === false;
  const busy = resumeState === "retrying" || resumeState === "ok";
  // Without a parseable reset, the Agent's own words beat a guess.
  const own = useAgentProfile().use_agent_wording === false ? "" : rateLimitWording(rateLimit.status);

  return (
    <div
      data-testid="usage-limit-banner"
      className="border-t border-surface-700/60 bg-surface-850 px-4 py-3 text-text-primary"
    >
      <div className="flex flex-wrap items-start gap-x-4 gap-y-2">
        <div className="min-w-0 flex-1 basis-56">
          <p role="status" className="text-sm font-semibold">
            {name ?? "Agent"} usage limit {lifted ? "lifted" : "reached"}
          </p>
          <p className="mt-0.5 text-xs md:text-meta text-text-secondary" data-testid="usage-limit-reset">
            {reset
              ? lifted
                ? `The limit reset at ${time}.`
                : `Resets ${time} · in about ${formatDurationSecondsShort(
                    Math.max(60, Math.round((reset.getTime() - now) / 60_000) * 60),
                  )}`
              : own
                ? `${name ?? "The Agent"} said: ${own}`
                : "No reset time was reported."}
          </p>
          {retriesExhausted ? (
            <p className="mt-1 text-xs md:text-meta text-text-secondary">
              Auto-resume stopped: the same prompt was re-sent too many times without getting through. Try again or send
              a new prompt.
            </p>
          ) : autoResume === true ? (
            <p className="mt-1 text-xs md:text-meta text-text-secondary">
              Picks up automatically when the limit resets.
            </p>
          ) : autoResume === false ? (
            <p className="mt-1 text-xs md:text-meta text-text-secondary">
              Auto-resume is off.
              {settingsHref && (
                <>
                  {" "}
                  <Link to={settingsHref} className={BUTTON_INLINE}>
                    Turn on
                  </Link>
                </>
              )}
            </p>
          ) : null}
          {failoverTo && (
            <p
              role="status"
              className="mt-1 text-xs md:text-meta text-text-secondary"
              data-testid="usage-limit-failover"
            >
              Switching to {failoverTo}…
            </p>
          )}
          {poolExhausted && !failoverTo && !lifted && (
            <p className="mt-1 text-xs md:text-meta text-text-secondary" data-testid="usage-limit-none-free">
              <NoFreeAccount exhausted={poolExhausted} />
            </p>
          )}
          {!resumeNow && !busy && !failoverTo && (
            <p className="mt-1 text-meta text-text-secondary">
              Added more usage? Try again now.{reset && !lifted ? ` Otherwise the limit lifts at ${time}.` : ""}
            </p>
          )}
        </div>
        <div className="flex flex-wrap items-center gap-2">
          {onSwitchAccount && !failoverTo && (
            <button
              type="button"
              data-testid="usage-limit-switch-account"
              onClick={onSwitchAccount}
              className={SECONDARY}
            >
              Switch account
            </button>
          )}
          {onSwitchAgent && !failoverTo && (
            <button type="button" onClick={onSwitchAgent} className={SECONDARY}>
              Switch Agent
            </button>
          )}
          {!failoverTo && (
            <button
              type="button"
              data-testid="usage-limit-resume"
              onClick={onResume}
              disabled={busy}
              className={resumeNow ? PRIMARY : SECONDARY}
            >
              {resumeState === "retrying"
                ? "Resuming…"
                : resumeState === "ok"
                  ? "Resume requested"
                  : resumeNow
                    ? "Resume now"
                    : "Try again"}
            </button>
          )}
        </div>
      </div>
      {switchListFailed && (
        <p className="mt-2 text-xs md:text-meta text-status-error-text">
          Couldn't list the other Agents, so Switch Agent isn't offered. Reload to try again.
        </p>
      )}
      {accountListFailed && (
        <p className="mt-2 text-xs md:text-meta text-status-error-text">
          Couldn't list the other accounts, so Switch account isn't offered. Reload to try again.
        </p>
      )}
      {resumeState === "ok" && (
        <p className="mt-2 text-meta text-text-secondary">New events should start streaming shortly.</p>
      )}
      {resumeState === "failed" && resumeError && (
        <p className="mt-2 text-xs md:text-meta text-status-error-text">Resume failed: {resumeError}</p>
      )}
    </div>
  );
}

/** Other Agents a limited Session could continue in; empty until loaded, and read only while `limited`. */
function useSwitchTargets(
  current: string | null,
  limited: boolean,
): { currentId: string | null; targets: string[]; listFailed: boolean } {
  const [agents, setAgents] = useState<AgentInfo[] | null>(null);
  const [listFailed, setListFailed] = useState(false);
  useEffect(() => {
    if (!limited) return;
    let cancelled = false;
    void fetchAgents().then((agents) => {
      if (cancelled) return;
      setListFailed(agents === null);
      setAgents(agents);
    });
    return () => {
      cancelled = true;
    };
  }, [current, limited]);

  const currentId =
    agents?.find(
      (a) => a.acp_identity?.id === current || (current !== null && a.acp_identity?.aliases.includes(current)),
    )?.acp_identity?.id ?? current;
  const targets = (agents ?? [])
    .filter(
      (a) => a.acp_capable && a.installed && a.acp_installed && (a.acp_identity?.allowed ?? a.acp_allowed !== false),
    )
    .map((a) => a.acp_identity?.id ?? a.name)
    .filter((id) => id !== currentId);
  return { currentId, targets: [...new Set(targets)], listFailed };
}

/** Accounts a limited Session could swap to; empty until loaded, and read only while `limited`. */
function useAccountTargets(sessionId: string, limited: boolean): { targets: string[]; listFailed: boolean } {
  const [targets, setTargets] = useState<string[]>([]);
  const [listFailed, setListFailed] = useState(false);
  useEffect(() => {
    if (!limited) return;
    let cancelled = false;
    void fetchAccountTargets(sessionId).then((names) => {
      if (cancelled) return;
      setListFailed(names === null);
      setTargets(names ?? []);
    });
    return () => {
      cancelled = true;
    };
  }, [sessionId, limited]);
  return { targets, listFailed };
}

/** The usage-limit banner wired to resume and to the Agent handoff. Mounted whether or not
 *  the Session is limited: a handoff clears the limit before its POST settles. */
export function UsageLimitSection({
  sessionId,
  sessionTitle,
  agent,
  rateLimit,
  autoResume,
  failoverTo,
  poolExhausted,
  retriesExhausted,
  settingsHref,
  onPrefill,
  currentTool,
  authStatus,
}: {
  sessionId: string;
  sessionTitle?: string;
  currentTool: string;
  authStatus: AuthStatus | null;
  agent: string | null;
  rateLimit: AcpState["rateLimit"];
  autoResume: boolean | undefined;
  failoverTo?: string;
  poolExhausted?: PoolExhausted;
  retriesExhausted: boolean;
  settingsHref: string | null;
  onPrefill: (text: string) => void;
}) {
  // A limit with no reported reset still needs a key, and a cleared limit ends the incident.
  const resume = useRespawnSession(sessionId, rateLimit ? (rateLimit.resets_at ?? "unknown") : null);
  const { currentId, targets, listFailed } = useSwitchTargets(agent, rateLimit !== null);
  const { targets: accountTargets, listFailed: accountListFailed } = useAccountTargets(sessionId, rateLimit !== null);
  // Also opened from the sidebar row's "Switch account" item, limited or not.
  const [accountOpen, setAccountOpen] = useState(false);
  const pendingAccount = useSyncExternalStore(subscribePendingSwitchAccount, getPendingSwitchAccount, () => null);
  const closeAccount = () => {
    setAccountOpen(false);
    clearPendingSwitchAccount();
  };
  // The restart runs in the background; this is its inline status, like a compaction's.
  const switchingTo = useSyncExternalStore(
    subscribePendingSwitchAccount,
    () => getSwitchingAccount(sessionId),
    () => null,
  );
  const switchAccount = (tool: string) => {
    setSwitchingAccount(sessionId, tool);
    void switchSessionAccount(sessionId, tool)
      .then((result) => {
        if (!result.ok) reportError(result.message ?? "Switching account failed.");
      })
      .finally(() => setSwitchingAccount(sessionId, null));
  };
  const switching = failoverTo ?? switchingTo ?? undefined;
  // Taken when the modal opens, so the switch's own Agent change doesn't reload it mid-handoff.
  const [handoff, setHandoff] = useState<{ from: string | null; eligible: string[] } | null>(null);
  return (
    <>
      {rateLimit && (
        <UsageLimitBanner
          agent={agent}
          rateLimit={rateLimit}
          autoResume={autoResume}
          failoverTo={switching}
          poolExhausted={poolExhausted}
          retriesExhausted={retriesExhausted}
          resumeState={resume.state}
          resumeError={resume.error}
          onResume={() => void resume.respawn()}
          onSwitchAgent={targets.length > 0 ? () => setHandoff({ from: currentId, eligible: targets }) : undefined}
          onSwitchAccount={accountTargets.length > 0 ? () => setAccountOpen(true) : undefined}
          switchListFailed={listFailed}
          accountListFailed={accountListFailed}
          settingsHref={settingsHref}
        />
      )}
      {!rateLimit && switching && (
        <p
          role="status"
          data-testid="switch-account-status"
          className="border-t border-surface-700/60 px-4 py-2 text-xs md:text-meta text-text-muted"
        >
          Switching to {switching}…
        </p>
      )}
      <SwitchAccountModal
        open={accountOpen || pendingAccount === sessionId}
        sessionId={sessionId}
        currentTool={currentTool}
        authStatus={authStatus}
        targets={accountOpen ? accountTargets : undefined}
        failoverTo={switching}
        poolExhausted={poolExhausted}
        onSwitch={switchAccount}
        onClose={closeAccount}
      />

      <SwitchAgentModal
        open={handoff !== null}
        sessionId={sessionId}
        sessionTitle={sessionTitle}
        currentAgent={handoff?.from ?? agent}
        eligible={handoff?.eligible ?? targets}
        onClose={() => setHandoff(null)}
        onPrefill={onPrefill}
        trigger="rate_limit"
      />
    </>
  );
}
