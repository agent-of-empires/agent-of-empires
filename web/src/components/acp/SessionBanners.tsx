import { useCallback, useEffect, useId, useLayoutEffect, useRef, useState, type ReactNode } from "react";

import { useRespawnSession } from "../../hooks/useRespawnSession";
import { CancelButton, ConfirmButton, Dialog, Spinner } from "../Dialog";
import { useBusyAction, useConfirmKeys, useDialogFocus } from "../dialogHooks";
import {
  nativeInputAvailable,
  type AcpConnectionUnavailability,
  type AcpState,
  type EstablishmentRevision,
} from "../../lib/acpTypes";
import type { RecoveryActions, RuntimeEvidence, SessionRecovery } from "../../lib/acpTypes";
import { recoverSession, stopSession } from "../../lib/api";
import { RecoveryActionRow, type RecoveryAction } from "./RecoveryActionRow";
import { RATTLES } from "../../lib/rattles";
import { IntegrationLostBanner } from "./IntegrationLostBanner";
import { BUTTON_SECONDARY_SM, BUTTON_WARNING_SM } from "../../lib/surfaces";
import { WarningStrip } from "../panelParts";
import { StartupErrorBanner } from "./StartupErrorBanner";
import { pickWorkerStoppedVariant, showWorkerStoppingBanner } from "./workerStoppedBanner";

/** Worker lifecycle and triage banners stacked above the transcript. */
export function SessionBanners({
  sessionId,
  tool,
  state,
  acpWorkerState,
  sessionStopped,
  sessionRuntimeEpoch,
  trashedAt,
  archivedAt,
  onUnarchive,
  snoozedUntil,
  onRestore,
  onSwitchToTerminal,
  dismissError,
  startingAgent,
  canRestart = false,
  onRestarted,
  onRestartFailed,
  recoveryCurrent = false,
  readOnly = false,
  onAttach,
  onRetryOperation,
  onRecoveryRestarted,
}: {
  sessionId: string;
  /** The session's `tool`, for the sandbox login a startup error offers. */
  tool?: string | null;
  state: AcpState;
  /** Set while a new Session starts: the Agent, as copy names it. */
  startingAgent: string | null;
  /** False where the server refuses a restart: read-only and CityHall dashboards. */
  canRestart?: boolean;
  onRestarted?: (epoch: number, retriedError?: string) => void;
  onRestartFailed?: (epoch: number, message: string, code?: string) => void;
  acpWorkerState: "absent" | "resuming" | "running" | "stopping";
  /** A cursor-fenced server row's durable Stop; undefined is not a non-stopped observation. */
  sessionStopped?: boolean;
  sessionRuntimeEpoch?: string | null;
  trashedAt: string | null;
  archivedAt: string | null;
  onUnarchive?: () => Promise<void>;
  snoozedUntil: string | null;
  onRestore?: () => Promise<boolean> | void;
  onSwitchToTerminal?: () => void;
  dismissError: () => void;
  recoveryCurrent?: boolean;
  readOnly?: boolean;
  onAttach?: () => void;
  onRetryOperation?: () => void;
  onRecoveryRestarted?: () => void;
}) {
  const nativeReady = nativeInputAvailable(state);
  const sandboxLoginRequired = state.startupCause?.kind === "sandbox_login_required";
  const signInRequired = state.startupCause?.kind === "auth_required" || sandboxLoginRequired;
  const startupDiagnosticOnly = nativeReady && !signInRequired;
  const reason = state.integrationLost;
  const startupError = state.startupError;
  const variant = reason
    ? "none"
    : pickWorkerStoppedVariant({
        workerStopped: state.workerStopped,
        startupError,
        trashedAt,
        archivedAt,
        snoozedUntil,
        workerStopping: acpWorkerState === "stopping",
      });
  const healthy =
    !reason &&
    !state.workerStopped &&
    !state.workerRestarting &&
    !state.connectionUnavailable &&
    (!startupError || nativeReady);
  const idle = healthy && !state.turnActive;
  // An unresolved conversation has its own fenced recovery action. Unlike generic
  // Fresh, it keeps unsent follow-ups queued when replacing a lost native channel.
  const recoveringSelection = state.establishmentRevision !== null && state.connectionUnavailable?.source === "native";
  const recovery = recoveringSelection ? null : (state.recovery ?? state.recoveryNotice);
  const errorMessage = state.interactionError?.message ?? (recovery ? null : state.lastError);
  const currentSession = useRef(sessionId);
  useLayoutEffect(() => {
    currentSession.current = sessionId;
  }, [sessionId]);
  const reportRestart = (epoch: number, retriedError?: string) => {
    if (currentSession.current === sessionId) onRestarted?.(epoch, retriedError);
  };
  const reportRestartFailure = (epoch: number, message: string, code?: string) => {
    if (currentSession.current === sessionId) onRestartFailed?.(epoch, message, code);
  };
  // A list poll can temporarily hide the startup line without ending the start. Keep its
  // clock until an authoritative lifecycle event, but do not claim an absent Worker is starting.
  const [episode, setEpisode] = useState<{
    sessionId: string;
    epoch: number;
    runtimeEpoch?: string | null;
    agent: string | null;
    nonStoppedSeen: boolean;
  } | null>(null);
  const previous =
    episode?.sessionId === sessionId &&
    episode.epoch === state.restartEpoch &&
    episode.runtimeEpoch === sessionRuntimeEpoch
      ? episode
      : null;
  // A stale Stopped row from before a launch is not a new Stop. Once the list
  // has shown a non-stopped row, a durable Stop ends this episode.
  const nonStoppedSeen = !!previous?.nonStoppedSeen || sessionStopped === false;
  // Startup Retry retirement is owned by useRetryStop, not this presentation's clock.
  const durableStopped =
    sessionStopped === true && !!previous?.nonStoppedSeen && (!state.restartInFlight || state.retriedError === null);
  const ended =
    nativeReady ||
    startupError !== null ||
    reason !== null ||
    state.connectionUnavailable !== null ||
    state.workerStopped ||
    state.workerRestarting ||
    durableStopped;
  // Retain the retired episode's non-stopped observation until the row starts again
  // or the lifecycle epoch changes. Retry and wake data can outlive a real Stop.
  const clockAgent = ended ? null : (startingAgent ?? previous?.agent ?? null);
  const visibleStart = clockAgent !== null && startingAgent !== null;
  const hiddenByPoll =
    clockAgent !== null &&
    !visibleStart &&
    state.promptWakeEligible &&
    (acpWorkerState === "absent" || acpWorkerState === "stopping");
  const needsRecovery =
    !recovery &&
    !nativeReady &&
    state.establishmentRevision !== null &&
    (startupError !== null ||
      state.connectionUnavailable !== null ||
      state.retrySame ||
      (!visibleStart && !hiddenByPoll && !(durableStopped && state.promptWakeEligible)));
  const keepEpisode = clockAgent !== null || durableStopped;
  if (
    (episode && !previous) ||
    keepEpisode !== !!previous ||
    (keepEpisode && (clockAgent !== previous?.agent || nonStoppedSeen !== previous?.nonStoppedSeen))
  ) {
    setEpisode(
      keepEpisode
        ? { sessionId, epoch: state.restartEpoch, runtimeEpoch: sessionRuntimeEpoch, agent: clockAgent, nonStoppedSeen }
        : null,
    );
  }
  return (
    <>
      {/* A gone container and an incompatible adapter have their own card, which owns recovery. */}
      {startupError &&
        !startupDiagnosticOnly &&
        (!recovery || signInRequired) &&
        state.startupCause?.kind !== "container_missing" &&
        !state.incompatibleAgent && (
          <StartupErrorBanner
            sessionId={sessionId}
            tool={tool}
            message={startupError}
            acpWorkerState={acpWorkerState}
            canRecover={canRestart && !recovery && !needsRecovery && state.connectionUnavailable === null}
            recoveryLineOwnsRetry={!!recovery || needsRecovery}
            loginDisabled={readOnly}
            retriedError={state.retriedError}
            restartFailed={state.restartFailedStart}
            restartEpoch={state.restartEpoch}
            onRetryStarted={reportRestart}
            onRetryFailed={reportRestartFailure}
            cause={state.startupCause}
            refusalCode={state.startupRefusalCode}
            onSwitchToTerminal={onSwitchToTerminal}
          />
        )}
      {startupError && startupDiagnosticOnly && !needsRecovery && <InteractionErrorBanner message={startupError} />}
      {!recovery && state.connectionUnavailable ? (
        <NativeChannelNotice observation={state.connectionUnavailable} current>
          {state.connectionUnavailable.source === "runner_record" &&
            !needsRecovery &&
            canRestart &&
            !trashedAt &&
            !archivedAt &&
            !snoozedUntil &&
            acpWorkerState === "absent" && (
              <RestartDisconnectedAgent
                key={sessionId}
                sessionId={sessionId}
                onRestarted={() => reportRestart(state.restartEpoch)}
              />
            )}
        </NativeChannelNotice>
      ) : !recovery && state.connectionUnavailableNotice ? (
        <NativeChannelNotice observation={state.connectionUnavailableNotice} current={false} />
      ) : null}
      {state.nativeSnapshotSeq !== null &&
        !nativeReady &&
        !state.connectionUnavailable &&
        !needsRecovery &&
        !startingAgent &&
        acpWorkerState === "running" && (
          <div
            className="border-b border-surface-700 px-4 py-2 text-xs text-text-muted"
            data-testid="native-channel-unknown"
          >
            The agent is not ready to receive messages. You can still read your saved messages.
          </div>
        )}
      {reason && <IntegrationLostBanner reason={reason} />}
      {variant === "trashed" && <TrashedWorkerStoppedBanner sessionId={sessionId} onRestore={onRestore} />}
      {variant === "archived" && <ArchivedWorkerStoppedBanner sessionId={sessionId} onUnarchive={onUnarchive} />}
      {variant === "snoozed" && snoozedUntil && (
        <SnoozedWorkerStoppedBanner sessionId={sessionId} snoozedUntil={snoozedUntil} />
      )}
      {state.workerRestarting && !startupError && !reason && !state.workerStopped && !recovery && (
        <WorkerRestartingBanner agentUnresponsive={state.agentUnresponsive} agentOrphaned={state.agentOrphaned} />
      )}
      {(needsRecovery || clockAgent !== null) && (
        <StartupWaitLine
          key={`${sessionId}:${state.restartEpoch}`}
          sessionId={sessionId}
          agent={clockAgent ?? state.agent ?? tool ?? "agent"}
          visible={needsRecovery || visibleStart}
          unresolved={needsRecovery}
          canType={state.establishmentRevision === null || state.promptWakeEligible}
          preparedRetry={state.preparedRetry}
          retrySame={state.retrySame}
          sentPending={state.turnActive || state.hostPromptIntent != null}
          queuedPending={state.queuedPrompts.length > 0}
          canRestart={
            canRestart &&
            !recovery &&
            !trashedAt &&
            !archivedAt &&
            !snoozedUntil &&
            (needsRecovery || state.connectionUnavailable === null)
          }
          restartEpoch={state.restartEpoch}
          establishmentRevision={state.establishmentRevision}
          onRestarted={reportRestart}
          onRestartFailed={reportRestartFailure}
        />
      )}
      {!visibleStart && !needsRecovery && acpWorkerState === "resuming" && healthy && state.lastSeq > 0 && (
        <PulseBanner>
          Resuming structured view worker… cached transcript still available. Queued prompts will send once the agent is
          back online.
        </PulseBanner>
      )}
      {!reason &&
        showWorkerStoppingBanner({
          acpWorkerState,
          startupError,
          restartInFlight: state.restartInFlight,
        }) && <WorkerStoppingBanner />}
      {state.nextWakeupAt && idle && (
        <ScheduledWakeupBanner wakeAt={state.nextWakeupAt} reason={state.nextWakeupReason} />
      )}
      {state.monitorArmed && !state.nextWakeupAt && idle && (
        <ChipBanner tone="violet" icon="👁" detail={state.monitorDescription}>
          Monitoring a background job
        </ChipBanner>
      )}
      {recovery && (
        <SessionRecoveryBanner
          key={sessionId}
          sessionId={sessionId}
          recovery={recovery}
          current={recoveryCurrent && state.recovery !== null}
          readOnly={readOnly}
          requestBusy={state.inflightPromptIds.length > 0}
          onAttach={onAttach}
          onRetryOperation={onRetryOperation}
          onRestarted={onRecoveryRestarted}
        />
      )}
      {errorMessage && <InteractionErrorBanner message={errorMessage} onDismiss={dismissError} />}
    </>
  );
}

function NativeChannelNotice({
  observation,
  current,
  children,
}: {
  observation: AcpConnectionUnavailability;
  current: boolean;
  children?: ReactNode;
}) {
  return (
    <div
      className="border-b border-status-warning/30 bg-status-warning/10 px-4 py-2 text-xs text-status-warning-text"
      data-testid={current ? "native-channel-unavailable" : "native-channel-diagnostic"}
    >
      <div className="font-medium">{current ? "Cannot send messages to the agent" : "Earlier connection problem"}</div>
      <div className="mt-0.5">
        {observation.source === "native" || observation.source === "control"
          ? "The connection to the agent was lost."
          : "We could not confirm the connection to the agent."}{" "}
        Your saved messages are still available.
      </div>
      {children}
    </div>
  );
}

function RestartDisconnectedAgent({ sessionId, onRestarted }: { sessionId: string; onRestarted: () => void }) {
  const { state, error, respawn } = useRespawnSession(sessionId, sessionId, { restart: "recovery" });
  const mounted = useRef(true);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  return (
    <div className="mt-2">
      <p>
        Restart keeps your saved conversation but may interrupt work still running. It will not resend earlier messages.
      </p>
      <button
        type="button"
        className={`${BUTTON_SECONDARY_SM} mt-2`}
        disabled={state === "retrying" || state === "ok"}
        onClick={async () => {
          if ((await respawn()) && mounted.current) onRestarted();
        }}
      >
        {state === "retrying" ? "Restarting…" : "Restart session"}
      </button>
      {error && <p role="alert">{error}</p>}
    </div>
  );
}

/** From this many seconds the line stops saying "You can type now" and only says it's still starting. */
const STILL_STARTING_AFTER_S = 15;
/** Restart is offered once the initialize handshake's 30s bound has passed with no error:
 *  a start still going after that is waiting on `session/new` or `session/load`, which are unbounded. */
const RESTART_OFFERED_AFTER_S = 30;

const reducedMotion = () => window.matchMedia?.("(prefers-reduced-motion: reduce)").matches === true;

/** The one line shown while a new Session starts: the Agent, an elapsed count and
 *  Starting's breathe glyph. An episode's mount or accepted restart starts the count. */
export function StartupWaitLine({
  sessionId,
  agent,
  visible = true,
  unresolved = false,
  canType = true,
  preparedRetry = false,
  retrySame = false,
  sentPending = false,
  queuedPending,
  canRestart,
  restartEpoch,
  establishmentRevision = null,
  onRestarted,
  onRestartFailed,
}: {
  sessionId: string;
  agent: string;
  /** False through a transient poll that hides the line without ending the startup episode. */
  visible?: boolean;
  unresolved?: boolean;
  canType?: boolean;
  preparedRetry?: boolean;
  retrySame?: boolean;
  /** Queued prompts wait on this start; the Daemon sends them to the replacement. */
  queuedPending: boolean;
  canRestart: boolean;
  restartEpoch: number;
  sentPending?: boolean;
  onRestarted?: (epoch: number) => void;
  onRestartFailed?: (epoch: number, message: string, code?: string) => void;
  establishmentRevision?: EstablishmentRevision | null;
}) {
  const [startedAt, setStartedAt] = useState(() => Date.now());
  const mounted = useRef(true);
  const [confirmation, setConfirmation] = useState<{ sessionId: string; revision: EstablishmentRevision } | null>(null);
  const [freshError, setFreshError] = useState<string | null>(null);
  const [retryingSelection, setRetryingSelection] = useState(false);
  const currentSession = useRef(sessionId);
  const currentRevision = useRef(establishmentRevision);
  const visibleRef = useRef(visible);
  useLayoutEffect(() => {
    if (currentSession.current !== sessionId) {
      setConfirmation(null);
      setFreshError(null);
      setStartedAt(Date.now());
    }
    currentSession.current = sessionId;
    currentRevision.current = establishmentRevision;
    visibleRef.current = visible;
  }, [sessionId, establishmentRevision, visible]);
  if (!visible && confirmation) setConfirmation(null);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  const {
    state: restartState,
    error: restartError,
    respawn,
  } = useRespawnSession(sessionId, sessionId, {
    restart: "recovery",
    // The line may unmount while the request runs. Keep the failure for the stopped banner
    // when the line is gone or a server error may have arrived after stopping the worker.
    onFailed: (status, error, _detail, code) => {
      if (currentSession.current !== sessionId) return;
      if ((status !== null && status >= 500) || !mounted.current || !visibleRef.current) {
        onRestartFailed?.(restartEpoch, error, code);
      }
    },
  });
  const restart = async () => {
    const frozen = confirmation;
    if (
      !canRestart ||
      !frozen ||
      !mounted.current ||
      frozen.sessionId !== currentSession.current ||
      currentRevision.current === null ||
      JSON.stringify(frozen.revision) !== JSON.stringify(currentRevision.current)
    ) {
      setConfirmation(null);
      setFreshError("The conversation changed. Review Start fresh again.");
      return;
    }
    setRetryingSelection(false);
    const restarted = await respawn({ revision: frozen.revision, action: "fresh" });
    if (currentSession.current !== frozen.sessionId) return;
    if (mounted.current) setConfirmation(null);
    if (restarted) reportRestart();
  };
  const retrySelection = async () => {
    const revision = establishmentRevision;
    if (!canRestart || (!preparedRetry && !retrySame) || revision === null) return;
    setRetryingSelection(true);
    setFreshError(null);
    const restarted = await respawn(retrySame ? { revision, action: "same" } : undefined);
    if (restarted && currentSession.current === sessionId) reportRestart();
  };
  const reportRestart = () => {
    onRestarted?.(restartEpoch);
    if (mounted.current) setStartedAt(Date.now());
  };
  const costId = useId();
  if (!visible) return null;
  const cost = sentPending
    ? "Unsent messages stay queued. Messages already delivered are not sent again."
    : queuedPending
      ? "Unsent messages stay queued."
      : "";
  const renderLine = (seconds: number, glyph: string) => {
    const elapsed = `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}`;
    const offerRestart =
      canRestart &&
      (unresolved || seconds >= RESTART_OFFERED_AFTER_S || restartState === "retrying" || restartState === "failed");
    return (
      <div
        data-testid={unresolved ? "conversation-recovery-line" : "startup-wait-line"}
        // Right padding below md clears the header collapse toggle that overhangs this edge.
        className="flex flex-wrap items-center gap-x-2 gap-y-0.5 border-b border-surface-700/60 bg-surface-850 py-2 pl-4 pr-12 text-xs md:text-meta text-text-muted md:pr-4"
      >
        {unresolved ? (
          <span className="min-w-0 flex-1 wrap-anywhere">
            {retrySame
              ? "The agent could not open this conversation. Your messages are saved."
              : "We could not confirm which conversation can receive messages. Your saved messages are still available."}
            {retrySame && offerRestart && " Retry, or start fresh without the earlier context."}
          </span>
        ) : (
          <>
            <span aria-hidden className="w-3 shrink-0 font-mono text-text-secondary">
              {glyph}
            </span>
            <span className="min-w-0 flex-1 wrap-anywhere">
              {seconds < STILL_STARTING_AFTER_S
                ? `Starting ${agent}…${canType ? " You can type now." : ""}`
                : `Still starting ${agent}…`}
            </span>
            <span data-testid="startup-wait-elapsed" className="ml-auto shrink-0 font-mono tabular-nums">
              {elapsed}
            </span>
          </>
        )}
        {offerRestart && (preparedRetry || retrySame) && establishmentRevision !== null && (
          <button
            type="button"
            className={`${BUTTON_SECONDARY_SM} shrink-0`}
            disabled={restartState === "retrying" || confirmation !== null}
            aria-busy={restartState === "retrying" && retryingSelection}
            onClick={retrySelection}
          >
            {restartState === "retrying" && retryingSelection ? "Retrying…" : "Retry"}
          </button>
        )}
        {offerRestart && (
          <button
            type="button"
            className={`${BUTTON_SECONDARY_SM} shrink-0`}
            data-testid="startup-wait-restart"
            aria-label={unresolved ? "Start fresh" : `Start fresh ${agent}`}
            disabled={restartState === "retrying" || establishmentRevision === null}
            title={establishmentRevision === null ? "Waiting for current conversation state." : undefined}
            aria-describedby={cost ? costId : undefined}
            aria-busy={restartState === "retrying" && !retryingSelection}
            onClick={() => {
              if (establishmentRevision === null) return;
              setFreshError(null);
              setConfirmation({ sessionId, revision: establishmentRevision });
            }}
          >
            {restartState === "retrying" && !retryingSelection && <Spinner />}
            {restartState === "retrying" && !retryingSelection ? "Starting fresh…" : "Start fresh"}
          </button>
        )}
        {offerRestart && cost && (
          <span id={costId} data-testid="startup-wait-restart-cost" className="basis-full">
            {cost}
          </span>
        )}
        {(freshError || (restartState === "failed" && restartError)) && (
          <span data-testid="startup-wait-restart-error" className="basis-full text-status-error-text">
            {freshError ?? restartError}
          </span>
        )}
        {canRestart && confirmation?.sessionId === sessionId && (
          <StartupFreshDialog
            agent={agent}
            unresolved={unresolved}
            cost={cost}
            onConfirm={restart}
            onCancel={() => setConfirmation(null)}
          />
        )}
      </div>
    );
  };
  return unresolved ? (
    renderLine(0, "")
  ) : (
    <StartupClock key={startedAt} startedAt={startedAt}>
      {renderLine}
    </StartupClock>
  );
}

/** Only a visible clock ticks; a reappearing line counts from its original time. */
function StartupClock({
  startedAt,
  children,
}: {
  startedAt: number;
  children: (seconds: number, glyph: string) => ReactNode;
}) {
  const [seconds, setSeconds] = useState(() => Math.floor((Date.now() - startedAt) / 1000));
  const [frame, setFrame] = useState(0);
  const [still] = useState(reducedMotion);
  useEffect(() => {
    const timer = setInterval(() => setSeconds(Math.floor((Date.now() - startedAt) / 1000)), 1000);
    return () => clearInterval(timer);
  }, [startedAt]);
  useEffect(() => {
    if (still) return;
    const spin = setInterval(() => setFrame((f) => (f + 1) % RATTLES.breathe.frames.length), RATTLES.breathe.interval);
    return () => clearInterval(spin);
  }, [still]);
  return children(seconds, still ? "⣿" : (RATTLES.breathe.frames[frame] ?? "⣿"));
}

function StartupFreshDialog({
  agent,
  unresolved,
  cost,
  onConfirm,
  onCancel,
}: {
  agent: string;
  unresolved: boolean;
  cost: string;
  onConfirm: () => Promise<void>;
  onCancel: () => void;
}) {
  const [starting, confirm] = useBusyAction(onConfirm);
  const confirmRef = useRef<HTMLButtonElement | null>(null);
  useDialogFocus(confirmRef);
  useConfirmKeys(onCancel, confirm, starting);
  return (
    <Dialog
      id="startup-fresh-dialog"
      title="Start fresh?"
      onDismiss={onCancel}
      footer={
        <>
          <CancelButton onClick={onCancel} disabled={starting} />
          <ConfirmButton buttonRef={confirmRef} onClick={confirm} busy={starting} testId="startup-fresh-confirm">
            {starting ? "Starting fresh…" : "Start fresh"}
          </ConfirmButton>
        </>
      }
    >
      <p className="text-meta text-text-secondary">
        {unresolved
          ? "Start a new conversation? Your saved messages stay visible, but the new conversation starts without the old context."
          : `Start a fresh ${agent} conversation? This stops the current start. Any saved messages stay visible, but the new conversation starts without the old context.`}
        {cost && ` ${cost}`}
      </p>
    </Dialog>
  );
}

const PULSE_TONES = {
  warning: ["border-status-warning/30 bg-status-warning/10 text-status-warning-text", "bg-status-warning"],
  sky: ["border-sky-900/60 bg-sky-950/40 text-sky-200", "bg-sky-400"],
} as const;

function PulseBanner({ tone = "warning", children }: { tone?: keyof typeof PULSE_TONES; children: React.ReactNode }) {
  const [box, dot] = PULSE_TONES[tone];
  return (
    <div className={`flex items-center gap-2 border-b ${box} px-4 py-2 text-xs md:text-meta`}>
      <span className={`inline-block h-2 w-2 animate-pulse rounded-full ${dot}`} aria-hidden />
      <span>{children}</span>
    </div>
  );
}

const CHIP_TONES = {
  sky: ["border-sky-900/60 bg-sky-950/40 text-sky-200", "text-sky-300/70"],
  violet: ["border-violet-900/60 bg-violet-950/40 text-violet-200", "text-violet-300/70"],
} as const;

function ChipBanner({
  tone,
  icon,
  detail,
  children,
}: {
  tone: keyof typeof CHIP_TONES;
  icon: string;
  detail: string | null;
  children: React.ReactNode;
}) {
  const [box, dim] = CHIP_TONES[tone];
  return (
    <div className={`flex items-center gap-2 border-b ${box} px-4 py-2 text-xs md:text-meta`}>
      <span aria-hidden className="text-base leading-none">
        {icon}
      </span>
      <span className="truncate">
        {children}
        {detail ? <span className={dim}>: {detail}</span> : null}
      </span>
    </div>
  );
}

function InteractionErrorBanner({
  title = "Action did not complete",
  message,
  onDismiss,
  children,
}: {
  message: string;
  onDismiss?: () => void;
  children?: React.ReactNode;
  title?: string;
}) {
  return (
    <WarningStrip title={title} onDismiss={onDismiss}>
      <span className="block" data-testid="interaction-error">
        {message}
      </span>
      {children}
    </WarningStrip>
  );
}

function runtimeObservation(runtime: RuntimeEvidence): string {
  if (typeof runtime === "object") {
    const code = runtime.pane_exited.exit_code;
    return `Terminal process exit observed${code === null ? "" : ` (code ${code})`}.`;
  }
  switch (runtime) {
    case "pane_alive":
      return "Terminal pane observed alive.";
    case "acp_transport_ready":
      return "Native channel ready. Channel readiness does not prove the OS process is alive.";
    case "acp_transport_closed":
      return "Native channel closed. Channel loss does not prove the OS process exited.";
    case "unknown":
      return "Runtime liveness is unknown.";
  }
}

/** Render server diagnostics and admission without deriving another lifecycle policy. */
export function SessionRecoveryBanner({
  sessionId,
  recovery,
  current,
  readOnly,
  onAttach,
  requestBusy = false,
  onRetryOperation,
  onRestarted,
}: {
  sessionId: string;
  recovery: SessionRecovery;
  current: boolean;
  readOnly: boolean;
  requestBusy?: boolean;
  onAttach?: () => void;
  onRetryOperation?: () => void;
  onRestarted?: () => void;
}) {
  const [busy, setBusy] = useState(false);
  const pending = useRef(false);
  const [requestError, setRequestError] = useState<string | null>(null);
  const [freshConsent, setFreshConsent] = useState<string | null>(null);
  if (freshConsent !== null && (!current || readOnly || freshConsent !== recovery.expected)) setFreshConsent(null);
  const admission = useRef({
    sessionId,
    recovery,
    current,
    readOnly,
    requestBusy,
    onAttach,
    onRetryOperation,
    onRestarted,
  });
  useLayoutEffect(() => {
    admission.current = {
      sessionId,
      recovery,
      current,
      readOnly,
      requestBusy,
      onAttach,
      onRetryOperation,
      onRestarted,
    };
  });
  useLayoutEffect(
    () => () => {
      admission.current.current = false;
    },
    [],
  );
  const run = useCallback(
    async (action: keyof RecoveryActions) => {
      const latest = admission.current;
      if (
        pending.current ||
        latest.requestBusy ||
        !latest.current ||
        latest.sessionId !== sessionId ||
        latest.recovery.expected !== recovery.expected ||
        (action === "retry_operation" &&
          (!recovery.observe_expected || latest.recovery.observe_expected !== recovery.observe_expected)) ||
        !latest.recovery.actions[action] ||
        (action !== "attach" && latest.readOnly)
      )
        return;
      if (action === "attach") return latest.onAttach?.();
      if (action === "retry_operation") return latest.onRetryOperation?.();
      pending.current = true;
      setBusy(true);
      setRequestError(null);
      setFreshConsent(null);
      try {
        const result: { ok: boolean; message?: string } =
          action === "stop"
            ? { ok: (await stopSession(sessionId)) !== null }
            : await recoverSession(sessionId, action === "fresh" ? "fresh" : "same", recovery.expected);
        if (admission.current.sessionId === sessionId) {
          setRequestError(
            result.ok
              ? null
              : (result.message ?? "Recovery request did not complete. Refresh the current observation."),
          );
          if (result.ok && action !== "stop") admission.current.onRestarted?.();
        }
      } finally {
        pending.current = false;
        setBusy(false);
      }
    },
    [sessionId, recovery.expected, recovery.observe_expected],
  );
  const handleAction = useCallback(
    (key: keyof RecoveryActions) => {
      if (key === "fresh") setFreshConsent(recovery.expected);
      else void run(key);
    },
    [recovery.expected, run],
  );
  const action = (key: keyof RecoveryActions, label: string, available = true): RecoveryAction => ({
    label,
    testId: `session-recovery-${key.replaceAll("_", "-")}`,
    disabled: !current || busy || requestBusy || !recovery.actions[key] || !available || (key !== "attach" && readOnly),
    onClick: () => handleAction(key),
    describedBy: `session-recovery-guidance-${sessionId}`,
  });
  return (
    <section data-testid="session-recovery" data-reason={recovery.reason} data-session-id={sessionId}>
      <InteractionErrorBanner message={recovery.diagnostic}>
        <div className="mt-1 space-y-1 text-xs text-text-secondary">
          <p data-testid="session-recovery-reason">Reason: {recovery.reason.replaceAll("_", " ")}</p>
          <p data-testid="session-recovery-scope">
            Operation: {recovery.evidence?.operation.replaceAll("_", " ") ?? "unknown"}. Blocking scope:{" "}
            {recovery.evidence?.blocking_scope ?? "unknown"}.
          </p>
          <p data-testid="session-recovery-runtime">
            {current ? runtimeObservation(recovery.runtime) : "Current runtime observation is unavailable."}
          </p>
          <p data-testid="session-recovery-work">
            {!current
              ? "Current Agent work is unknown."
              : recovery.work_in_progress
                ? "Agent work or retry is ongoing."
                : "No current Agent work is reported."}
          </p>
          {recovery.uncertainty && <p data-testid="session-recovery-uncertainty">{recovery.uncertainty}</p>}
          {!current && (
            <p data-testid="session-recovery-stale">
              Previous diagnostic. Current recovery permissions are unavailable; wait for a current server observation.
            </p>
          )}
          <p id={`session-recovery-guidance-${sessionId}`} data-testid="session-recovery-guidance">
            {recovery.guidance}
          </p>
        </div>
        <RecoveryActionRow
          primary={action("attach", "Attach / observe", !!onAttach)}
          secondary={[
            action("retry_operation", "Compose retry", !!onRetryOperation && !!recovery.observe_expected),
            action("restart_same", "Restart Same"),
            action("stop", "Stop"),
            action("fresh", "Fresh / launch without restore flags"),
          ]}
          install={{ error: null, output: null }}
        />
        {requestError && (
          <p role="alert" className="mt-2 text-xs">
            {requestError}
          </p>
        )}
      </InteractionErrorBanner>
      {freshConsent === recovery.expected && current && recovery.actions.fresh && !readOnly && (
        <FreshRecoveryConfirm onCancel={() => setFreshConsent(null)} onConfirm={() => void run("fresh")} />
      )}
    </section>
  );
}

function FreshRecoveryConfirm({ onCancel, onConfirm }: { onCancel: () => void; onConfirm: () => void }) {
  const confirmRef = useRef<HTMLButtonElement | null>(null);
  useDialogFocus(confirmRef);
  useConfirmKeys(onCancel, onConfirm);
  return (
    <Dialog
      id="session-recovery-fresh-dialog"
      title="Launch without restore flags?"
      onDismiss={onCancel}
      footer={
        <>
          <CancelButton onClick={onCancel} />
          <ConfirmButton
            buttonRef={confirmRef}
            onClick={onConfirm}
            testId="session-recovery-fresh-confirm"
            tone="danger"
          >
            Launch without restore flags
          </ConfirmButton>
        </>
      }
    >
      <p className="text-[13px] text-text-secondary">
        This stops the current runtime and launches without AoE restore flags. Existing native history is not deleted.
        An undeclared wrapper may still restore its own history; this does not promise a new native conversation.
        Pending AoE input is discarded. Blocked or possibly accepted prompts will not be replayed.
      </p>
    </Dialog>
  );
}

/** Orphaned (turn finished, no PromptResponse) wins over unresponsive (ignored cancel). */
export function WorkerRestartingBanner({
  agentUnresponsive,
  agentOrphaned,
}: {
  agentUnresponsive: boolean;
  agentOrphaned: boolean;
}) {
  return (
    <PulseBanner tone="sky">
      {agentOrphaned
        ? "Agent finished but didn't notify the daemon. Restarting worker; your transcript will be preserved."
        : agentUnresponsive
          ? "Agent stopped responding to cancel. Restarting worker; your transcript will be preserved."
          : "Restarting structured view worker… the daemon will respawn the agent with your existing transcript shortly."}
    </PulseBanner>
  );
}

function WorkerStoppingBanner() {
  return (
    <PulseBanner>
      Stopping structured view worker… waiting for the agent process to exit before anything can resume.
    </PulseBanner>
  );
}

// A real wake flips `turnActive` within seconds, so this only clears a stale
// banner left by a fallback wakeup that its primary signal superseded.
const WAKING_GRACE_MS = 10_000;

export function ScheduledWakeupBanner({ wakeAt, reason }: { wakeAt: string; reason: string | null }) {
  const targetMs = Date.parse(wakeAt);
  const [now, setNow] = useState(() => Date.now());
  const [dismissed, setDismissed] = useState(false);
  const elapsed = !Number.isFinite(targetMs) || targetMs <= now;
  // A fresh wake reuses this instance; un-dismiss during render.
  const [prevWakeAt, setPrevWakeAt] = useState(wakeAt);
  if (wakeAt !== prevWakeAt) {
    setPrevWakeAt(wakeAt);
    setDismissed(false);
  }
  useEffect(() => {
    if (elapsed) return;
    const id = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(id);
  }, [elapsed]);
  useEffect(() => {
    if (!elapsed) return;
    const id = setTimeout(() => setDismissed(true), WAKING_GRACE_MS);
    return () => clearTimeout(id);
  }, [elapsed]);
  if (!Number.isFinite(targetMs) || dismissed) return null;
  const remaining = Math.max(0, Math.floor((targetMs - now) / 1000));
  const pad = (n: number) => String(n).padStart(2, "0");
  const wakeDate = new Date(targetMs);
  const clock = `${pad(wakeDate.getHours())}:${pad(wakeDate.getMinutes())}`;
  const inText =
    remaining < 60
      ? `${remaining}s`
      : remaining < 3600
        ? `${Math.floor(remaining / 60)}m ${pad(remaining % 60)}s`
        : `${Math.floor(remaining / 3600)}h ${Math.floor((remaining % 3600) / 60)}m`;
  return (
    <ChipBanner tone="sky" icon="⏰" detail={reason}>
      {elapsed ? "Waking…" : `Asleep until ${clock} (in ${inText})`}
    </ChipBanner>
  );
}

const WARNING_BUTTON = `${BUTTON_WARNING_SM} shrink-0`;

function StoppedPanel({
  testId,
  title,
  action,
  footer,
  children,
}: {
  testId?: string;
  title: string;
  action?: React.ReactNode;
  footer?: React.ReactNode;
  children: React.ReactNode;
}) {
  return (
    <div
      className="border-b border-status-warning/30 bg-status-warning/10 px-4 py-3 text-status-warning-text"
      data-testid={testId}
    >
      <div className="flex items-start justify-between gap-3">
        <div className="flex-1 min-w-0">
          <div className="text-sm font-medium">{title}</div>
          <div className="mt-1 text-xs md:text-meta">{children}</div>
        </div>
        {action}
      </div>
      {footer}
    </div>
  );
}

export function TrashedWorkerStoppedBanner({
  sessionId,
  onRestore,
  terminal = false,
}: {
  sessionId: string;
  onRestore?: () => Promise<boolean> | void;
  /** A terminal Session has no retained view yet, so the body says it must be restored to open. */
  terminal?: boolean;
}) {
  // On success the banner unmounts, so pending only resets on failure.
  const [restoring, setRestoring] = useState(false);
  const handleRestore = () => {
    if (!onRestore || restoring) return;
    setRestoring(true);
    void Promise.resolve(onRestore()).then(
      (ok) => {
        if (ok === false) setRestoring(false);
      },
      () => setRestoring(false),
    );
  };
  return (
    <StoppedPanel
      testId={`acp-trashed-banner-${sessionId}`}
      title="Session in trash"
      action={
        onRestore && (
          <button type="button" onClick={handleRestore} disabled={restoring} className={WARNING_BUTTON}>
            {restoring ? "Restoring…" : "Restore"}
          </button>
        )
      }
    >
      {terminal
        ? "This session is in the trash and its terminal is not opened. Restore it to open the terminal, or delete it permanently from the Trash section in the sidebar."
        : "This session is in the trash. Its transcript and workspace are kept and shown here read-only, but the worker is stopped and will not respawn. Restore it to resume, or delete it permanently from the Trash section in the sidebar."}
    </StoppedPanel>
  );
}

function ArchivedWorkerStoppedBanner({
  sessionId,
  onUnarchive,
}: {
  sessionId: string;
  onUnarchive?: () => Promise<void>;
}) {
  const [unarchiving, setUnarchiving] = useState(false);
  const handleUnarchive = async () => {
    if (!onUnarchive || unarchiving) return;
    setUnarchiving(true);
    try {
      await onUnarchive();
    } finally {
      setUnarchiving(false);
    }
  };
  return (
    <StoppedPanel
      testId={`acp-archived-banner-${sessionId}`}
      title="Session archived"
      action={
        onUnarchive && (
          <button
            type="button"
            onClick={() => void handleUnarchive()}
            disabled={unarchiving}
            className={WARNING_BUTTON}
          >
            {unarchiving ? "Unarchiving…" : "Unarchive"}
          </button>
        )
      }
    >
      You can still read the transcript.
    </StoppedPanel>
  );
}

export function SnoozedWorkerStoppedBanner({ sessionId, snoozedUntil }: { sessionId: string; snoozedUntil: string }) {
  const target = new Date(snoozedUntil);
  const wallClock = Number.isFinite(target.getTime()) ? target.toLocaleString() : snoozedUntil;
  return (
    <StoppedPanel testId={`acp-snoozed-banner-${sessionId}`} title="Session snoozed">
      The structured view worker was shut down until <span className="font-mono">{wallClock}</span>. The reconciler will
      respawn it automatically once the snooze expires, or you can Unsnooze from the sidebar (right-click the row) to
      wake it sooner.
    </StoppedPanel>
  );
}
