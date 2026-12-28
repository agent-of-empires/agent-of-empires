import { useEffect, useId, useRef } from "react";

import type { RespawnState } from "../../hooks/useRespawnSession";
import { useServerDown } from "../../lib/connectionState";
import { BUTTON_PRIMARY_SM } from "../../lib/surfaces";
import { Spinner } from "../Dialog";
import { PROMPT_CARD } from "./promptCard";
import { STOPPED_COPY, type StateCardKind } from "./sessionState";

const TONES = {
  warning: "border-status-warning/40 bg-status-warning/5",
  error: "border-status-error/40 bg-status-error/5",
} as const;

/** One state of the Session at the end of the transcript: a title, a sentence, and the fix first. */
export function StateCard({
  kind,
  tone = "warning",
  caption,
  title,
  actions,
  footer,
  children,
}: {
  kind: StateCardKind;
  tone?: keyof typeof TONES;
  /** A short line above the title naming the kind of failure. */
  caption?: React.ReactNode;
  title: string;
  actions?: React.ReactNode;
  footer?: React.ReactNode;
  children?: React.ReactNode;
}) {
  const titleId = useId();
  return (
    <section
      data-testid="state-card"
      data-state={kind}
      aria-labelledby={titleId}
      className={`${PROMPT_CARD} ${TONES[tone]}`}
    >
      <div className="flex flex-col gap-2 px-3 py-3">
        {caption}
        <h2 id={titleId} className="font-medium text-text-primary">
          {title}
        </h2>
        {children && <div className="text-xs md:text-meta text-text-secondary">{children}</div>}
        {actions && <div className="flex flex-wrap gap-2">{actions}</div>}
        {footer}
      </div>
    </section>
  );
}

/** A stopped Worker. Each way back is offered only where the server allows it: a send where it takes prompts, Start
 *  where it allows a restart, and neither where `sandbox.required` refuses this host Session. */
export function StoppedCard({
  start,
  agent,
  restartFailure,
  canRestart: restartAllowed,
  canSend,
  hostRefused = false,
  startRef,
}: {
  /** The Start request, owned by the view so its failure outlives the card (see StartFailedLine). */
  start: { state: RespawnState; respawn: () => Promise<boolean> };
  agent: string;
  restartFailure: string | null;
  canRestart: boolean;
  canSend: boolean;
  hostRefused?: boolean;
  /** Moves the focus on when Start goes away with it. */
  startRef?: React.RefCallback<HTMLButtonElement>;
}) {
  const { state: startState, respawn } = start;
  // A message sent while the Daemon is unreachable may never arrive, so the start line promises no delivery then.
  const daemonDown = useServerDown();
  const canRestart = restartAllowed && !hostRefused;
  const sentence = hostRefused
    ? STOPPED_COPY.hostRefused
    : canSend
      ? canRestart
        ? STOPPED_COPY.sendOrStart
        : STOPPED_COPY.send
      : canRestart
        ? STOPPED_COPY.start
        : null;
  return (
    <StateCard
      kind="stopped"
      title={STOPPED_COPY.title(agent)}
      actions={
        canRestart && (
          <button
            ref={startRef}
            type="button"
            onClick={() => void respawn()}
            disabled={startState === "retrying"}
            aria-busy={startState === "retrying"}
            className={BUTTON_PRIMARY_SM}
          >
            {startState === "retrying" && <Spinner />}
            {startState === "retrying" ? "Starting…" : "Start"}
          </button>
        )
      }
      footer={
        <>
          {restartFailure && (
            <div data-testid="worker-stopped-restart-failure" className="text-xs md:text-meta text-status-error-text">
              Restart failed: {restartFailure} Any message you sent was stopped. Send it again once {agent} starts.
            </div>
          )}
          {startState === "ok" && (
            <div className="text-xs md:text-meta text-status-running">
              {daemonDown ? "Start requested." : `Start requested. Messages send once ${agent} is ready.`}
            </div>
          )}
        </>
      }
    >
      {sentence}
    </StateCard>
  );
}

/** This view's connection gave up retrying while the Daemon still answers, so only Reconnect brings new messages.
 *  `onInView` hears whether Reconnect is on screen, so the strip can say "Connection lost" only while it isn't;
 *  without an observer it is taken as on screen. */
export function OfflineCard({
  hasEverOpened,
  reconnect,
  onInView,
}: {
  hasEverOpened: boolean;
  reconnect: () => void;
  onInView?: (inView: boolean) => void;
}) {
  const button = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    const el = button.current;
    if (!el || !onInView || typeof IntersectionObserver === "undefined") return;
    const observer = new IntersectionObserver((entries) => {
      const entry = entries.at(-1);
      if (entry) onInView(entry.isIntersecting);
    });
    observer.observe(el);
    return () => {
      observer.disconnect();
      onInView(true);
    };
  }, [onInView]);
  return (
    <StateCard
      kind="offline"
      title={hasEverOpened ? "Connection lost" : "Couldn't connect"}
      actions={
        <button ref={button} type="button" onClick={reconnect} className={BUTTON_PRIMARY_SM}>
          Reconnect
        </button>
      }
    >
      New messages won&apos;t show here until this view reconnects.
    </StateCard>
  );
}

/** A refused Start, shown above whatever card the Session comes back to, or none: starting removes the Stopped card,
 *  and a refusal can arrive after that. */
export function StartFailedLine({ error }: { error: string }) {
  return (
    <div role="alert" data-testid="start-failed" className="text-xs md:text-meta text-status-error-text">
      Start failed: {error}
    </div>
  );
}
