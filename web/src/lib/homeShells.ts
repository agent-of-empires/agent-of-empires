import { safeGetItem, safeRemoveItem, safeSetItem } from "./safeStorage";

// The pane each home shell had when this browser last started or found it. Closing its tab ends that pane only, never
// a later shell with the same number. Per browser, like the tabs, and it has to outlive a reload with them.
const key = (index: number) => `aoe-home-shell:${index}`;

const listeners = new Set<() => void>();

/** `pane` is the Daemon's `input_pane`; without one the shell ended at once. */
export function rememberHomeShell(index: number, pane: unknown): void {
  if (pane) safeSetItem(key(index), JSON.stringify(pane));
  else safeRemoveItem(key(index));
  for (const listener of listeners) listener();
}

export function forgetHomeShell(index: number): void {
  rememberHomeShell(index, null);
}

/** The pane as JSON, or null when the shell ended or this browser never saw it. */
export function homeShellPane(index: number): string | null {
  return safeGetItem(key(index));
}

/** Runs `listener` when a home shell started, was found, or ended. */
export function subscribeHomeShells(listener: () => void): () => void {
  listeners.add(listener);
  return () => void listeners.delete(listener);
}
