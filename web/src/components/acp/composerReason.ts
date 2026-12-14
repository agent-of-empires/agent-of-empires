import type { QueuedReasonInput } from "./queuedReason";

export interface ComposerReasonInput extends Pick<QueuedReasonInput, "agent" | "waitingFor"> {
  /** Why nothing may be sent, such as a container that is gone. */
  blocked: string | null;
  /** The Daemon refuses every send. */
  readOnly: boolean;
  /** The Daemon is unreachable, so a send now would be lost. */
  serverDown: boolean;
  workerStarting: boolean;
  /** No live Worker, none starting, and not one a send merely wakes: a send starts one. */
  workerDown: boolean;
}

export interface ComposerReason {
  text: string;
  /** Send is off, not merely delayed. */
  blocking: boolean;
}

/** What Send does now, when that isn't simply sending. A blocking reason wins, a specific one before read-only;
 *  then Starting and Stopped, in the state cards' order (#6872). With the Daemon unreachable only a blocking
 *  reason shows: a send that fails then is not kept, so promising it sends later would be untrue. */
export function composerReason(input: ComposerReasonInput): ComposerReason | null {
  if (input.blocked) return { text: input.blocked, blocking: true };
  if (input.readOnly) return { text: "This Daemon is read-only, so messages can't be sent.", blocking: true };
  if (input.serverDown) return null;
  if (input.waitingFor) return { text: `Sends when ${input.waitingFor} is ready.`, blocking: false };
  if (input.workerStarting) return { text: `Sends when ${input.agent} starts.`, blocking: false };
  if (input.workerDown) return { text: `${input.agent} is stopped: Send starts it, then sends.`, blocking: false };
  return null;
}
