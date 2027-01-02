import type { QueuedReasonInput } from "./queuedReason";

export interface SessionStateInput extends Pick<QueuedReasonInput, "agent" | "waitingFor"> {
  /** What an adapter that failed the compatibility check leaves Send to say; set only while it is refused. */
  incompatible: string | null;
  /** What a gone container leaves Send to say; set only while the container is gone. */
  containerGone: string | null;
  /** The Daemon refuses every send. */
  readOnly: boolean;
  conversationUnresolved: boolean;
  /** The Daemon is unreachable; a send that fails then is marked in the transcript. */
  serverDown: boolean;
  /** This view's connection stopped retrying while the Daemon itself answers. */
  offline: boolean;
  workerStarting: boolean;
  /** No live Worker, none starting, and not one a send merely wakes: a send starts one. */
  workerDown: boolean;
  /** `sandbox.required` refuses to start this host Session, by a send or Start. */
  hostRefused: boolean;
  /** Stopped with no trash, archive, snooze or stop under way to explain it. */
  stopped: boolean;
  /** A sandbox image build, which a start is waiting on: no recovery is offered until it ends. */
  building?: boolean;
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
  /** The connection is lost but a card that outranks the offline card shows, so Reconnect goes in the strip. */
  reconnectInStrip: boolean;
}

/** The Stopped card's words, kept together so a change of wording is one line. */
export const STOPPED_COPY = {
  title: (agent: string) => `${agent} is stopped`,
  sendOrStart: "Send a message to start it again, or press Start.",
  send: "Send a message to start it again.",
  start: "Press Start to start it again.",
  hostRefused:
    "It can't start again: it runs on the host, and sandbox.required is on in the global config on the computer running AoE.",
};

/** The serverDown line: a send that fails while the Daemon is away is marked in the transcript. */
export const SERVER_DOWN_LINE =
  "Can't reach the Daemon right now. If a message doesn't go through, it will be marked in the transcript.";

/** Card precedence, first match wins. A start under way shows no Stopped card, as its own line covers it. */
const CARD_ORDER: ReadonlyArray<[StateCardKind, (input: SessionStateInput, starting: boolean) => boolean]> = [
  ["adapter", (input) => !!input.incompatible],
  ["container-gone", (input) => !!input.containerGone],
  ["offline", (input) => input.offline],
  ["stopped", (input, starting) => !starting && !input.conversationUnresolved && input.stopped],
];

/** The card and the line under the composer, from one precedence so they never disagree (#6872). For the line, a
 *  blocking reason wins, a specific one before read-only; with the Daemon unreachable its line outranks Starting and
 *  Stopped, whose sends wait on it. */
export function sessionState(raw: SessionStateInput): SessionState {
  const input = raw.building
    ? { ...raw, incompatible: null, containerGone: null, stopped: false, workerDown: false, workerStarting: true }
    : raw;
  const starting = !!input.waitingFor || input.workerStarting;
  const card = CARD_ORDER.find(([, applies]) => applies(input, starting))?.[0] ?? null;
  return { card, reason: reasonFor(input), reconnectInStrip: input.offline && card !== "offline" };
}

function reasonFor(input: SessionStateInput): ComposerReason | null {
  if (input.incompatible) return { text: input.incompatible, blocking: true };
  if (input.containerGone) return { text: input.containerGone, blocking: true };
  if (input.readOnly) return { text: "This Daemon is read-only, so messages can't be sent.", blocking: true };
  if (input.conversationUnresolved)
    return { text: "Messages can't be sent until the conversation is ready.", blocking: true };
  if (input.serverDown) return { text: SERVER_DOWN_LINE, blocking: false };
  if (input.waitingFor) return { text: `Sends when ${input.waitingFor} is ready.`, blocking: false };
  if (input.workerStarting) return { text: `Sends when ${input.agent} starts.`, blocking: false };
  if (input.workerDown && input.hostRefused)
    return { text: `${input.agent} is stopped and can't start: sandbox.required is on.`, blocking: false };
  if (input.workerDown) return { text: `${input.agent} is stopped: Send starts it, then sends.`, blocking: false };
  return null;
}
