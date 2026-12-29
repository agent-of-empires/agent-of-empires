import { useEffect, useEffectEvent, useState } from "react";
import { flushSync } from "react-dom";

const FOCUSABLE =
  'a[href], button:not([disabled]), input:not([disabled]):not([type="hidden"]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';

/** A radio group is one stop: its checked radio, or its first enabled one while none is checked. */
function radioStop(radio: HTMLInputElement, root: HTMLElement): boolean {
  if (radio.checked || !radio.name) return true;
  const group = Array.from(root.querySelectorAll<HTMLInputElement>('input[type="radio"]')).filter(
    (other) => other.name === radio.name && !other.disabled,
  );
  return group[0] === radio && !group.some((other) => other.checked);
}

/** The Tab stops inside `root` in order. */
export function tabStops(root: HTMLElement): HTMLElement[] {
  return Array.from(root.querySelectorAll<HTMLElement>(FOCUSABLE)).filter(
    (el) =>
      el.tabIndex >= 0 &&
      !el.closest("[hidden], [inert]") &&
      (el.checkVisibility?.({ visibilityProperty: true }) ?? true) &&
      !(el instanceof HTMLInputElement && el.type === "radio" && !radioStop(el, root)),
  );
}

/** The modals on screen, in document order. A folded sheet stays mounted, hidden and inert, so it is left out. */
export function shownModals(selector = '[aria-modal="true"]'): Element[] {
  return Array.from(document.querySelectorAll(selector)).filter((modal) => !modal.closest("[hidden], [inert]"));
}

/** Asks a modal to finish what Escape would throw away, and to close. */
export const LEAVE_EVENT = "aoe-leave";

/** Closes the menus and modals from the top down, as Escape does, except one that `stays`. False once one refuses. */
export function closeModals(stays?: string): boolean {
  const top = () => shownModals('[aria-modal="true"], [role="menu"]').findLast((el) => !stays || !el.closest(stays));
  flushSync(() => window.dispatchEvent(new Event(LEAVE_EVENT)));
  // Some take more than one: a zoomed picture closes first, for example.
  for (let presses = 0; presses < 10; presses++) {
    const modal = top();
    if (!modal) return true;
    const before = modal.outerHTML;
    const escape = new KeyboardEvent("keydown", { key: "Escape", code: "Escape", bubbles: true, cancelable: true });
    flushSync(() => modal.dispatchEvent(escape));
    if (top() === modal && modal.outerHTML === before) return false;
  }
  return !top();
}

/** Wraps a Tab at either end of `root`, and brings a Tab from outside it back in. */
function trapTab(e: KeyboardEvent, root: HTMLElement | null) {
  if (!root || root.closest("[inert]")) return;
  const holder = document.activeElement;
  // Another modal holding focus, such as a confirm over this one or the palette, owns the key.
  const overlay = holder?.closest('[aria-modal="true"]');
  if (overlay && overlay !== root && !overlay.contains(root)) return;
  // Focus outside every modal belongs to the top one, the last opened that is shown.
  const top = shownModals().at(-1);
  if (!root.contains(holder) && top && !top.contains(root) && !root.contains(top)) return;
  const stops = tabStops(root);
  const first = stops.at(0);
  const last = stops.at(-1);
  const wrapTo = !root.contains(holder)
    ? e.shiftKey
      ? last
      : first
    : e.shiftKey && (holder === first || holder === root)
      ? last
      : !e.shiftKey && holder === last
        ? first
        : undefined;
  if (wrapTo || stops.length === 0) {
    e.preventDefault();
    e.stopPropagation();
    wrapTo?.focus();
  }
}

/**
 * Keeps Tab and Shift+Tab inside a modal while `active`. With `restoreFocus`, closing
 * hands focus back to the element that held it at mount (or `opener`), unless something else has
 * taken it since. Escape and initial focus stay with the caller.
 */
export function useFocusTrap(
  root: () => HTMLElement | null,
  {
    active = true,
    restoreFocus = false,
    opener: given,
  }: { active?: boolean; restoreFocus?: boolean; opener?: HTMLElement | null } = {},
) {
  const [captured] = useState(() => document.activeElement as HTMLElement | null);
  // A caller that mounts behind a lazy boundary passes the opener it captured above it.
  const opener = given === undefined ? captured : given;
  const currentRoot = useEffectEvent(root);
  useEffect(() => {
    if (!active) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Tab") trapTab(e, currentRoot());
    };
    // Capture phase, so a terminal or editor behind the modal never sees the key.
    document.addEventListener("keydown", onKey, true);
    return () => {
      document.removeEventListener("keydown", onKey, true);
      const lost = !document.activeElement || document.activeElement === document.body;
      if (restoreFocus && lost && opener?.isConnected) opener.focus();
    };
  }, [active, restoreFocus, opener]);
}
