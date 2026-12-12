import { rateLimitHold, type QueuedReasonInput } from "./queuedReason";

export interface ComposerReasonInput extends Pick<
  QueuedReasonInput,
  "agent" | "waitingFor" | "rateLimit" | "rateLimitAutoResume" | "rateLimitParked"
> {
  /** Why nothing may be sent, such as a container that is gone. */
  blocked: string | null;
  /** The Daemon refuses every send. */
  readOnly: boolean;
  workerStarting: boolean;
  /** No live Worker and none starting: a send starts one. */
  workerDown: boolean;
}

export interface ComposerReason {
  text: string;
  /** Send is off, not merely delayed. */
  blocking: boolean;
}

function sentence(clause: string): string {
  return `${clause.charAt(0).toUpperCase()}${clause.slice(1)}.`;
}

/** What Send does now, when that isn't simply sending. A blocking reason wins, a specific one before read-only; then Starting, Stopped and
 *  the usage limit, in the state cards' order (#6872). Offline is left out: a send that fails offline is lost. */
export function composerReason(input: ComposerReasonInput): ComposerReason | null {
  if (input.blocked) return { text: input.blocked, blocking: true };
  if (input.readOnly) return { text: "This Daemon is read-only, so messages can't be sent.", blocking: true };
  const delayed = (clause: string): ComposerReason => ({ text: sentence(clause), blocking: false });
  if (input.waitingFor) return delayed(`sends when ${input.waitingFor} is ready`);
  if (input.workerStarting) return delayed(`sends when ${input.agent} starts`);
  if (input.workerDown) return delayed(`${input.agent} is stopped: Send starts it, then sends`);
  if (input.rateLimitParked) return delayed(rateLimitHold(input));
  return null;
}
