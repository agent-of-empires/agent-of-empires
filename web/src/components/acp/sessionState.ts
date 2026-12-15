import type { QueuedReasonInput } from "./queuedReason";

export interface SessionStateInput extends Pick<QueuedReasonInput, "agent" | "waitingFor"> {
  /** What an adapter that failed the compatibility check leaves Send to say; set only while it is refused. */
  incompatible: string | null;
  /** What a gone container leaves Send to say; set only while the container is gone. */
  containerGone: string | null;
  /** The Daemon refuses every send. */
  readOnly: boolean;
  /** The Daemon is unreachable; a send that fails then goes back in the composer. */
  serverDown: boolean;
  /** This view's connection stopped retrying while the Daemon itself answers. */
  offline: boolean;
  workerStarting: boolean;
  /** No live Worker, none starting, and not one a send merely wakes: a send starts one. */
  workerDown: boolean;
  /** Stopped with no trash, archive, snooze or stop under way to explain it. */
  stopped: boolean;
}

/** The card at the end of the transcript; one at a time. */
export type StateCardKind = "adapter" | "container-gone" | "offline" | "stopped";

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

/** The Stopped card's words, kept together so a change of wording is one line. */
export const STOPPED_COPY = {
  title: (agent: string) => `${agent} is stopped`,
  sendOrStart: "Send a message to start it again, or press Start.",
  send: "Send a message to start it again.",
  start: "Press Start to start it again.",
};

/** The serverDown line: a send that fails while the Daemon is away is given back to the composer. */
export const SERVER_DOWN_LINE = "Can't reach the Daemon right now. Your message stays here if it doesn't send.";

/** Card precedence, first match wins. A start under way shows no Stopped card, as its own line covers it. */
const CARD_ORDER: ReadonlyArray<[StateCardKind, (input: SessionStateInput, starting: boolean) => boolean]> = [
  ["adapter", (input) => !!input.incompatible],
  ["container-gone", (input) => !!input.containerGone],
  ["offline", (input) => input.offline],
  ["stopped", (input, starting) => !starting && input.stopped],
];

/** The card and the line under the composer, from one precedence so they never disagree (#6872). For the line, a
 *  blocking reason wins, a specific one before read-only; with the Daemon unreachable its line outranks Starting and
 *  Stopped, whose sends wait on it. */
export function sessionState(input: SessionStateInput): SessionState {
  const starting = !!input.waitingFor || input.workerStarting;
  const card = CARD_ORDER.find(([, applies]) => applies(input, starting))?.[0] ?? null;
  return { card, reason: reasonFor(input) };
}

function reasonFor(input: SessionStateInput): ComposerReason | null {
  if (input.incompatible) return { text: input.incompatible, blocking: true };
  if (input.containerGone) return { text: input.containerGone, blocking: true };
  if (input.readOnly) return { text: "This Daemon is read-only, so messages can't be sent.", blocking: true };
  if (input.serverDown) return { text: SERVER_DOWN_LINE, blocking: false };
  if (input.waitingFor) return { text: `Sends when ${input.waitingFor} is ready.`, blocking: false };
  if (input.workerStarting) return { text: `Sends when ${input.agent} starts.`, blocking: false };
  if (input.workerDown) return { text: `${input.agent} is stopped: Send starts it, then sends.`, blocking: false };
  return null;
}
