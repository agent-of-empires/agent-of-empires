import { safeGetItem, safeSetItem } from "./safeStorage";

// Closing a tab ends the pane this page got for it, never another one with the same number. `panes` is that pane, or
// null once it ended. The stored copy only serves a page that has not shown the tab since it loaded. It is per browser,
// like the tabs. It is never cleared: another page may have written it, and the Daemon ignores a pane that is gone.
const panes = new Map<number, string | null>();
const key = (index: number) => `aoe-home-shell:${index}`;

const listeners = new Set<() => void>();

function notify(): void {
  for (const listener of listeners) listener();
}

/** `pane` is the Daemon's `input_pane`; without one the shell ended at once. */
export function rememberHomeShell(index: number, pane: unknown): void {
  const json = pane ? JSON.stringify(pane) : null;
  panes.set(index, json);
  if (json) safeSetItem(key(index), json);
  notify();
}

/** This page saw its shell end. */
export function homeShellEnded(index: number): void {
  panes.set(index, null);
  notify();
}

/** The tab is closed, so whatever opens with this number next is another shell. */
export function homeShellClosed(index: number): void {
  panes.delete(index);
  notify();
}

/** The pane that closing the tab ends, as JSON, or null for none. */
export function homeShellPane(index: number): string | null {
  const pane = panes.get(index);
  return pane === undefined ? safeGetItem(key(index)) : pane;
}

/** Runs `listener` when a home shell started, was found, or ended. */
export function subscribeHomeShells(listener: () => void): () => void {
  listeners.add(listener);
  return () => void listeners.delete(listener);
}
