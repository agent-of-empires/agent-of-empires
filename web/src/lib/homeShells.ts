import { safeGetItem, safeSetItem } from "./safeStorage";

// A tab is bound to the pane its start returned: its socket shows that one and closing the tab ends that one, never
// another shell with the same number. The Daemon ignores a pane that is gone. The stored copy only serves a page that
// has not shown the tab since it loaded. It is per browser, like the tabs, and never cleared, since another page may
// have written it.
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

/** The tab is closed, so whatever opens with this number next is another shell. */
export function homeShellClosed(index: number): void {
  panes.delete(index);
  notify();
}

/** The pane the tab is bound to, as JSON, or null for none. */
export function homeShellPane(index: number): string | null {
  const pane = panes.get(index);
  return pane === undefined ? safeGetItem(key(index)) : pane;
}

/** Runs `listener` when a home shell started, was found, or closed. */
export function subscribeHomeShells(listener: () => void): () => void {
  listeners.add(listener);
  return () => void listeners.delete(listener);
}
