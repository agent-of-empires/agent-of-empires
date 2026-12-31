import type { KeyboardEvent } from "react";

/** Marks a header button or session row as a stop for the sidebar's arrow keys. */
export const NAV_ITEM = "data-sidebar-nav-item";
/** Marks the element that wraps one Group's rows; its header button points at it with `aria-controls`. */
export const ROWS = "data-sidebar-rows";

const SIDEBAR = '[role="navigation"][aria-label="Sessions sidebar"]';
const GROUP_HEADER = '[data-testid="sidebar-group-header"]';
const SESSION_ROW = '[data-testid="sidebar-session-row"]';
const SUNK_SECTION = '[data-testid="sidebar-sunk-section"]';
const HIDDEN_SECTION = '[data-testid="sidebar-hidden-section"]';
/** The sections below the list that can take a row or Group from it. */
export type Section = "hidden" | "sunk" | "trash";
const toggleOf = (section: Section) => `[data-testid="sidebar-${section}-toggle"]`;
const SECTION_TOGGLES = [toggleOf("hidden"), toggleOf("sunk"), toggleOf("trash")].join(", ");

/** A valid HTML id for the element wrapping `key`'s rows; group keys are paths and may hold spaces. */
export function rowsId(key: string): string {
  return `sidebar-rows-${encodeURIComponent(key)}`;
}

function navItems(sidebar: HTMLElement, within: ParentNode = sidebar): HTMLElement[] {
  return Array.from(within.querySelectorAll<HTMLElement>(`[${NAV_ITEM}]:not([aria-disabled="true"])`));
}

function headerOf(row: HTMLElement, sidebar: HTMLElement): HTMLElement | null {
  const rows = row.closest<HTMLElement>(`[${ROWS}]`);
  return rows ? sidebar.querySelector<HTMLElement>(`[aria-controls="${CSS.escape(rows.id)}"]`) : null;
}

/**
 * Up and Down (or k and j) move through visible header buttons and session rows in DOM order, stopping at the ends.
 * On a header, Left collapses, or moves to the parent header once collapsed; Right expands, or moves to the
 * first row once expanded. On a row, Left moves to its header. Modified keys, and keys from inside the item
 * (a rename input), are left alone. Left and Right stay arrow-only.
 */
export function onSidebarArrowKey(e: KeyboardEvent<HTMLElement>): void {
  if (e.altKey || e.ctrlKey || e.metaKey || e.shiftKey || e.target !== e.currentTarget) return;
  const lower = e.key.toLowerCase();
  const key = lower === "j" ? "ArrowDown" : lower === "k" ? "ArrowUp" : e.key;
  if (!["ArrowDown", "ArrowUp", "ArrowLeft", "ArrowRight"].includes(key)) return;
  const item = e.currentTarget;
  const sidebar = item.closest<HTMLElement>(SIDEBAR);
  if (!sidebar) return;
  const expanded = item.getAttribute("aria-expanded");
  const isHeader = expanded !== null;
  let target: HTMLElement | null | undefined = null;

  if (key === "ArrowDown" || key === "ArrowUp") {
    const items = navItems(sidebar);
    const index = items.indexOf(item);
    if (index === -1) return;
    target = items[index + (key === "ArrowDown" ? 1 : -1)] ?? item;
  } else if (key === "ArrowLeft") {
    if (isHeader) {
      if (expanded === "true") item.click();
      else target = headerOf(item, sidebar);
    } else {
      target = headerOf(item, sidebar);
    }
  } else if (isHeader) {
    if (expanded === "false") {
      item.click();
    } else {
      const rows = document.getElementById(item.getAttribute("aria-controls") ?? "");
      target = rows ? navItems(sidebar, rows)[0] : null;
    }
  }
  e.preventDefault();
  target?.focus();
}

/**
 * Once `item`, a Group header button or a session row, leaves the sidebar while it holds focus (as after Archive all
 * or Hide), move focus to the nearest one still there: the next ones first, then the previous ones nearest first. A
 * header looks only at Group headers, a row at its own list first. With none left, focus goes to a Group header or
 * live row that came back (Unhide), or to the toggle of `to`, the section that takes it. Focus that came from a
 * pointer isn't moved.
 */
export function refocusNearbyWhenRemoved(item: HTMLElement, to?: Section, timeoutMs = 10_000): void {
  const sidebar = item.closest<HTMLElement>(SIDEBAR);
  if (!sidebar) return;
  // The arrow keys also stop at section toggles and suggestions, which are neither a Group nor a Session.
  const kinds = item.closest(GROUP_HEADER) ? GROUP_HEADER : `${GROUP_HEADER}, ${SESSION_ROW}`;
  const items = navItems(sidebar).filter((el) => el === item || el.closest(kinds));
  const rows = document.getElementById(item.getAttribute("aria-controls") ?? "");
  const list = item.closest(`[${ROWS}]`);
  // A parent can go with its last subgroup, so every candidate is kept and checked when it's time.
  const near = nearest(items, item).filter((el) => !rows?.contains(el));
  const candidates = rows ? near : [...near.filter((el) => list?.contains(el)), ...near];
  refocusWhenRemoved(item, sidebar, candidates, to, timeoutMs);
}

/** The other `items`: the next ones first, then the previous ones nearest first. */
export function nearest(items: HTMLElement[], item: HTMLElement): HTMLElement[] {
  const at = items.indexOf(item);
  return [...items.slice(at + 1), ...items.slice(0, at).reverse()];
}

/** `refocusNearbyWhenRemoved` with the `candidates` given, for an item that may lie outside `sidebar`. */
export function refocusWhenRemoved(
  item: HTMLElement,
  sidebar: HTMLElement,
  candidates: HTMLElement[],
  to?: Section,
  timeoutMs = 10_000,
): void {
  // The item and the buttons beside it, such as a row's ⋯.
  const box = item.parentElement;
  if (!box) return;
  const firstLive = (selector: string) =>
    navItems(sidebar).find((el) => el.closest(selector) && !el.closest(`${SUNK_SECTION}, ${HIDDEN_SECTION}`));
  // Focus leaving while the item is still mounted (a click elsewhere, even on nothing) means the user moved on.
  // Chrome also fires focusout as a focused node is removed, before it's detached, so the check waits a task: by
  // then a removed item is gone and a deserted one is still there.
  const focusShown = () => box.querySelector(":focus-visible") !== null;
  let held = focusShown();
  const onFocusIn = () => (held = focusShown());
  const onFocusOut = () =>
    setTimeout(() => {
      if (item.isConnected && !box.contains(document.activeElement)) held = false;
    }, 0);
  box.addEventListener("focusin", onFocusIn);
  box.addEventListener("focusout", onFocusOut);
  const stop = () => {
    observer.disconnect();
    clearTimeout(timer);
    box.removeEventListener("focusin", onFocusIn);
    box.removeEventListener("focusout", onFocusOut);
  };
  const observer = new MutationObserver(() => {
    if (item.isConnected) return;
    stop();
    const active = document.activeElement;
    if (!held || (active && active !== document.body)) return;
    const target =
      candidates.find((el) => el.isConnected) ??
      firstLive(GROUP_HEADER) ??
      firstLive(SESSION_ROW) ??
      (to && sidebar.querySelector<HTMLElement>(toggleOf(to))) ??
      sidebar.querySelector<HTMLElement>(SECTION_TOGGLES);
    if (!target) return;
    target.focus();
    // That one can go next: another selected row, or a toggle once a snapshot counts nothing in its section.
    refocusWhenRemoved(target, sidebar, candidates, to);
  });
  observer.observe(document.body, { childList: true, subtree: true });
  // Read only from the observer's callback and `stop`, which can't run before this line.
  const timer = setTimeout(stop, timeoutMs);
}
