import { useEffect, useMemo, useState } from "react";

import { useRespawnSession } from "../../hooks/useRespawnSession";
import { fetchAgentInstallInfo, runsPluginConnector, type AgentInstallInfo } from "../../lib/api";
import type { AgentProfile } from "../../lib/agentProfile";
import { useAgentProfile } from "../../lib/agentProfileContext";
import { writeClipboard } from "../../lib/clipboard";
import type { AcpWorkerState } from "../../lib/types";
import type { AdapterUnavailableReason, StartupCause } from "../../lib/acpTypes";
import { SandboxLoginDialog } from "../SandboxLoginDialog";
import { splitInstallHint, startupErrorCause, useAdapterInstall } from "./adapterRecovery";
import { BUTTON_INLINE, BUTTON_SECONDARY_SM } from "../../lib/surfaces";
import { CommandBlock, InlineCode, RecoveryActionRow, type RecoveryAction } from "./RecoveryActionRow";
import { ApiKeyAlternative } from "./SignInPopover";
import { signInSteps } from "./signInSteps";

const Code = InlineCode;

const RETRY = (
  <>
    click <strong>Retry</strong>
  </>
);

// Matches STOP_FENCE_MESSAGE in src/server/acp_reconciler/mod.rs
const STOP_FENCE = /\(aoe acp stop\)/;
// Older events may lack AuthRequired. Match the diagnostic, not words in agent names or paths.
const LEGACY_AUTH_REQUIRED = /^(?:(?:acp|agent) connection failed:\s*)?authentication required\b/i;

/** The Daemon's repair line; a cause stored before it carried one names core's copy. */
const repairCommand = (adapter: string, repair?: string) => repair ?? `aoe acp doctor --fix --adapter @aoe:${adapter}`;

/** The fix for each `adapter_unavailable` reason; none of them is an npm install. */
function unavailableRemediation(
  adapter: string,
  reason: AdapterUnavailableReason,
  retryAfter: string,
  repair?: string,
) {
  const doctor = <Code>{repairCommand(adapter, repair)}</Code>;
  switch (reason) {
    case "auto_install_off":
      return (
        <>
          AoE's copy of <Code>{adapter}</Code> isn't installed, and <Code>acp.auto_install_adapters</Code> is off. Run{" "}
          {doctor} where the Daemon runs, or turn the setting on{retryAfter}.
        </>
      );
    case "not_in_adapters_dir":
      return (
        <>
          <Code>{adapter}</Code> isn't in <Code>AOE_ACP_ADAPTERS_DIR</Code>, which replaces AoE's own installs. Add it
          there, or unset the variable{retryAfter}.
        </>
      );
    case "node_too_old":
      return (
        <>
          <Code>{adapter}</Code> needs a newer Node than the Daemon found. Run {doctor} where the Daemon runs, which
          downloads one{retryAfter}.
        </>
      );
    case "node_override_too_old":
      return (
        <>
          <Code>{adapter}</Code> needs a newer Node than <Code>AOE_ACP_NODE</Code> points at. Point it at a newer Node
          or unset it{retryAfter}.
        </>
      );
    default:
      return null;
  }
}

function unreadableConfigRemediation(path: string, retryAfter: string, repair?: string) {
  const folder = (
    <p className="my-1 wrap-anywhere">
      <Code>{path}</Code>
    </p>
  );
  // No repair line means a chown of this Session's Sandbox config wouldn't fix it, or isn't safe.
  if (!repair) {
    return (
      <>
        AoE can't open this folder: permission denied.
        {folder}
        Give the user the Daemon runs as access to it{retryAfter}.
      </>
    );
  }
  return (
    <>
      AoE can't open a folder in this Session's Sandbox config: permission denied.
      {folder}
      The Sandbox container runs as root and can leave folders only root can open. Run this where the Daemon runs
      {retryAfter}:
      <CommandBlock command={repair} testId="startup-error-banner-command" />
    </>
  );
}

function specificRemediation(
  message: string,
  profile: AgentProfile,
  name: string,
  /** Unknown until the install info loads; a command could then name the wrong terminal. */
  sandboxed: boolean | undefined,
  /** The Daemon diagnosed a missing sign-in, so the message need not say so. */
  signedOut: boolean,
  retryHere: boolean,
): React.ReactNode {
  const clickRetry = retryHere && (
    <>
      , then click <strong>Retry</strong>
    </>
  );
  if (STOP_FENCE.test(message)) {
    return (
      <>
        This Session was stopped (<Code>aoe acp stop</Code>). Your queued message is waiting.
        {retryHere && (
          <>
            {" "}
            Click <strong>Retry</strong> to start it.
          </>
        )}
      </>
    );
  }
  if (signedOut || LEGACY_AUTH_REQUIRED.test(message)) {
    const steps = signInSteps(sandboxed === undefined ? null : profile.sign_in, name, sandboxed === true);
    // Retry respawns the Agent, which reads a new sign-in.
    return (
      <>
        The connector is installed but {name} isn't signed in.{" "}
        {steps.command ? (
          <>
            Run <Code>{steps.command}</Code> in a {sandboxed ? "Container" : "host"} terminal{clickRetry}.{" "}
            <ApiKeyAlternative apiKeyEnv={steps.apiKeyEnv} then={retryHere ? RETRY : "restart the agent"} />
          </>
        ) : (
          <>
            Sign in to {name}
            {clickRetry}. <ApiKeyAlternative apiKeyEnv={null} then={retryHere ? RETRY : "restart the agent"} />
          </>
        )}
      </>
    );
  }
  if (/capacity full|max_concurrent_workers/i.test(message)) {
    return (
      <>
        All structured view worker slots are in use. Either raise <Code>[acp] max_concurrent_workers</Code> in{" "}
        <Code>config.toml</Code> and restart <Code>aoe serve</Code>, or stop another Structured view session
        {retryHere ? ", then retry" : ""}.
      </>
    );
  }
  // Matches the Display of `AcpError::ProjectPathMissing`.
  const missing = /project path no longer exists:\s*(\S.*)$/im.exec(message);
  if (missing) {
    const missingPath = missing[1]?.trim();
    return (
      <>
        The session's working directory no longer exists on disk:
        {missingPath && (
          <pre className="mt-1 whitespace-pre-wrap break-all rounded-md bg-surface-950 p-2 font-mono text-xs md:text-meta">
            {missingPath}
          </pre>
        )}
        Reinstalling the connector won't help; the connector is fine, the cwd is gone. Two paths forward:
        <ol className="mt-1 list-decimal space-y-0.5 pl-5">
          <li>
            Restore the directory at the path above (e.g. <Code>git worktree move</Code> it back, or recreate it)
            {clickRetry}.
          </li>
          <li>
            Stop <Code>aoe serve</Code>, edit <Code>project_path</Code> for this session in{" "}
            <Code>~/.agent-of-empires/profiles/&lt;profile&gt;/sessions.json</Code> to point at the new location, then
            start <Code>aoe serve</Code> again.
          </li>
        </ol>
      </>
    );
  }
  const lower = message.toLowerCase();
  const hint = profile.startup_error_hints?.find((h) => lower.includes(h.match.toLowerCase()));
  if (hint) {
    return (
      <>
        <strong>{hint.title}</strong> {hint.body}
        {hint.docs_url && /^https:\/\//.test(hint.docs_url) && (
          <>
            {" "}
            See{" "}
            <a href={hint.docs_url} target="_blank" rel="noreferrer" className="underline hover:text-text-primary">
              the troubleshooting guide
            </a>
            .
          </>
        )}
      </>
    );
  }
  return null;
}

/** The Agent named in a spawn failure ("Failed to start structured view agent \"x\""). */
const AGENT_IN_MESSAGE = /structured view agent "([^"]+)"/;
/** The Daemon's missing-adapter error, which names its cause. */
const ADAPTER_NOT_FOUND = /^(?:[^\n]*? \()?binary `[^`\n]+` not found\b/;
// `missing_binary_message` adds a catalogue command based on the executable name alone.
// Keep that older advice in Details; only current install-info may offer an install in the summary.
const SAVED_INSTALL_HINT = /(\(binary `[^`\n]+` not found [^\n]*?\))\. Install with: [^\n]*/;
/** Wrappers `AcpError` puts before the cause itself. */
const CLIENT_ERROR_PREFIX = /^(?:acp client error:\s*)?(?:agent spawn failed:\s*)?/;

export function StartupErrorBanner({
  sessionId,
  tool,
  message,
  acpWorkerState,
  canRecover,
  recoveryLineOwnsRetry = false,
  loginDisabled = false,
  retriedError = null,
  restartFailed = false,
  restartEpoch = 0,
  onRetryStarted,
  onRetryFailed,
  cause,
  refusalCode,
  onSwitchToTerminal,
}: {
  sessionId: string;
  /** The session's `tool`: the login runs for the shared credential file it waits on. */
  tool?: string | null;
  message: string;
  acpWorkerState: AcpWorkerState;
  /** Parent policy and current Native uncertainty gate actions, not Details or logs. */
  canRecover: boolean;
  /** The recovery line, not this card, offers the current retry choices. */
  recoveryLineOwnsRetry?: boolean;
  loginDisabled?: boolean;
  /** The error a Retry was for, when this error ended that Retry. */
  retriedError?: string | null;
  /** A restart's replacement failed to start, which stops the messages the restart carried. */
  restartFailed?: boolean;
  restartEpoch?: number;
  /** Hands the Retry to the startup line, which replaces this banner until the Agent starts or fails again. */
  onRetryStarted?: (epoch: number, message: string) => void;
  /** The Retry's request failed: its full detail, which becomes the next startup error. */
  onRetryFailed?: (epoch: number, detail: string, code?: string) => void;
  refusalCode?: string;
  /** Why the Daemon says the start failed. A login-required cause names the `command` and `profile` (a session outside the daemon's profile) the login runs for; the message already shows the whole recovery line. */
  cause?: StartupCause | null;
  /** Opens the switch-view confirmation; omitted where the Session can't switch. */
  onSwitchToTerminal?: () => void;
}) {
  const profile = useAgentProfile();
  const [loginOpen, setLoginOpen] = useState(false);
  const login = cause?.kind === "sandbox_login_required" ? cause : null;
  const loginRequired = login !== null;
  // The refusal says what to change; the adapter and credentials remediation does not apply.
  const loginUnsupported = cause?.kind === "sandbox_login_unsupported";
  const loginCase = loginRequired || loginUnsupported;
  const unreadableConfig = cause?.kind === "sandbox_config_unreadable";
  const [infoRequest, setInfoRequest] = useState(0);
  // Invalidate at render time: an effect clearing old info would still leave one render with stale commands.
  const read = useMemo(
    () => ({ sessionId, tool, message, restartEpoch, infoRequest }),
    [sessionId, tool, message, restartEpoch, infoRequest],
  );
  const [answer, setAnswer] = useState<{ read: typeof read; info: AgentInstallInfo | null } | null>(null);
  const currentAnswer = answer?.read === read ? answer : null;
  const info = currentAnswer?.info ?? null;
  const [detailsOpen, setDetailsOpen] = useState(false);
  const [copied, setCopied] = useState<string | null>(null);
  // A Worker still present would refuse a spawn, so Retry replaces it instead.
  const { state: retryState, respawn } = useRespawnSession(sessionId, null, {
    restart: acpWorkerState !== "absent",
    onFailed: (_status, _error, detail, code) => onRetryFailed?.(restartEpoch, detail, code),
  });
  // Install and retry also ends here, once its install succeeds.
  const respawnOrShow = async () => {
    onRetryStarted?.(restartEpoch, message);
    return respawn();
  };
  const install = useAdapterInstall(sessionId, respawnOrShow);

  useEffect(() => {
    let alive = true;
    void fetchAgentInstallInfo(read.sessionId).then((next) => {
      if (alive) setAnswer({ read, info: next });
    });
    return () => {
      alive = false;
    };
  }, [read]);

  const knownName = info?.display_name ?? AGENT_IN_MESSAGE.exec(message)?.[1];
  const name = knownName ?? "the Agent";
  const nameStart = knownName ?? "The Agent";
  const retryHere = !recoveryLineOwnsRetry;
  const retryAfter = retryHere ? ", then Retry" : "";
  const errorLine = startupErrorCause(message);
  const errorText = errorLine.replace(CLIENT_ERROR_PREFIX, "").replace(SAVED_INSTALL_HINT, "$1");
  const firstLine = errorText.split("\n")[0]!;
  const refused = info?.install_refused ?? null;
  // aoe installs a pinned adapter itself. A current install refusal supersedes a saved adapter repair.
  const pinned =
    cause?.kind === "agent_cli_missing" ? (
      <>
        {cause.agent} isn't installed where the Daemon runs. Its connector drives the {cause.agent} CLI, so install it
        there{retryAfter}.
      </>
    ) : !refused && cause?.kind === "adapter_setup_failed" ? (
      <>
        AoE couldn't install its copy of <Code>{cause.adapter}</Code>.{" "}
        {retryHere ? "Retry; if it fails again, run" : "Run"} <Code>{repairCommand(cause.adapter, cause.repair)}</Code>{" "}
        where the Daemon runs.
      </>
    ) : !refused && cause?.kind === "adapter_unavailable" ? (
      unavailableRemediation(cause.adapter, cause.reason, retryAfter, cause.repair)
    ) : cause?.kind === "sandbox_config_unreadable" ? (
      unreadableConfigRemediation(cause.path, retryAfter, cause.repair)
    ) : null;
  const launchRefused =
    refusalCode === "worker_capacity_full" || refusalCode === "agent_not_allowed" || refusalCode === "sandbox_required";
  const specific = loginCase
    ? null
    : (pinned ??
      (launchRefused ? message : null) ??
      (refused && cause?.kind !== "auth_required"
        ? null
        : specificRemediation(
            errorText,
            profile,
            name,
            info ? info.sandboxed === true : undefined,
            cause?.kind === "auth_required",
            retryHere,
          )));
  const showRefusal = !loginCase && !specific && refused !== null;
  // This comparison only deduplicates displayed text. Install policy comes from install-info, not the message.
  const refusalInError = refused !== null && errorText.includes(refused);
  const notFound = !showRefusal && ADAPTER_NOT_FOUND.test(errorText);
  const canInstall =
    retryHere && !loginCase && !specific && !refused && info?.install_allowed === true && info.npm_installable;
  const busy = retryState === "retrying" || install.state === "installing";

  const retry = async () => {
    // A setting changed in the TUI shows up on the next attempt.
    setInfoRequest((n) => n + 1);
    await respawnOrShow();
  };
  const retryAction: RecoveryAction = {
    label: retryState === "retrying" ? "Retrying…" : "Retry",
    onClick: () => void retry(),
    testId: "startup-error-banner-retry",
    disabled: busy || !canRecover,
    busy: retryState === "retrying",
  };
  const installAction: RecoveryAction = {
    label:
      install.state === "installing"
        ? "Installing…"
        : info?.sandboxed
          ? "Install in sandbox and retry"
          : "Install and retry",
    onClick: () => void install.install(),
    testId: "startup-error-banner-install",
    disabled: busy || !canRecover,
    busy: install.state === "installing",
  };
  const loginAction: RecoveryAction = {
    label: "Log in",
    onClick: () => setLoginOpen(true),
    testId: "startup-error-banner-login",
    disabled: busy || loginDisabled,
  };
  const switchAction: RecoveryAction[] =
    retryHere && onSwitchToTerminal
      ? [
          {
            label: "Use Terminal view",
            onClick: onSwitchToTerminal,
            testId: "startup-error-banner-terminal",
            disabled: !canRecover,
          },
        ]
      : [];

  const changed =
    retriedError === null || unreadableConfig
      ? null
      : errorLine === startupErrorCause(retriedError)
        ? "Same error as before."
        : launchRefused
          ? null
          : showRefusal || errorText !== firstLine
            ? "It failed differently this time."
            : `It failed differently this time: ${firstLine}`;
  // Show the error once in the summary, even if it is also the current refusal.
  const showsError = Boolean(errorText) && !refusalInError && !changed?.endsWith(`: ${firstLine}`);
  const copy = async () => {
    if (await writeClipboard(message)) setCopied(message);
  };

  return (
    <section
      aria-label="Structured view startup error"
      data-testid="startup-error-banner"
      className="border-b border-status-error/40 bg-status-error/10 px-4 py-3 text-text-primary"
    >
      <div role="alert">
        <h2 className="text-sm font-semibold">
          {loginRequired
            ? "Sandbox login required"
            : loginUnsupported
              ? "Sandbox login not supported"
              : STOP_FENCE.test(message)
                ? `${nameStart} was stopped`
                : retriedError === null
                  ? `${nameStart} couldn't start in Structured view`
                  : `${nameStart} still couldn't start`}
        </h2>
        {changed && (
          <div
            data-testid="startup-error-banner-changed"
            className="mt-1 text-xs md:text-meta wrap-anywhere text-text-primary"
          >
            {changed}
          </div>
        )}
        <div className="mt-1 text-meta text-text-secondary">
          {loginCase ? (
            <pre className="whitespace-pre-wrap font-sans">{message}</pre>
          ) : specific ? (
            specific
          ) : notFound ? (
            <>{nameStart}'s connector wasn't found.</>
          ) : (
            <>
              The connector, the program that links AoE to {name}, didn't start
              {showsError ? ":" : "."}
            </>
          )}
          {!loginCase && !specific && showsError && (
            <pre
              data-testid="startup-error-banner-cause"
              className="mt-1 whitespace-pre-wrap wrap-anywhere rounded-md bg-surface-950 p-2 font-mono text-xs md:text-meta"
            >
              {errorText}
            </pre>
          )}
          {showRefusal && (
            <p className="mt-2 whitespace-pre-wrap wrap-anywhere" data-testid="startup-error-banner-refused">
              {refusalInError ? errorText : refused}
              {retryHere ? " Then Retry." : ""}
            </p>
          )}
        </div>
      </div>
      {!loginCase &&
        !specific &&
        !showRefusal &&
        !canInstall &&
        (info ? (
          <InstallSteps info={info} retryAfter={retryAfter} />
        ) : (
          <p className="mt-2 text-meta text-text-secondary" data-testid="startup-error-banner-install-info">
            {currentAnswer
              ? "AoE couldn't check how this connector is installed."
              : "Checking how this connector is installed…"}
          </p>
        ))}
      {(retryHere || loginRequired) && (
        <RecoveryActionRow
          primary={loginRequired ? loginAction : canInstall ? installAction : retryAction}
          secondary={[...(canInstall || (loginRequired && retryHere) ? [retryAction] : []), ...switchAction]}
          install={install}
        />
      )}
      {restartFailed && (
        <div data-testid="startup-error-banner-sent-stopped" className="mt-2 text-meta text-text-secondary">
          Any message you sent was stopped. Send it again once {name} is ready.
        </div>
      )}
      {loginOpen && !loginDisabled && (
        <SandboxLoginDialog
          tool={tool ?? undefined}
          command={login?.command}
          profile={login?.profile}
          onClose={() => setLoginOpen(false)}
        />
      )}
      <div className="mt-3 border-t border-status-error/30 pt-2">
        <button
          type="button"
          data-testid="startup-error-banner-details"
          aria-expanded={detailsOpen}
          onClick={() => setDetailsOpen(!detailsOpen)}
          className={BUTTON_INLINE}
        >
          Details
        </button>
        {detailsOpen && (
          <div className="mt-2" data-testid="startup-error-banner-details-body">
            <pre className="whitespace-pre-wrap break-all font-mono text-xs md:text-meta text-text-secondary">
              {message}
            </pre>
            <button
              type="button"
              data-testid="startup-error-banner-copy"
              onClick={() => void copy()}
              className={`${BUTTON_INLINE} mt-1`}
            >
              {copied === message ? "Copied" : "Copy"}
            </button>
            <AgentLogDisclosure sessionId={sessionId} />
          </div>
        )}
      </div>
    </section>
  );
}

/** What to run where, for an adapter the dashboard can't install itself. */
function InstallSteps({ info, retryAfter }: { info: AgentInstallInfo; retryAfter: string }) {
  const command = info.container_install_command ?? info.install_command;
  if (!command) {
    return info.doctor_command ? (
      <p className="mt-2 text-meta text-text-secondary">
        Run <Code>{info.doctor_command}</Code> where the Daemon runs{retryAfter}.
      </p>
    ) : null;
  }
  const hint = splitInstallHint(command);
  if (info.sandboxed) {
    return (
      <div className="mt-2 text-meta text-text-secondary" data-testid="startup-error-banner-sandbox-note">
        <p>The connector lives inside the sandbox container, so installing it on the host won't reach it.</p>
        <p className="mt-2">
          Run this {info.container_install_command ? "where the Daemon runs" : "inside the container"}
          {retryAfter}:
        </p>
        <CommandBlock {...hint} testId="startup-error-banner-command" />
        <p className="mt-2">
          This updates the running container only.
          {!runsPluginConnector(info) &&
            ' To keep new Sessions from hitting this, refresh the Sandbox image. When a newer image is published and update checks are on, the dashboard\'s "Sandbox image update available" banner offers Update now to pull it, or shows the command to run.'}
        </p>
      </div>
    );
  }
  return (
    <div className="mt-2 text-meta text-text-secondary">
      <CommandBlock {...hint} testId="startup-error-banner-command" />
      <p className="mt-2">Run this where the Daemon runs{retryAfter}.</p>
    </div>
  );
}

type LogState =
  | { kind: "idle" | "loading" }
  | { kind: "failed"; error: string }
  | { kind: "ok"; exists: boolean; tail: string; truncated: boolean };

/** Lazily fetched tail of the per-session runner log (`aoe acp logs`), for
 *  users without host terminal access. */
function AgentLogDisclosure({ sessionId }: { sessionId: string }) {
  const [open, setOpen] = useState(false);
  const [log, setLog] = useState<LogState>({ kind: "idle" });

  const fetchLog = async () => {
    setLog({ kind: "loading" });
    try {
      const res = await fetch(`/api/sessions/${encodeURIComponent(sessionId)}/acp/worker-log?tail=200`);
      if (!res.ok) {
        const detail = (await res.text().catch(() => "")).slice(0, 200);
        setLog({ kind: "failed", error: `Server returned ${res.status}. ${detail}`.trim() });
        return;
      }
      const body = (await res.json()) as { exists?: boolean; tail?: string; truncated?: boolean };
      setLog({
        kind: "ok",
        exists: Boolean(body.exists),
        tail: typeof body.tail === "string" ? body.tail : "",
        truncated: Boolean(body.truncated),
      });
    } catch (e) {
      setLog({ kind: "failed", error: e instanceof Error ? e.message : String(e) });
    }
  };

  const handleToggle = () => {
    setOpen(!open);
    if (!open && log.kind === "idle") void fetchLog();
  };

  return (
    <div className="mt-2">
      <div className="flex items-center justify-between gap-2">
        <button
          type="button"
          onClick={handleToggle}
          data-testid="acp-agent-log-toggle"
          aria-expanded={open}
          className={BUTTON_INLINE}
        >
          {open ? "Hide agent log" : "Open agent log"}
        </button>
        {open && (
          <button
            type="button"
            onClick={() => void fetchLog()}
            disabled={log.kind === "loading"}
            data-testid="acp-agent-log-refresh"
            className={BUTTON_SECONDARY_SM}
          >
            {log.kind === "loading" ? "Loading…" : "Refresh"}
          </button>
        )}
      </div>
      {open && (
        <div className="mt-2" data-testid="acp-agent-log-body">
          {log.kind === "loading" && <div className="text-meta text-text-secondary">Loading log…</div>}
          {log.kind === "failed" && log.error && (
            <div className="text-meta text-text-secondary">Could not load log: {log.error}</div>
          )}
          {log.kind === "ok" && !log.exists && (
            <div className="text-meta text-text-secondary">
              No log output yet. The worker may not have written anything before exiting.
            </div>
          )}
          {log.kind === "ok" && log.exists && log.tail.length === 0 && (
            <div className="text-meta text-text-secondary">Log file exists but is empty.</div>
          )}
          {log.kind === "ok" && log.exists && log.tail.length > 0 && (
            <>
              {log.truncated && (
                <div className="mb-1 text-meta text-text-secondary">Log is large; showing the tail.</div>
              )}
              <pre
                data-testid="acp-agent-log-pre"
                className="max-h-64 overflow-auto whitespace-pre-wrap break-all rounded bg-surface-950 p-2 font-mono text-[11px] md:text-meta text-text-secondary"
              >
                {log.tail}
              </pre>
            </>
          )}
        </div>
      )}
    </div>
  );
}
