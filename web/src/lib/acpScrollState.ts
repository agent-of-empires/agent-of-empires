// Per-session scroll intent persisted so a PWA reopen restores the reader's position.

import type { ReadingPlace } from "./readingPlace";
import { safeGetItem, safeSetItem } from "./safeStorage";

export const SCROLL_KEY_PREFIX = "aoe:acp-scroll:v1:";

export interface AcpScrollState {
  stuck: boolean;
  top: number;
  /** Where `top` was in the text, for a view that comes back at another width. */
  place?: ReadingPlace | null;
}

export function restoredScrollTop(
  saved: AcpScrollState | null,
  stillPinned: boolean,
  scrollHeight: number,
  clientHeight: number,
): number | null {
  if (!saved || saved.stuck) return stillPinned ? scrollHeight : null;
  return Math.max(0, Math.min(saved.top, scrollHeight - clientHeight));
}

export function saveScrollState(sessionId: string, state: AcpScrollState): void {
  if (!sessionId) return;
  // `savedAt` keeps an older dashboard's sweep, open in another tab, from taking this Session for gone.
  safeSetItem(SCROLL_KEY_PREFIX + sessionId, JSON.stringify({ ...state, savedAt: Date.now() }));
}

/** Saves only over what opening the conversation stored. A sign-out or a deletion clears that while the view is still
 *  open, and its last save must not bring it back. */
export function updateScrollState(sessionId: string, state: AcpScrollState): void {
  if (safeGetItem(SCROLL_KEY_PREFIX + sessionId) !== null) saveScrollState(sessionId, state);
}

export function loadScrollState(sessionId: string): AcpScrollState | null {
  if (!sessionId) return null;
  const raw = safeGetItem(SCROLL_KEY_PREFIX + sessionId);
  if (!raw) return null;
  try {
    const parsed = JSON.parse(raw) as Partial<AcpScrollState>;
    if (typeof parsed.stuck !== "boolean" || typeof parsed.top !== "number") return null;
    // Reject NaN, Infinity, and negatives from shared, cross-version storage.
    if (!Number.isFinite(parsed.top) || parsed.top < 0) return null;
    const { message, tool, part, block, offset, ratio, width } = parsed.place ?? {};
    const place =
      typeof message === "string" &&
      (tool === undefined || typeof tool === "string") &&
      [part, block, offset, ratio, width].every(Number.isFinite)
        ? parsed.place
        : undefined;
    return { stuck: parsed.stuck, top: parsed.top, ...(place && { place }) };
  } catch {
    return null;
  }
}
