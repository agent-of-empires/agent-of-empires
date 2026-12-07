export const SEND_TERMINAL_KEYS_EVENT = "aoe:send-terminal-keys";

export interface SendTerminalKeysDetail {
  sessionId: string;
  data: string;
}

/** Sends `data` to the mounted agent terminal of `sessionId`; with none mounted, nothing happens. */
export function dispatchTerminalKeys(sessionId: string, data: string) {
  window.dispatchEvent(
    new CustomEvent<SendTerminalKeysDetail>(SEND_TERMINAL_KEYS_EVENT, { detail: { sessionId, data } }),
  );
}
