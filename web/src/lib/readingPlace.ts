// Holds the reader's place across a width change, where every line above it wraps anew.

import { firstReaching } from "./toolAnchor";

/** The spot at the viewport's top edge, in terms that survive a rewrap and a rebuilt view. */
export interface ReadingPlace {
  message: string;
  /** Which of the message's blocks, or -1 for the message as a whole. */
  block: number;
  /** How far into it, as a share of its height. */
  ratio: number;
}

/** Top-level text blocks and tool cards; what is inside a card depends on whether it is open. */
function blocksOf(message: Element): Element[] {
  return [...message.querySelectorAll(".acp-markdown-body > *, [data-tool-id]")].filter(
    (el) => !el.parentElement?.closest("[data-tool-id]"),
  );
}

export function readingPlace(viewport: HTMLElement): ReadingPlace | null {
  const { top } = viewport.getBoundingClientRect();
  const messages = viewport.querySelectorAll<HTMLElement>("[data-message-id]");
  const message = messages[firstReaching(messages, top)];
  if (!message) return null;
  const blocks = blocksOf(message);
  const at = firstReaching(blocks, top);
  const rect = (blocks[at] ?? message).getBoundingClientRect();
  return {
    message: message.dataset.messageId!,
    block: at < blocks.length ? at : -1,
    ratio: (top - rect.top) / (rect.height || 1),
  };
}

/** Scroll delta that puts `place` back at the top edge, or null when it is not rendered. */
export function readingPlaceDelta(viewport: HTMLElement, place: ReadingPlace): number | null {
  const message = viewport.querySelector(`[data-message-id="${CSS.escape(place.message)}"]`);
  const el = message && (place.block < 0 ? message : blocksOf(message)[place.block]);
  if (!el) return null;
  const rect = el.getBoundingClientRect();
  return rect.top + place.ratio * rect.height - viewport.getBoundingClientRect().top;
}
