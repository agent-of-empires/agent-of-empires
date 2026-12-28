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
let preservingFallback: { intent: FocusTerminalDetail; element: HTMLElement } | null = null;
let fallbackInteraction: ((event: Event) => void) | null = null;
const fallbackEvents = ["pointerdown", "keydown", "click"] as const;

function clearFallbackInteraction() {
  if (!fallbackInteraction) return;
  for (const type of fallbackEvents) document.removeEventListener(type, fallbackInteraction, true);
  fallbackInteraction = null;
}

function clearPendingTerminalFocus(event?: FocusEvent) {
  // Ignore exactly the focusin from our synchronous fallback, not a redirected focus or a newer request.
  if (event && preservingFallback?.intent === pendingFocus && event.target === preservingFallback.element) return;
  if (pendingFocus && pendingFocus.target !== "composer") {
    document.removeEventListener("focusin", clearPendingTerminalFocus, true);
  }
  clearFallbackInteraction();
  pendingFocus = null;
}

export function setPendingTerminalFocus(target: TerminalFocusTarget, terminalIndex?: number, sessionId?: string) {
  clearPendingTerminalFocus();
  pendingFocus = { target, terminalIndex, sessionId };
  // A terminal still starting must not reclaim focus after another control takes it.
  if (target !== "composer") document.addEventListener("focusin", clearPendingTerminalFocus, true);
}

/** Keep a visible sidebar fallback while the selected Session's terminal starts, without cancelling its
 * named handoff. A later real interaction or focus change still cancels it. */
export function focusSidebarFallback(element: HTMLElement): void {
  const intent = pendingFocus;
  if (intent?.target !== "agent" || intent.sessionId === undefined) {
    element.focus({ preventScroll: true });
    return;
  }
  const previous = preservingFallback;
  preservingFallback = { intent, element };
  try {
    element.focus({ preventScroll: true });
  } finally {
    preservingFallback = previous;
  }
  // Arm after the selection gesture, including its click, so only a new interaction cancels the handoff.
  queueMicrotask(() => {
    if (pendingFocus !== intent || document.activeElement !== element) return;
    clearFallbackInteraction();
    fallbackInteraction = (event) => {
      if (event.isTrusted && pendingFocus === intent) clearPendingTerminalFocus();
    };
    for (const type of fallbackEvents) document.addEventListener(type, fallbackInteraction, true);
  });
}

/** A failed Session start must settle its own pending input request, not another Session's. */
export function cancelPendingSessionInputFocus(sessionId: string): void {
  if (pendingFocus?.target === "agent" && pendingFocus.sessionId === sessionId) clearPendingTerminalFocus();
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
