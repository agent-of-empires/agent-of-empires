// An installed iOS app's viewport units can miss its window, so on iOS standalone this marks <html data-ios-standalone>
// and index.css sizes the app from its window there. Every other platform keeps `100dvh`.

import { isIOS, isStandalone } from "./platform";

const NON_TEXT_INPUTS = ["button", "checkbox", "color", "file", "hidden", "image", "radio", "range", "reset", "submit"];

export function raisesKeyboard(el: Element | null): boolean {
  if (el instanceof HTMLTextAreaElement || el instanceof HTMLSelectElement) return true;
  if (el instanceof HTMLInputElement) return !NON_TEXT_INPUTS.includes(el.type);
  return el instanceof HTMLElement && el.isContentEditable === true;
}

/** A soft keyboard is only up for a focused editable; an iframe's focus is inside it, so it may be one. */
export function mayHaveSoftKeyboard(el: Element | null): boolean {
  return el instanceof HTMLIFrameElement || raisesKeyboard(el);
}

export function markIosStandalone(doc: Document = document, iosStandalone = isIOS() && isStandalone()): () => void {
  if (!iosStandalone) return () => {};
  doc.documentElement.setAttribute("data-ios-standalone", "");
  return () => doc.documentElement.removeAttribute("data-ios-standalone");
}
