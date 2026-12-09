export const SEND_TERMINAL_KEYS_EVENT = "aoe:send-terminal-keys";

export interface SendTerminalKeysDetail {
  sessionId: string;
  data: string;
  /** Set by the terminal that took the keys: true when sent, else why not. */
  result?: true | string;
}

/**
 * Sends `data` to the mounted agent terminal of `sessionId`, which never queues it. Returns why nothing was sent, or
 * undefined once it was.
 */
export function dispatchTerminalKeys(sessionId: string, data: string): string | undefined {
  const detail: SendTerminalKeysDetail = { sessionId, data };
  window.dispatchEvent(new CustomEvent<SendTerminalKeysDetail>(SEND_TERMINAL_KEYS_EVENT, { detail }));
  if (detail.result === true) return undefined;
  return detail.result ?? "Not sent: the agent's terminal isn't open";
}
