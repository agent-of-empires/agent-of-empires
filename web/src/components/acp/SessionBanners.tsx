import { useEffect, useId, useRef, useState } from "react";

import { useLatestRef } from "../../hooks/useLatestRef";
import { useRespawnSession, type RespawnState } from "../../hooks/useRespawnSession";
import type { AcpState } from "../../lib/acpTypes";
import { RATTLES } from "../../lib/rattles";
import { IntegrationLostBanner } from "./IntegrationLostBanner";
import { BUTTON_SECONDARY_SM, BUTTON_WARNING_SM } from "../../lib/surfaces";
import { Spinner } from "../Dialog";
import { WarningStrip } from "../panelParts";
import { StartupErrorBanner } from "./StartupErrorBanner";
import { isRetryingStart } from "./startupWait";
import { pickWorkerStoppedVariant, showWorkerStoppingBanner } from "./workerStoppedBanner";

/** Worker lifecycle and triage banners stacked above the transcript. */
export function SessionBanners({
  sessionId,
  tool,
  state,
  acpWorkerState,
  sessionStopped = false,
  trashedAt,
  archivedAt,
  onUnarchive,
  snoozedUntil,
  onRestore,
  onSwitchToTerminal,
  dismissError,
  startingAgent,
  canRestart,
  onRestarted,
  onRestartFailed,
}: {
  sessionId: string;
  /** The session's `tool`, for the sandbox login a startup error offers. */
  tool?: string | null;
  state: AcpState;
  /** Set while a new Session starts: the Agent, as copy names it. */
  startingAgent: string | null;
  /** False where the server refuses a restart: read-only and CityHall dashboards. */
  canRestart: boolean;
  onRestarted?: (epoch: number, retriedError?: string) => void;
  onRestartFailed?: (epoch: number, message: string) => void;
  acpWorkerState: "absent" | "resuming" | "running" | "stopping";
  /** The row's durable Stop, rather than an old Worker's restart stop event. */
  sessionStopped?: boolean;
  trashedAt: string | null;
  archivedAt: string | null;
  onUnarchive?: () => Promise<void>;
  snoozedUntil: string | null;
  onRestore?: () => Promise<boolean> | void;
  onSwitchToTerminal?: () => void;
  dismissError: () => void;
}) {
  const variant = pickWorkerStoppedVariant({
    workerStopped: state.workerStopped,
    startupError: state.startupError,
    trashedAt,
    archivedAt,
    snoozedUntil,
    workerStopping: acpWorkerState === "stopping",
  });
  const healthy = !state.startupError && !state.integrationLost && !state.workerStopped && !state.workerRestarting;
  const idle = healthy && !state.turnActive;
  const errorMessage = state.interactionError?.message ?? state.lastError;
  // A list poll can temporarily hide the startup line without ending the start. Keep its
  // clock until an authoritative lifecycle event, but do not claim an absent Worker is starting.
  const [episode, setEpisode] = useState<{
    sessionId: string;
    epoch: number;
    agent: string | null;
    nonStoppedSeen: boolean;
  } | null>(null);
  const previous = episode?.sessionId === sessionId && episode.epoch === state.restartEpoch ? episode : null;
  // A stale Stopped row from before a launch is not a new Stop. Once the list
  // has shown a non-stopped row, a durable Stop ends this episode.
  const nonStoppedSeen = !!previous?.nonStoppedSeen || !sessionStopped;
  const durableStopped = sessionStopped && !!previous?.nonStoppedSeen;
  const ended =
    state.sessionAssigned || state.startupError || state.workerStopped || state.workerRestarting || durableStopped;
  // Retry can still be marked in flight after a real Stop. Retain the retired episode's
  // non-stopped observation until the row starts again or the lifecycle epoch changes.
  const retiredRetry = durableStopped && isRetryingStart(state);
  const clockAgent = retiredRetry ? null : (startingAgent ?? (ended ? null : (previous?.agent ?? null)));
  const keepEpisode = clockAgent !== null || retiredRetry;
  if (
    (episode && !previous) ||
    keepEpisode !== !!previous ||
    (keepEpisode && (clockAgent !== previous?.agent || nonStoppedSeen !== previous?.nonStoppedSeen))
  ) {
    setEpisode(keepEpisode ? { sessionId, epoch: state.restartEpoch, agent: clockAgent, nonStoppedSeen } : null);
  }
  return (
    <>
      {/* A gone container and an incompatible adapter have their own card, which owns recovery. */}
      {state.startupError && state.startupCause?.kind !== "container_missing" && !state.incompatibleAgent && (
        <StartupErrorBanner
          sessionId={sessionId}
          tool={tool}
          message={state.startupError}
          acpWorkerState={acpWorkerState}
          retriedError={state.retriedError}
          restartFailed={state.restartFailedStart}
          restartEpoch={state.restartEpoch}
          onRetryStarted={(epoch, message) => onRestarted?.(epoch, message)}
          onRetryFailed={(epoch, message) => onRestartFailed?.(epoch, message)}
          cause={state.startupCause}
          onSwitchToTerminal={onSwitchToTerminal}
        />
      )}
      {state.integrationLost && <IntegrationLostBanner reason={state.integrationLost} />}
      {variant === "trashed" && <TrashedWorkerStoppedBanner sessionId={sessionId} onRestore={onRestore} />}
      {variant === "archived" && <ArchivedWorkerStoppedBanner sessionId={sessionId} onUnarchive={onUnarchive} />}
      {variant === "snoozed" && snoozedUntil && (
        <SnoozedWorkerStoppedBanner sessionId={sessionId} snoozedUntil={snoozedUntil} />
      )}
      {state.workerRestarting && !state.startupError && !state.workerStopped && (
        <WorkerRestartingBanner agentUnresponsive={state.agentUnresponsive} agentOrphaned={state.agentOrphaned} />
      )}
      {clockAgent && (
        <StartupWaitLine
          key={`${sessionId}:${state.restartEpoch}`}
          sessionId={sessionId}
          agent={clockAgent}
          visible={startingAgent !== null}
          queuedPending={state.queuedPrompts.length > 0}
          canRestart={canRestart}
          restartEpoch={state.restartEpoch}
          onRestarted={onRestarted}
          onRestartFailed={onRestartFailed}
        />
      )}
      {!startingAgent && acpWorkerState === "resuming" && healthy && state.lastSeq > 0 && (
        <PulseBanner>
          Resuming structured view worker… cached transcript still available. Queued prompts will send once the agent is
          back online.
        </PulseBanner>
      )}
      {showWorkerStoppingBanner({
        acpWorkerState,
        startupError: state.startupError,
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
      {errorMessage && <InteractionErrorBanner message={errorMessage} onDismiss={dismissError} />}
    </>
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
  queuedPending,
  canRestart,
  restartEpoch,
  onRestarted,
  onRestartFailed,
}: {
  sessionId: string;
  agent: string;
  /** False through a transient poll that hides the line without ending the startup episode. */
  visible?: boolean;
  /** Queued prompts wait on this start; the Daemon sends them to the replacement. */
  queuedPending: boolean;
  canRestart: boolean;
  restartEpoch: number;
  onRestarted?: (epoch: number) => void;
  onRestartFailed?: (epoch: number, message: string) => void;
}) {
  const [startedAt, setStartedAt] = useState(() => Date.now());
  const mounted = useRef(true);
  const visibleRef = useLatestRef(visible);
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
  } = useRespawnSession(sessionId, null, {
    restart: true,
    // A mounted line shows the failure itself; once the restart's stop has unmounted it, or for a server
    // error, which only follows the stop, the stopped banner names it.
    onFailed: (status, error) => {
      if ((status !== null && status >= 500) || !mounted.current || !visibleRef.current)
        onRestartFailed?.(restartEpoch, error);
    },
  });
  const restart = async () => {
    const epoch = restartEpoch;
    if (!(await respawn())) return;
    onRestarted?.(epoch);
    setStartedAt(Date.now());
  };
  return visible ? (
    <StartupWaitDisplay
      key={startedAt}
      startedAt={startedAt}
      agent={agent}
      queuedPending={queuedPending}
      canRestart={canRestart}
      restartState={restartState}
      restartError={restartError}
      restart={restart}
    />
  ) : null;
}

/** Only a visible clock ticks; a reappearing line counts from the episode's original time. */
function StartupWaitDisplay({
  startedAt,
  agent,
  queuedPending,
  canRestart,
  restartState,
  restartError,
  restart,
}: {
  startedAt: number;
  agent: string;
  queuedPending: boolean;
  canRestart: boolean;
  restartState: RespawnState;
  restartError: string | null;
  restart: () => Promise<void>;
}) {
  const count = () => Math.floor((Date.now() - startedAt) / 1000);
  const [seconds, setSeconds] = useState(count);
  const [frame, setFrame] = useState(0);
  const [still] = useState(reducedMotion);
  useEffect(() => {
    const tick = setInterval(() => setSeconds(Math.floor((Date.now() - startedAt) / 1000)), 1000);
    return () => clearInterval(tick);
  }, [startedAt]);
  useEffect(() => {
    if (still) return;
    const spin = setInterval(() => setFrame((f) => (f + 1) % RATTLES.breathe.frames.length), RATTLES.breathe.interval);
    return () => clearInterval(spin);
  }, [still]);
  const glyph = still ? "⣿" : RATTLES.breathe.frames[frame];
  const elapsed = `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}`;
  const costId = useId();
  const cost = queuedPending ? `Queued messages are sent once ${agent} is ready.` : "";
  const offerRestart =
    canRestart && (seconds >= RESTART_OFFERED_AFTER_S || restartState === "retrying" || restartState === "failed");
  return (
    <div
      data-testid="startup-wait-line"
      // Right padding below md clears the header collapse toggle that overhangs this edge.
      className="flex flex-wrap items-center gap-x-2 gap-y-0.5 border-b border-surface-700/60 bg-surface-850 py-2 pl-4 pr-12 text-xs md:text-meta text-text-muted md:pr-4"
    >
      <span aria-hidden className="w-3 shrink-0 font-mono text-text-secondary">
        {glyph}
      </span>
      <span className="min-w-0 flex-1 wrap-anywhere">
        {seconds < STILL_STARTING_AFTER_S ? `Starting ${agent}… You can type now.` : `Still starting ${agent}…`}
      </span>
      <span data-testid="startup-wait-elapsed" className="ml-auto shrink-0 font-mono tabular-nums">
        {elapsed}
      </span>
      {offerRestart && (
        <button
          type="button"
          data-testid="startup-wait-restart"
          onClick={() => void restart()}
          disabled={restartState === "retrying"}
          aria-describedby={cost ? costId : undefined}
          aria-busy={restartState === "retrying"}
          className={`${BUTTON_SECONDARY_SM} shrink-0`}
        >
          {restartState === "retrying" && <Spinner />}
          {restartState === "retrying" ? "Restarting…" : `Restart ${agent}`}
        </button>
      )}
      {offerRestart && cost && (
        <span id={costId} data-testid="startup-wait-restart-cost" className="basis-full">
          {cost}
        </span>
      )}
      {restartState === "failed" && restartError && (
        <span data-testid="startup-wait-restart-error" className="basis-full text-status-error-text">
          Restart failed: {restartError}
        </span>
      )}
    </div>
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

function InteractionErrorBanner({ message, onDismiss }: { message: string; onDismiss: () => void }) {
  return (
    <WarningStrip title="Action did not complete" onDismiss={onDismiss}>
      <span className="block" data-testid="interaction-error">
        {message}
      </span>
    </WarningStrip>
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
