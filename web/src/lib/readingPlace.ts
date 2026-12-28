// Holds the reader's place across a width change, where every line above it wraps anew.

import { firstReaching } from "./toolAnchor";

/** The spot at the viewport's top edge, in terms that survive a rewrap and a rebuilt view. */
export interface ReadingPlace {
  message: string;
  /** The tool card at that spot. In a group that is closed again it is gone, and the nearest text stands in for it. */
  tool?: string;
  /** Which text part of the message, and which of its blocks; -1 for the message as a whole. */
  part: number;
  block: number;
  /** How far into it, in pixels and as a share of its height. */
  offset: number;
  ratio: number;
  /** Where the pixels hold, also in a block that grew since; at another width only the share does. */
  width: number;
}

const PART = ".acp-markdown-body";
const CARD = "[data-tool-id]";

/** What is inside a card depends on whether it is open. */
const outsideCards = (root: Element, selector: string) =>
  [...root.querySelectorAll(selector)].filter((el) => !el.parentElement?.closest(CARD));

const partsOf = (message: Element) => outsideCards(message, PART);

/** Top-level text blocks, list items and tool cards of a message or of one part. */
const blocksOf = (root: Element) => outsideCards(root, `${PART} > :not(ul, ol), ${PART} > :is(ul, ol) > li, ${CARD}`);

export function readingPlace(viewport: HTMLElement): ReadingPlace | null {
  const { top } = viewport.getBoundingClientRect();
  const messages = viewport.querySelectorAll<HTMLElement>("[data-message-id]");
  const message = messages[firstReaching(messages, top)];
  if (!message) return null;
  const blocks = blocksOf(message);
  const at = firstReaching(blocks, top);
  const rect = (blocks[at] ?? message).getBoundingClientRect();
  const text = blocks.slice(at).find((el) => !el.matches(CARD));
  const part = text?.closest(PART);
  return {
    message: message.dataset.messageId!,
    tool: blocks[at]?.getAttribute("data-tool-id") ?? undefined,
    part: part ? partsOf(message).indexOf(part) : -1,
    block: part ? blocksOf(part).indexOf(text!) : -1,
    offset: top - rect.top,
    ratio: (top - rect.top) / (rect.height || 1),
    width: viewport.clientWidth,
  };
}

/** Scroll delta that puts `place` back at the top edge, or null when it is not rendered. */
export function readingPlaceDelta(viewport: HTMLElement, place: ReadingPlace): number | null {
  const message = viewport.querySelector(`[data-message-id="${CSS.escape(place.message)}"]`);
  if (!message) return null;
  const { top } = viewport.getBoundingClientRect();
  const topOf = (el: Element) => el.getBoundingClientRect().top - top;
  const blocks = blocksOf(message);
  const card = place.tool && blocks.find((el) => el.getAttribute("data-tool-id") === place.tool);
  const part = partsOf(message)[place.part];
  const text = part && blocksOf(part)[place.block];
  if (place.tool && !card) {
    if (text) return topOf(text);
    const above = blocks.filter((el) => !el.matches(CARD)).at(-1);
    return above ? above.getBoundingClientRect().bottom - top : topOf(message);
  }
  const el = card || text || (place.part < 0 ? message : null);
  if (!el) return null;
  // In a summary that is folded again the block has no place of its own, so the summary stands in for it.
  if (el.closest("details:not([open])")) return topOf(message);
  const into = viewport.clientWidth === place.width ? place.offset : place.ratio * el.getBoundingClientRect().height;
  return topOf(el) + into;
}
