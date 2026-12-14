import type { QueuedReasonInput } from "./queuedReason";

export interface SessionStateInput extends Pick<QueuedReasonInput, "agent" | "waitingFor"> {
  /** The adapter is older than this AoE needs, so it never runs. */
  incompatible: boolean;
  /** What a gone container leaves Send to say; set only while the container is gone. */
  containerGone: string | null;
  /** The Daemon refuses every send. */
  readOnly: boolean;
  /** The Daemon is unreachable, so a send now would be lost. */
  serverDown: boolean;
  workerStarting: boolean;
  /** No live Worker, none starting, and not one a send merely wakes: a send starts one. */
  workerDown: boolean;
  /** Stopped with no trash, archive, snooze or stop under way to explain it. */
  stopped: boolean;
}

/** The card at the end of the transcript; one at a time. */
export type StateCardKind = "adapter" | "container-gone" | "stopped";

export interface ComposerReason {
  text: string;
  /** Send is off, not merely delayed. */
  blocking: boolean;
}

export interface SessionState {
  card: StateCardKind | null;
  /** What Send does now, when that isn't simply sending. */
  reason: ComposerReason | null;
}

export const ADAPTER_REASON = "Update the adapter to send.";

/** The Stopped card's words, kept together so a change of wording is one line. */
export const STOPPED_COPY = {
  title: (agent: string) => `${agent} is stopped`,
  sendOrStart: "Send a message to start it again, or press Start.",
  send: "Send a message to start it again.",
  start: "Press Start to start it again.",
};

/** The card and the line under the composer, from one precedence so they never disagree (#6872). An out-of-date
 *  adapter wins, then a gone container; a start under way shows no card, as its own line covers it. For the line, a
 *  blocking reason wins, a specific one before read-only; then Starting and Stopped. With the Daemon unreachable only
 *  a blocking reason shows: a send that fails then is not kept, so promising it sends later would be untrue. */
export function sessionState(input: SessionStateInput): SessionState {
  const starting = !!input.waitingFor || input.workerStarting;
  const card: StateCardKind | null = input.incompatible
    ? "adapter"
    : input.containerGone
      ? "container-gone"
      : !starting && input.stopped
        ? "stopped"
        : null;
  return { card, reason: reasonFor(input) };
}

function reasonFor(input: SessionStateInput): ComposerReason | null {
  if (input.incompatible) return { text: ADAPTER_REASON, blocking: true };
  if (input.containerGone) return { text: input.containerGone, blocking: true };
  if (input.readOnly) return { text: "This Daemon is read-only, so messages can't be sent.", blocking: true };
  if (input.serverDown) return null;
  if (input.waitingFor) return { text: `Sends when ${input.waitingFor} is ready.`, blocking: false };
  if (input.workerStarting) return { text: `Sends when ${input.agent} starts.`, blocking: false };
  if (input.workerDown) return { text: `${input.agent} is stopped: Send starts it, then sends.`, blocking: false };
  return null;
}
