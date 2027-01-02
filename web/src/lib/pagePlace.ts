import { useSyncExternalStore } from "react";

// Where the open plugin page is: what it names as selected, else the link it was opened on.
let place: string | null = null;
const listeners = new Set<() => void>();

/** Set by the page's view only. */
export function setPagePlace(next: string | null): void {
  if (place === next) return;
  place = next;
  for (const listener of listeners) listener();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function usePagePlace(): string | null {
  return useSyncExternalStore(
    subscribe,
    () => place,
    () => null,
  );
}
