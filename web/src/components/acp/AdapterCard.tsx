import {
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
  type RefObject,
} from "react";
import { createPortal } from "react-dom";

import type { IncompatibleAgentDetail } from "../../lib/acpTypes";
import {
  fetchAgentInstallInfo,
  fetchUpdateStatus,
  type AgentInstallInfo,
  type InstallAgentResponse,
} from "../../lib/api";
import { useRespawnSession } from "../../hooks/useRespawnSession";
import { splitInstallHint, useAdapterInstall } from "./adapterRecovery";
import { writeClipboard } from "../../lib/clipboard";
import { BUTTON_INLINE, BUTTON_SECONDARY, CAPTION_INLINE } from "../../lib/surfaces";
import { CommandBlock, InlineCode, RecoveryActionRow, type RecoveryAction } from "./RecoveryActionRow";
import { StateCard } from "./StateCard";
import { protocolLabel, protocolSide, adapterFix } from "./adapterProtocol";
import { RecreateContainerDialog } from "../sidebar/RecreateContainerDialog";
import type { RecreateContainer } from "../sidebar/sessionActionTargets";

interface Props {
  detail: IncompatibleAgentDetail;
  sessionId: string;
  restartEpoch?: number;
  /** Used until install-info answers. */
  isSandboxed?: boolean;
  /** Omitted when the screen has no Session to recreate. */
  recreateContainer?: RecreateContainer;
  /** Opens the switch-view confirmation; omitted where the dashboard can't switch to Terminal view. */
  onSwitchToTerminal?: () => void;
  /** Where focus goes when the card leaves while holding it, as it does once a fix from it succeeds. */
  onLeaveWithFocus?: () => void;
}

const SETTING_PATH = 'TUI › Settings › Global › Acp › Advanced › "Let the Web dashboard install Agents"';

const Code = InlineCode;

function createInstallInfoStore(sessionId: string, detail: IncompatibleAgentDetail, restartEpoch: number) {
  let answer: {
    sessionId: string;
    detail: IncompatibleAgentDetail;
    restartEpoch: number;
    info: AgentInstallInfo | null;
  } | null = null;
  let notify: (() => void) | null = null;
  // Focus and visibilitychange often fire together; only the latest read may land.
  let latest = 0;
  const load = () => {
    const seq = ++latest;
    answer = null;
    notify?.();
    const finish = (info: AgentInstallInfo | null) => {
      if (seq !== latest) return;
      answer = { sessionId, detail, restartEpoch, info };
      notify?.();
    };
    void fetchAgentInstallInfo(sessionId).then(finish, () => finish(null));
  };
  const onVisible = () => {
    if (document.visibilityState === "visible") load();
  };
  return {
    getSnapshot: () => answer,
    reload: () => {
      if (notify) load();
    },
    subscribe: (listener: () => void) => {
      notify = listener;
      load();
      window.addEventListener("focus", load);
      document.addEventListener("visibilitychange", onVisible);
      return () => {
        ++latest;
        notify = null;
        window.removeEventListener("focus", load);
        document.removeEventListener("visibilitychange", onVisible);
      };
    },
  };
}

/** install-info, re-read when the page regains focus so a setting turned on in
 *  the TUI unlocks the install without a reload. `failed` while no read has answered
 *  and the last one failed. */
function useInstallInfo(
  sessionId: string,
  detail: IncompatibleAgentDetail,
  restartEpoch: number,
): { info: AgentInstallInfo | null; failed: boolean; reload: () => void } {
  // A new launch can change install-info without replacing the saved compatibility detail.
  const store = useMemo(
    () => createInstallInfoStore(sessionId, detail, restartEpoch),
    [sessionId, detail, restartEpoch],
  );
  const answer = useSyncExternalStore(store.subscribe, store.getSnapshot, () => null);
  const current =
    answer?.sessionId === sessionId && answer.detail === detail && answer.restartEpoch === restartEpoch ? answer : null;
  return {
    info: current?.info ?? null,
    failed: current !== null && current.info === null,
    reload: store.reload,
  };
}

// As the Update banner gives it.
const DAEMON_RESTART_COMMAND = "aoe serve --restart";

interface AoeUpdate {
  command: string;
  /** With update checks off, `aoe update` finds nothing to do, and the Daemon skips detecting the install. */
  checksOff: boolean;
  nightly: boolean;
}

/** What updates AoE on the Daemon's machine, by the Update banner's rule; null until the Daemon answers. */
function useAoeUpdate(enabled: boolean): AoeUpdate | null {
  const [update, setUpdate] = useState<AoeUpdate | null>(null);
  useEffect(() => {
    if (!enabled) return;
    let alive = true;
    void fetchUpdateStatus().then((status) => {
      if (!alive) return;
      setUpdate({
        command: status?.update_command ?? "aoe update",
        checksOff: status?.update_check_mode === "off",
        nightly: /-nightly\./.test(status?.current_version ?? ""),
      });
    });
    return () => {
      alive = false;
    };
  }, [enabled]);
  return update;
}

/** Updates that don't go through the update check, by install method. Cargo and Nix mirror the Daemon's
 *  CARGO_UPDATE_COMMAND and NIX_UPDATE_COMMAND, Homebrew the upgrade `aoe update` runs (src/update/install.rs);
 *  an explicit channel skips the check. */
const manualUpdates = (nightly: boolean) =>
  [
    { method: "release", label: "Install script", command: `aoe update --channel ${nightly ? "nightly" : "stable"}` },
    { method: "homebrew", label: "Homebrew", command: "brew upgrade aoe" },
    {
      method: "cargo",
      label: "Cargo",
      command: "cargo install --git https://github.com/agent-of-empires/agent-of-empires aoe",
    },
    { method: "nix", label: "Nix", command: "nix profile upgrade agent-of-empires" },
  ] as const;

/** Ends the transcript when the adapter compatibility check refuses the Session: what's wrong, the two actions that
 *  fix it from here or carry on, and the steps behind Details. */
export function AdapterCard({
  detail,
  sessionId,
  restartEpoch = 0,
  isSandboxed = false,
  recreateContainer,
  onSwitchToTerminal,
  onLeaveWithFocus,
}: Props) {
  const { info, failed: infoFailed, reload: reloadInfo } = useInstallInfo(sessionId, detail, restartEpoch);
  const missing = info?.current_missing_connector === true;
  const side = missing ? null : protocolSide(detail);
  const repairVerb = missing ? "Install" : "Update";
  const repairing = missing ? "Installing" : "Updating";
  const retryLabel = missing ? "Retry" : "Check again";
  // A newer adapter's only fix is updating AoE, unless a current launch superseded that diagnosis.
  const adapterNewer = side === "adapter_newer";
  // A saved failure doesn't tell us who owns today's connector, on the host or in a sandbox.
  const policyUnknown = info === null && !adapterNewer && detail.kind !== "invalid_proxy_hello";
  const aoeUpdate = useAoeUpdate(adapterNewer);
  const sandboxed = info?.sandboxed ?? isSandboxed;
  const name = info?.display_name ?? null;
  const stepOneId = useId();
  const [detailsOpen, setDetailsOpen] = useState(false);
  // The command copied, so Copied stays with it when a later answer changes the command.
  const [copied, setCopied] = useState<string | null>(null);
  const [recreating, setRecreating] = useState(false);
  const root = useRef<HTMLDivElement>(null);
  const detailsToggle = useRef<HTMLButtonElement>(null);
  // Recreate can move under Details while its dialog is open (a late answer adds an action), so closing returns to
  // the button where it is now, else to Details.
  const [recreateReturn] = useState<RefObject<HTMLElement | null>>(() => ({
    get current() {
      return (
        root.current?.querySelector<HTMLElement>('[data-testid="startup-error-recreate-container"]') ??
        detailsToggle.current
      );
    },
  }));
  const leaveWithFocus = useRef(onLeaveWithFocus);
  // Recreate's dialog is portaled to the body, so focus in it is the card's too while it is open.
  const dialogOpen = useRef(false);
  useLayoutEffect(() => {
    leaveWithFocus.current = onLeaveWithFocus;
    dialogOpen.current = recreating;
  });
  // Runs before the card's nodes are removed, so it still sees whether focus was inside.
  useLayoutEffect(() => {
    const card = root.current;
    return () => {
      const active = document.activeElement;
      const inDialog = dialogOpen.current && !!active?.closest('[role="dialog"]');
      if (card?.contains(active) || inDialog) leaveWithFocus.current?.();
    };
  }, []);
  // Whether focus is on one of the card's controls. Removing the focused node doesn't reach onBlur, so the flag outlives
  // an action a late answer moves under Details and focus follows it there. No deps: any render can move an action.
  const holdsFocus = useRef(false);
  useLayoutEffect(() => {
    if (holdsFocus.current && document.activeElement === document.body) detailsToggle.current?.focus();
  });

  const { state: respawnState, error: respawnError, detail: respawnDetail, respawn } = useRespawnSession(sessionId);
  const retryAndReload = () => respawn().finally(reloadInfo);
  // A version failure that arrives after a successful install is a new detail.
  const [installedFor, setInstalledFor] = useState<IncompatibleAgentDetail | null>(null);
  const install = useAdapterInstall(sessionId, () => {
    setInstalledFor(detail);
    return retryAndReload();
  });
  const failsAgain = installedFor !== null && installedFor !== detail;
  // A refused install applies only to the install-info answer it used.
  const [containerDownFor, setContainerDownFor] = useState<AgentInstallInfo | null>(null);

  const refused = info?.install_refused ?? null;
  const imageHint = sandboxed && !refused && !!info?.install_command;
  // aoe runs its own copy, so a saved detail's global npm command no longer applies.
  // Read separately from install_blocked, which a Read Only or CityHall dashboard fills instead.
  const managedBy = info?.managed_by ?? null;
  const managed = managedBy !== null;
  // Only current install-info confirms the target; a saved detail may name a different connector.
  const hostCommand = managed || refused ? null : info?.install_command || null;
  const manualCommand = managed || refused ? null : sandboxed ? (info?.container_install_command ?? null) : hostCommand;
  // A sandboxed adapter npm can't install has no Daemon-built command; its hint runs in the container.
  const containerHint = sandboxed && !manualCommand ? hostCommand : null;
  // Read-only and CityHall dashboards can neither install nor respawn.
  const observer = info?.install_blocked === "read_only" || info?.install_blocked === "cityhall";
  // A plugin's adapter reports auto_install false, but installs in a container from the plugin's lock.
  const installable =
    !refused &&
    info?.npm_installable === true &&
    (missing || ("auto_install" in detail && (detail.auto_install || info.sandboxed)));
  const webInstall = !observer && !managed && installable;
  // When the refresh confirms the same refusal the request reported, the version line already shows it.
  const repeatsRefusal = refused !== null && !adapterNewer && respawnDetail?.includes(refused);
  const allowed = info?.install_allowed === true;
  // Only the Update steps wait on the container; manual and protocol steps keep their own.
  const containerDown =
    webInstall &&
    (info?.install_blocked === "container_not_running" ||
      (containerDownFor === info && install.errorCode === "container_not_running"));
  // A manual step can't run in a stopped container; Check again respawns the worker, which starts it.
  const manualWaitsOnContainer = !webInstall && info?.install_blocked === "container_not_running";
  // The saved failure says whether a protocol update is available, but only install-info can name its target.
  const protocolCommand =
    !missing && detail.kind === "unsupported_protocol_version" && detail.install_command
      ? (manualCommand ?? containerHint)
      : null;
  const protocolInContainer = sandboxed && !info?.container_install_command;
  const protocolWaitsOnContainer =
    (side === "adapter_older" || protocolCommand !== null) && info?.install_blocked === "container_not_running";
  // The Daemon sends a command only when the adapter is the older side.
  const protocolCommandBlock = protocolCommand && (
    <div className="mt-2">
      <p className="text-meta text-text-secondary" data-testid="startup-error-install-where">
        {protocolWaitsOnContainer ? "Once it's running, run" : "Run"} this{" "}
        {protocolInContainer ? "inside this Session's container" : "where the Daemon runs"}:
      </p>
      <CommandBlock {...splitInstallHint(protocolCommand)} testId="startup-error-install-command" />
    </div>
  );
  const updating = install.state === "installing";
  const busy = respawnState === "retrying" || updating;
  // A stopped container, even one reported after the failure, has its own screen; every other failed update gets this card.
  const updateFailed =
    webInstall && !containerDown && install.state === "failed" && install.errorCode !== "container_not_running";
  // Update & restart is disabled until installs are allowed; its reason shows beside it, not behind Details.
  const needsAllow = webInstall && !containerDown && !allowed;
  const agent = name ?? "the Agent";
  const agentStart = name ?? "The Agent";

  const checkAgain: RecoveryAction = {
    label: respawnState === "retrying" ? (missing ? "Retrying…" : "Checking…") : retryLabel,
    onClick: () => void retryAndReload(),
    testId: "startup-error-restart",
    disabled: busy,
    busy: respawnState === "retrying",
  };
  const repairLabel = missing ? `Install${sandboxed ? " in sandbox" : ""} and retry` : "Update & restart";
  const update: RecoveryAction = {
    label: updating ? `${repairing}…` : updateFailed ? "Try again" : repairLabel,
    onClick: () =>
      void install.install().then((code) => {
        if (code === "container_not_running") setContainerDownFor(info);
      }),
    testId: "startup-error-update-restart",
    disabled: busy || !allowed,
    busy: updating,
    describedBy: needsAllow ? stepOneId : undefined,
  };
  const startContainer: RecoveryAction = {
    label: respawnState === "retrying" ? "Starting…" : "Start the container",
    onClick: () => {
      setContainerDownFor(null);
      void retryAndReload();
    },
    testId: "startup-error-start-container",
    disabled: busy,
    busy: respawnState === "retrying",
  };
  const primary = containerDown ? startContainer : webInstall ? update : checkAgain;
  // AoE can't install this adapter itself, as opposed to a dashboard that may not.
  const notInstallable = !observer && !managed && (missing || "auto_install" in detail) && !installable;
  const allowStep = (
    <Step n={1} title="Allow installs from the Web dashboard">
      Turn on {SETTING_PATH}. The install runs <Code>npm install</Code> as the Daemon's user.
    </Step>
  );
  const fallback = manualCommand && (
    <div className="mt-2" data-testid="startup-error-fallback">
      <p className="text-meta text-text-secondary">
        {updateFailed ? "Try again, or run" : "Or run"} this where the Daemon runs, then {retryLabel}:
      </p>
      <CommandBlock {...splitInstallHint(manualCommand)} testId="startup-error-install-command" />
    </div>
  );

  // A plugin's own adapter comes without a command; only the plugin's documentation has one.
  const withoutCommand = info !== null && !info.install_command && !info.container_install_command;
  const manualTitle = withoutCommand
    ? `${repairVerb} the connector`
    : containerHint
      ? "Run this inside this Session's container"
      : "Run this where the Daemon runs";
  const manualStep =
    manualCommand || containerHint ? (
      <CommandBlock {...splitInstallHint((manualCommand ?? containerHint)!)} testId="startup-error-install-command" />
    ) : (
      <>Use the {missing ? "install" : "update"} instructions for the program this Session runs.</>
    );
  const recreate: RecoveryAction = {
    label: "Recreate container",
    onClick: () => setRecreating(true),
    testId: "startup-error-recreate-container",
    disabled: busy,
  };
  // Waits for install-info, which also names the read-only and CityHall dashboards the server would refuse.
  const canRecreate = info?.sandboxed === true && !observer && recreateContainer?.block === null;
  const secondary = [...(webInstall && !containerDown ? [checkAgain] : []), ...(canRecreate ? [recreate] : [])];
  const terminal: RecoveryAction = {
    label: "Use Terminal view",
    onClick: () => onSwitchToTerminal?.(),
    testId: "startup-error-terminal",
    disabled: busy,
  };
  // A way to keep working where the fix happens elsewhere: on the Daemon's machine, or in another package.
  const offersTerminal =
    !!onSwitchToTerminal &&
    ((!missing && (detail.kind === "unsupported_protocol_version" || detail.kind === "mismatched_agent_name")) ||
      notInstallable);
  // What a person runs by hand to fix it; none where update checks are off, since that needs a line per install method,
  // or for a rejected proxy hello, whose fix is an update the steps can't name.
  const handCommand = adapterNewer
    ? aoeUpdate && !aoeUpdate.checksOff
      ? aoeUpdate.command
      : null
    : refused || (!missing && detail.kind === "invalid_proxy_hello")
      ? null
      : managed
        ? (info?.doctor_command ?? null)
        : !missing && detail.kind === "unsupported_protocol_version"
          ? protocolCommand
          : (manualCommand ?? containerHint);
  const copy: RecoveryAction | null = handCommand
    ? {
        label:
          copied === splitInstallHint(handCommand).command
            ? "Copied"
            : `Copy ${missing ? "install" : "update"} command`,
        onClick: () => {
          const command = splitInstallHint(handCommand).command;
          void writeClipboard(command).then((ok) => setCopied((now) => (ok ? command : now === command ? null : now)));
        },
        testId: "startup-error-copy-command",
      }
    : null;
  const fix = adapterNewer ? [] : [primary];
  const offered = offersTerminal ? [terminal] : [];
  // Two show: the fix from here then the command to run by hand, or, where the fix happens elsewhere, Terminal view
  // then the command. The rest wait behind Details.
  const reread: RecoveryAction = {
    label: "Try again",
    onClick: reloadInfo,
    testId: "startup-error-reread",
  };
  const actions = (
    policyUnknown
      ? infoFailed
        ? [reread]
        : []
      : offersTerminal && !webInstall
        ? [terminal, copy, ...fix, ...secondary]
        : [...fix, copy, ...offered, ...secondary]
  ).filter((a): a is RecoveryAction => a !== null);
  const [firstAction, ...moreActions] = actions;
  const shownActions = moreActions.slice(0, 1);
  const detailActions = moreActions.slice(1);

  return (
    // The alert wraps the whole card, so it is announced as the screen it replaced was.
    <div
      ref={root}
      role="alert"
      aria-live="assertive"
      data-testid="startup-error-screen"
      onFocus={() => (holdsFocus.current = true)}
      onBlur={(e) => {
        if (!e.currentTarget.contains(e.relatedTarget)) holdsFocus.current = false;
      }}
    >
      <StateCard
        kind="adapter"
        tone="error"
        caption={
          <div className={CAPTION_INLINE.replace("text-text-dim", "text-status-error-text")}>
            {updateFailed
              ? `${repairVerb} failed`
              : missing
                ? "Connector missing"
                : detail.kind === "unsupported_protocol_version"
                  ? "Connector not supported"
                  : detail.kind === "invalid_proxy_hello"
                    ? "Agent proxy rejected"
                    : "Connector out of date"}
          </div>
        }
        title={
          updateFailed
            ? `${missing ? `${agentStart}'s connector couldn't be installed` : `${agentStart} couldn't be updated`}${sandboxed ? " in this sandbox" : ""}`
            : missing
              ? `${agentStart}'s connector wasn't found${sandboxed ? " in this sandbox" : ""}`
              : headlineFor(detail, agentStart, sandboxed)
        }
        footer={
          <>
            <p
              data-testid="startup-error-version"
              className="mt-1 break-words font-mono text-[12px] md:text-meta text-text-secondary"
            >
              {updateFailed ? (
                failureLine(install.result, install.error)
              ) : refused && !adapterNewer ? (
                <span data-testid="startup-error-refused">{refused}</span>
              ) : missing ? null : (
                versionLineFor(detail)
              )}
            </p>

            {!missing && !updateFailed && failsAgain && (adapterNewer || (!policyUnknown && !refused)) && (
              <p data-testid="startup-error-fails-again" className="mt-3 text-sm text-status-error-text">
                {adapterNewer
                  ? "The update finished, but the new connector is newer than this AoE, so AoE needs updating instead. Details has the steps."
                  : `The update finished, but the connector still fails the check, so the install didn't change the version it reports.${handCommand ? " Run the update command by hand, then Check again." : ""}`}
              </p>
            )}
            {!updateFailed && containerDown && (
              <p data-testid="startup-error-container-down" className="mt-3 text-sm text-status-error-text">
                This Session's container isn't running. Start the container, then {repairVerb.toLowerCase()} the
                connector.
              </p>
            )}
            {policyUnknown && (
              <p data-testid="startup-error-policy" className="mt-3 text-sm text-text-secondary">
                {infoFailed
                  ? `AoE couldn't check how ${agent}'s connector is installed here, so it can't say how to fix it yet.`
                  : `Checking how ${agent}'s connector is installed here…`}
              </p>
            )}
            {needsAllow && (
              <p id={stepOneId} data-testid="startup-error-allow-hint" className="mt-3 text-sm text-text-secondary">
                Allow installs from the Web dashboard first. Details says where.
              </p>
            )}

            {!observer && firstAction && (
              <RecoveryActionRow
                pair
                primary={firstAction}
                secondary={shownActions}
                install={{
                  // The failed card and the stopped-container steps say this themselves.
                  error:
                    updateFailed ||
                    containerDown ||
                    install.errorCode === "container_not_running" ||
                    (refused && !adapterNewer && install.error?.includes(refused))
                      ? null
                      : install.error,
                  output: updateFailed || containerDown ? null : install.output,
                }}
              />
            )}

            {respawnState === "ok" && (
              <div className="mt-2 text-meta text-text-secondary">
                {missing
                  ? "Retrying. The agent starts once its connector is available."
                  : "Checking again. The connector's version is checked when it starts."}
                {install.recovered > 0 &&
                  ` Also restarting ${install.recovered} other Session${install.recovered === 1 ? "" : "s"} blocked on the same connector.`}
              </div>
            )}
            {respawnState === "failed" && respawnError && !repeatsRefusal && (
              <div className="mt-2 text-xs md:text-meta text-status-error-text">
                {retryLabel} failed: {respawnError}
              </div>
            )}

            <div className="mt-4 border-t border-surface-700 pt-2">
              <button
                ref={detailsToggle}
                type="button"
                data-testid="startup-error-details"
                aria-expanded={detailsOpen}
                onClick={() => setDetailsOpen(!detailsOpen)}
                className={BUTTON_INLINE}
              >
                Details
              </button>
              {detailsOpen && (
                <div data-testid="startup-error-details-body" className="mt-2 space-y-2 text-meta text-text-secondary">
                  {policyUnknown ? null : updateFailed ? (
                    <>
                      {/* Installs turned off since the failure: Try again is disabled until the setting is back on. */}
                      {!allowed && (
                        <ol className="mt-4 text-sm" data-testid="startup-error-steps">
                          {allowStep}
                        </ol>
                      )}
                      {fallback}
                    </>
                  ) : (
                    <ol className="mt-2 space-y-3 text-sm" data-testid="startup-error-steps">
                      {adapterNewer && detail.kind === "unsupported_protocol_version" ? (
                        <>
                          <Step n={1} title={`${adapterFix(detail)} on the Daemon's machine`}>
                            This AoE speaks protocol {protocolLabel(detail.expected)}, and the connector speaks{" "}
                            {protocolLabel(detail.received)}.
                            {aoeUpdate?.checksOff ? (
                              <div className="mt-2 space-y-2" data-testid="startup-error-aoe-update-manual">
                                <p>
                                  Update checks are off on the Daemon's machine, so <Code>aoe update</Code> finds
                                  nothing to do. Run the line for how AoE was installed:
                                </p>
                                {manualUpdates(aoeUpdate.nightly).map(({ method, label, command }) => (
                                  <div key={method}>
                                    {label}
                                    <CommandBlock command={command} testId={`startup-error-aoe-update-${method}`} />
                                  </div>
                                ))}
                              </div>
                            ) : (
                              aoeUpdate && (
                                <div className="mt-2">
                                  <CommandBlock
                                    {...splitInstallHint(aoeUpdate.command)}
                                    testId="startup-error-aoe-update-command"
                                  />
                                </div>
                              )
                            )}
                          </Step>
                          <Step n={2} title="Then restart the Daemon">
                            Run this, or restart it through your service manager. The connector is checked again when
                            the Daemon starts it.
                            <div className="mt-2">
                              <CommandBlock command={DAEMON_RESTART_COMMAND} testId="startup-error-restart-command" />
                            </div>
                          </Step>
                        </>
                      ) : refused ? (
                        <>
                          <Step
                            n={1}
                            title={`Fix what stops AoE ${missing ? "installing" : "updating"} this connector`}
                          >
                            Follow the reason above before {missing ? "retrying" : "checking again"}.
                          </Step>
                          {!observer && <Step n={2} title={`Click ${retryLabel}`} />}
                        </>
                      ) : !missing && detail.kind === "invalid_proxy_hello" ? (
                        <>
                          <Step n={1} title={adapterFix(detail)}>
                            The agent's proxy sent a hello this aoe build rejects: {detail.reason}.
                          </Step>
                          {!observer && <Step n={2} title="Click Check again" />}
                        </>
                      ) : !managed && side === "adapter_older" && detail.kind === "unsupported_protocol_version" ? (
                        <>
                          {protocolWaitsOnContainer && <Step n={1} title="Click Check again to start the container" />}
                          <Step
                            n={protocolWaitsOnContainer ? 2 : 1}
                            title={`${adapterFix(detail)} ${sandboxed ? "inside this Session's container" : "on the Daemon's machine"}`}
                          >
                            {protocolWaitsOnContainer && !protocolCommand ? "Once it's running, install" : "Install"} a
                            version that speaks protocol {protocolLabel(detail.expected)}; this one speaks{" "}
                            {protocolLabel(detail.received)}.{protocolCommandBlock}
                          </Step>
                          {!observer && <Step n={protocolWaitsOnContainer ? 3 : 2} title="Click Check again" />}
                        </>
                      ) : !missing && !managed && detail.kind === "unsupported_protocol_version" ? (
                        <>
                          {protocolWaitsOnContainer && <Step n={1} title="Click Check again to start the container" />}
                          <Step
                            n={protocolWaitsOnContainer ? 2 : 1}
                            title={`Install a connector that speaks protocol ${protocolLabel(detail.expected)}`}
                          >
                            This AoE speaks protocol {protocolLabel(detail.expected)}; the connector speaks{" "}
                            {protocolLabel(detail.received)}. Install a connector version for protocol{" "}
                            {protocolLabel(detail.expected)}, or update AoE.
                            {protocolCommandBlock}
                          </Step>
                          {!observer && <Step n={protocolWaitsOnContainer ? 3 : 2} title="Click Check again" />}
                        </>
                      ) : containerDown ? (
                        <>
                          <Step n={1} title="Click Start the container" />
                          <Step n={2} title={`Then ${repairVerb.toLowerCase()} the connector`}>
                            This action comes back here once the container is running.
                          </Step>
                        </>
                      ) : webInstall ? (
                        <>
                          {allowed ? (
                            <Step n={1} done title="Installs from the Web dashboard are allowed" />
                          ) : (
                            allowStep
                          )}
                          {updating ? (
                            <Step n={2} title={`${repairing} ${sandboxed ? "inside the container" : agent}`}>
                              {agentStart} restarts when it's done.
                            </Step>
                          ) : (
                            <Step n={2} title={`${repairVerb} ${agent}${sandboxed ? " in this sandbox" : ""}`}>
                              AoE installs it {sandboxed ? "in this Session's container" : "where the Daemon runs"},
                              then restarts the Agent.
                              {fallback}
                            </Step>
                          )}
                        </>
                      ) : managed ? (
                        <Step n={1} title={observer ? "Restart the agent from the TUI" : `Click ${retryLabel}`}>
                          <div data-testid="startup-error-managed">
                            {managedBy === "prebuilt" ? (
                              <>
                                AoE runs {agent}'s connector from <Code>AOE_ACP_ADAPTERS_DIR</Code>. Replace it there,
                                or unset the variable, first.
                              </>
                            ) : managedBy === "auto_install_off" ? (
                              <>
                                AoE runs its own copy of {agent}'s connector, and <Code>acp.auto_install_adapters</Code>{" "}
                                is off. Run this first:
                                {info?.doctor_command && (
                                  <CommandBlock command={info.doctor_command} testId="startup-error-doctor-command" />
                                )}
                              </>
                            ) : (
                              <>
                                AoE installs its own copy of {agent}'s connector when the Session starts, so there's
                                nothing to install by hand.
                              </>
                            )}
                          </div>
                        </Step>
                      ) : manualWaitsOnContainer ? (
                        <>
                          <Step n={1} title={`Click ${retryLabel} to start the container`} />
                          <Step n={2} title={manualTitle}>
                            {notInstallable && `AoE can't ${repairVerb.toLowerCase()} this connector for you. `}
                            Once it's running, {withoutCommand ? `${repairVerb.toLowerCase()} it` : "run this"}, then{" "}
                            {retryLabel}:<div className="mt-2">{manualStep}</div>
                          </Step>
                        </>
                      ) : (
                        <>
                          <Step n={1} title={manualTitle}>
                            {notInstallable && (
                              <p data-testid="startup-error-manual-why">
                                AoE can't {repairVerb.toLowerCase()} this connector for you.{" "}
                                {withoutCommand ? `${repairVerb} it` : "Run this"}{" "}
                                {containerHint || (withoutCommand && sandboxed)
                                  ? "inside this Session's container"
                                  : "on the Daemon's machine"}
                                , then {retryLabel}.
                              </p>
                            )}
                            {manualStep}
                          </Step>
                          <Step n={2} title={observer ? "Restart the agent from the TUI" : `Click ${retryLabel}`}>
                            {observer &&
                              (info?.install_blocked === "cityhall"
                                ? "A CityHall dashboard can't restart the agent."
                                : "This dashboard is read-only, so it can't restart the agent.")}
                          </Step>
                        </>
                      )}
                    </ol>
                  )}
                  {!observer && detailActions.length > 0 && (
                    <div className="flex flex-wrap items-center gap-2" data-testid="startup-error-more-actions">
                      {detailActions.map((action) => (
                        <button
                          key={action.testId}
                          type="button"
                          data-testid={action.testId}
                          onClick={action.onClick}
                          disabled={action.disabled}
                          aria-busy={action.busy || undefined}
                          className={BUTTON_SECONDARY}
                        >
                          {action.label}
                        </button>
                      ))}
                    </div>
                  )}
                  {updateFailed && install.output && (
                    <pre
                      data-testid="startup-error-install-output"
                      className="max-h-40 overflow-auto whitespace-pre-wrap break-all rounded-md border border-surface-700 bg-surface-950 p-2 font-mono text-[11px] md:text-meta text-text-secondary"
                    >
                      {install.output}
                    </pre>
                  )}
                  {!missing && <p>{rationaleFor(detail)}</p>}
                  {(canRecreate || imageHint) && (
                    <p>
                      {imageHint &&
                        "Refreshing the Sandbox image fixes new Sessions only: this Session's container keeps the image it started with. When a newer image is published and update checks are on, the dashboard's \"Sandbox image update available\" banner offers Update now to pull it, or shows the command to run. "}
                      {canRecreate &&
                        "Recreate container restarts this Session on the current image; files outside the Working directory and mounted folders are lost."}
                    </p>
                  )}
                  {adapterNewer ? (
                    <p data-testid="startup-error-recheck">
                      The check runs again once the updated AoE's Daemon restarts and starts the connector.
                    </p>
                  ) : !missing && !policyUnknown ? (
                    <p data-testid="startup-error-recheck">
                      Check again restarts the agent, which runs the check again. <Code>aoe serve</Code> doesn't need a
                      restart.
                    </p>
                  ) : null}
                  {missing && <p>Earlier compatibility check:</p>}
                  <DetailRows detail={detail} sandboxed={sandboxed} />
                </div>
              )}
            </div>
            {recreating &&
              recreateContainer?.block === null &&
              createPortal(
                <RecreateContainerDialog
                  sessionId={sessionId}
                  sessionTitle={recreateContainer.title}
                  onClose={() => setRecreating(false)}
                  returnTo={recreateReturn}
                />,
                document.body,
              )}
          </>
        }
      />
    </div>
  );
}

function Step({
  n,
  id,
  done = false,
  title,
  children,
}: {
  n: number;
  id?: string;
  done?: boolean;
  title: string;
  children?: React.ReactNode;
}) {
  return (
    <li id={id} className="flex gap-3" data-testid={`startup-error-step-${n}`} data-done={done || undefined}>
      <span
        aria-hidden
        className={`flex h-6 w-6 shrink-0 items-center justify-center rounded-full text-xs md:text-meta font-semibold ${
          done ? "bg-status-running/20 text-status-running" : "bg-surface-800 text-text-subtle"
        }`}
      >
        {done ? "✓" : n}
      </span>
      <div className="min-w-0 flex-1">
        <div className="font-medium text-text-primary">{title}</div>
        {children && <div className="mt-0.5 text-meta text-text-secondary">{children}</div>}
      </div>
    </li>
  );
}

/** `agent` is the Agent's name, or "The Agent" until install-info names it. */
function headlineFor(detail: IncompatibleAgentDetail, agent: string, sandboxed: boolean): string {
  switch (detail.kind) {
    case "incompatible_agent_version":
      return `${agent} needs an update${sandboxed ? " in this sandbox" : ""}`;
    case "missing_agent_info":
      return `${agent} didn't report its version`;
    case "mismatched_agent_name":
      // The adapter itself is the wrong package, so it keeps the word.
      return `${agent}'s connector isn't the package AoE expects`;
    case "unparseable_agent_version":
      return `${agent} reported a version AoE can't read`;
    case "unsupported_protocol_version": {
      const side = protocolSide(detail);
      if (side === "adapter_newer") return `${agent}'s connector is newer than this version of AoE`;
      if (side === "adapter_older") return `${agent}'s connector is too old for this version of AoE`;
      return `${agent} uses a protocol this AoE doesn't support`;
    }
    case "invalid_proxy_hello":
      return `${agent}'s plugin isn't compatible with this AoE`;
  }
}

function versionLineFor(detail: IncompatibleAgentDetail): string {
  switch (detail.kind) {
    case "incompatible_agent_version":
      // The scoped name is in Details; the short one keeps this line from wrapping.
      return `${detail.package_name.replace(/^@[^/]+\//, "")} ${detail.installed} · needs ${detail.required} or newer`;
    case "missing_agent_info":
      return `${detail.expected_package} · no version reported`;
    case "mismatched_agent_name":
      return `${detail.received} reported · expected ${detail.expected}`;
    case "unparseable_agent_version":
      return `${detail.package_name} "${detail.raw_version}" · needs ${detail.required} or newer`;
    case "unsupported_protocol_version":
      return `protocol ${protocolLabel(detail.received)} · this AoE speaks ${protocolLabel(detail.expected)}`;
    case "invalid_proxy_hello":
      return detail.reason;
  }
}

/** npm's exit code; without one, why there's none. */
function failureLine(result: InstallAgentResponse | null, error: string | null): string {
  if (result?.exit_code != null) return `npm exited with code ${result.exit_code}`;
  if (result) return "npm stopped before it exited";
  return error ?? "The update didn't run";
}

function rationaleFor(detail: IncompatibleAgentDetail): string {
  switch (detail.kind) {
    case "incompatible_agent_version":
      return `aoe relies on behavior that ${detail.package_name} versions before ${detail.required} don't have, such as memory_recall tool calls and the native cancelled stop reason.`;
    case "missing_agent_info":
      return `The connector returned no package version when it started. That usually means a stale install or a wrapper that strips the metadata.`;
    case "mismatched_agent_name":
      return `The connector identified itself as ${detail.received}. That usually means a wrapper script or a stale binary is found first on PATH.`;
    case "unparseable_agent_version":
      return `The connector reported "${detail.raw_version}", which isn't a semver version.`;
    case "unsupported_protocol_version":
      return `The connector is from an older or newer generation than this aoe build supports.`;
    case "invalid_proxy_hello":
      return `The plugin's proxy hello was rejected.`;
  }
}

function DetailRows({ detail, sandboxed }: { detail: IncompatibleAgentDetail; sandboxed: boolean }) {
  const rows: Array<[string, string]> = [];
  switch (detail.kind) {
    case "incompatible_agent_version":
      rows.push(
        ["Package", detail.package_name],
        ["Installed", detail.installed],
        ["Required", `>=${detail.required}`],
      );
      break;
    case "missing_agent_info":
      rows.push(["Expected package", detail.expected_package]);
      break;
    case "mismatched_agent_name":
      rows.push(["Expected", detail.expected], ["Received", detail.received]);
      break;
    case "unparseable_agent_version":
      rows.push(
        ["Package", detail.package_name],
        ["Raw version", detail.raw_version],
        ["Required", `>=${detail.required}`],
      );
      break;
    case "unsupported_protocol_version":
      rows.push(
        ["Expected protocol", protocolLabel(detail.expected)],
        ["Received protocol", protocolLabel(detail.received)],
      );
      break;
    case "invalid_proxy_hello":
      rows.push(["Reason", detail.reason]);
      break;
  }
  rows.push(["Where", sandboxed ? "This Session's container" : "Host, where the Daemon runs"]);
  return (
    <dl className="grid grid-cols-[max-content_1fr] gap-x-3 gap-y-1 font-mono text-[11px] md:text-meta text-text-secondary">
      {rows.map(([label, value]) => (
        <div key={label} className="contents">
          <dt className="font-medium text-text-secondary">{label}</dt>
          <dd className="break-all">{value}</dd>
        </div>
      ))}
    </dl>
  );
}
