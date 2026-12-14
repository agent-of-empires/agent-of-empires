import { useId } from "react";

import { useRespawnSession } from "../../hooks/useRespawnSession";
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
 *  where it allows a restart. */
export function StoppedCard({
  sessionId,
  agent,
  restartFailure,
  canRestart,
  canSend,
}: {
  sessionId: string;
  agent: string;
  restartFailure: string | null;
  canRestart: boolean;
  canSend: boolean;
}) {
  const { state: startState, error: startError, respawn } = useRespawnSession(sessionId);
  const sentence = canSend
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
              Start requested. Messages send once {agent} is ready.
            </div>
          )}
          {startState === "failed" && startError && (
            <div className="text-xs md:text-meta text-status-error-text">Start failed: {startError}</div>
          )}
        </>
      }
    >
      {sentence}
    </StateCard>
  );
}
