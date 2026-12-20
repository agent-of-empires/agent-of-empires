// An installed iOS app's viewport units can miss its window, so on iOS standalone this marks <html data-ios-standalone>
// and index.css sizes the app from its window there. Every other platform keeps `100dvh`.

import { isIOS, isStandalone } from "./platform";

const NON_TEXT_INPUTS = ["button", "checkbox", "color", "file", "hidden", "image", "radio", "range", "reset", "submit"];

export function raisesKeyboard(el: Element | null): boolean {
  if (el instanceof HTMLTextAreaElement || el instanceof HTMLSelectElement) return true;
  if (el instanceof HTMLInputElement) return !NON_TEXT_INPUTS.includes(el.type);
  return el instanceof HTMLElement && el.isContentEditable === true;
}

/** Whether focus can return to `el`. On a touch screen a text field would bring the keyboard up, so it stays out. */
export function canTakeFocusBack(el: Element | null): el is HTMLElement {
  return (
    el instanceof HTMLElement &&
    el.isConnected &&
    !el.closest("[inert]") &&
    !(el as HTMLButtonElement).disabled &&
    !(window.matchMedia?.("(pointer: coarse)").matches && raisesKeyboard(el))
  );
}

/** The same typing test `useKeyboardShortcuts` uses for bare keys. */
export function isShortcutInput(target: EventTarget | null): boolean {
  return (
    target instanceof HTMLElement &&
    (target.tagName === "INPUT" ||
      target.tagName === "TEXTAREA" ||
      target.tagName === "SELECT" ||
      target.isContentEditable ||
      !!target.closest("[data-no-bare-shortcuts]"))
  );
}

// null until a plugin page reports; false only after it says its focus is not a text field.
let pluginPageKeyboard: boolean | null = null;

export function setPluginPageTextFocused(keyboard: boolean | null) {
  pluginPageKeyboard = keyboard;
}

/** A soft keyboard is up for a focused editable. A plugin page reports its own; any other iframe may have one. */
export function mayHaveSoftKeyboard(el: Element | null): boolean {
  if (el instanceof HTMLIFrameElement) {
    return !(el.hasAttribute("data-aoe-plugin-page") && pluginPageKeyboard === false);
  }
  return raisesKeyboard(el);
}

export function markIosStandalone(doc: Document = document, iosStandalone = isIOS() && isStandalone()): () => void {
  if (!iosStandalone) return () => {};
  doc.documentElement.setAttribute("data-ios-standalone", "");
  return () => doc.documentElement.removeAttribute("data-ios-standalone");
}
