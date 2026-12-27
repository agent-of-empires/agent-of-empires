export const FOCUS_TERMINAL_EVENT = "aoe:focus-terminal";

export type TerminalFocusTarget = "agent" | "paired" | "composer";

export interface FocusTerminalDetail {
  target: TerminalFocusTarget;
  /** The paired terminal meant; omitted, any view of the target takes it. */
  terminalIndex?: number;
  /** The Session whose terminal is meant; omitted, any Session's. */
  sessionId?: string;
}

export function dispatchFocusTerminal(target: TerminalFocusTarget, terminalIndex?: number, sessionId?: string) {
  window.dispatchEvent(
    new CustomEvent<FocusTerminalDetail>(FOCUS_TERMINAL_EVENT, {
      detail: { target, terminalIndex, sessionId },
    }),
  );
}

/** Whether a focus intent is for the view of `target` at `terminalIndex` of `sessionId`. */
export function focusIntentMatches(
  intent: FocusTerminalDetail | null | undefined,
  target: TerminalFocusTarget,
  terminalIndex?: number,
  sessionId?: string,
): boolean {
  return (
    intent?.target === target &&
    (intent.terminalIndex === undefined || intent.terminalIndex === terminalIndex) &&
    (intent.sessionId === undefined || intent.sessionId === sessionId)
  );
}

let pendingFocus: FocusTerminalDetail | null = null;

function clearPendingTerminalFocus() {
  if (pendingFocus && pendingFocus.target !== "composer") {
    document.removeEventListener("focusin", clearPendingTerminalFocus, true);
  }
  pendingFocus = null;
}

export function setPendingTerminalFocus(target: TerminalFocusTarget, terminalIndex?: number, sessionId?: string) {
  clearPendingTerminalFocus();
  pendingFocus = { target, terminalIndex, sessionId };
  // A terminal still starting must not reclaim focus after another control takes it.
  if (target !== "composer") document.addEventListener("focusin", clearPendingTerminalFocus, true);
}

/** A selected Session's terminal has yet to take focus. Named requests survive a route transition;
 * another control taking focus cancels them. */
export function hasPendingSessionInputFocus(): boolean {
  return pendingFocus?.target === "agent" && pendingFocus.sessionId !== undefined;
}

export function consumePendingTerminalFocus(
  target: TerminalFocusTarget,
  terminalIndex?: number,
  sessionId?: string,
): boolean {
  if (focusIntentMatches(pendingFocus, target, terminalIndex, sessionId)) {
    clearPendingTerminalFocus();
    return true;
  }
  return false;
}

// Focus the new session's input (composer or xterm) now or when it mounts. Skipped on coarse pointers so a session swap never pops the keyboard.
// The agent request names the session, so the outgoing session's terminal neither takes focus nor spends the latch.
export function requestSessionInputFocus(
  session: { id: string; view?: "structured" | "terminal" } | undefined,
  isCoarse: boolean,
): void {
  if (!session || isCoarse) return;
  const target: TerminalFocusTarget = session.view === "structured" ? "composer" : "agent";
  const sessionId = target === "agent" ? session.id : undefined;
  setPendingTerminalFocus(target, undefined, sessionId);
  dispatchFocusTerminal(target, undefined, sessionId);
}
