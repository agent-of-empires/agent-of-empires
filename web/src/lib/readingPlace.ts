// Holds the reader's place across a width change, where every line above it wraps anew.

import { firstReaching } from "./toolAnchor";

/** The spot at the viewport's top edge, in terms that survive a rewrap and a rebuilt view. */
export interface ReadingPlace {
  message: string;
  /** Which of the message's blocks, or -1 for the message as a whole. */
  block: number;
  /** How far into it, in pixels and as a share of its height. */
  offset: number;
  ratio: number;
  /** Where the pixels hold, also in a block that grew since; at another width only the share does. */
  width: number;
}

const TEXT = ".acp-markdown-body > ";

/** Top-level text blocks, list items and tool cards; what is inside a card depends on whether it is open. */
function blocksOf(message: Element): Element[] {
  return [...message.querySelectorAll(`${TEXT}:not(ul, ol), ${TEXT}:is(ul, ol) > li, [data-tool-id]`)].filter(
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
    offset: top - rect.top,
    ratio: (top - rect.top) / (rect.height || 1),
    width: viewport.clientWidth,
  };
}

/** Scroll delta that puts `place` back at the top edge, or null when it is not rendered. */
export function readingPlaceDelta(viewport: HTMLElement, place: ReadingPlace): number | null {
  const message = viewport.querySelector(`[data-message-id="${CSS.escape(place.message)}"]`);
  const el = message && (place.block < 0 ? message : blocksOf(message)[place.block]);
  if (!el) return null;
  const { top } = viewport.getBoundingClientRect();
  // In a summary that is folded again the block has no place of its own, so the summary stands in for it.
  if (el.closest("details:not([open])")) return message.getBoundingClientRect().top - top;
  const rect = el.getBoundingClientRect();
  const into = viewport.clientWidth === place.width ? place.offset : place.ratio * rect.height;
  return rect.top + into - top;
}
