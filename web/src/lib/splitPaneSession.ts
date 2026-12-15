import { useSyncExternalStore } from "react";

// The session a plugin page's split pane shows: the dashboard treats it, not the pending `?session=`, as open.
let shown: string | null = null;
const listeners = new Set<() => void>();

/** Set by the pane only, as it shows or stops showing a session. */
export function setSplitPaneSession(id: string | null): void {
  if (shown === id) return;
  shown = id;
  for (const listener of listeners) listener();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function useSplitPaneSession(): string | null {
  return useSyncExternalStore(
    subscribe,
    () => shown,
    () => null,
  );
}
