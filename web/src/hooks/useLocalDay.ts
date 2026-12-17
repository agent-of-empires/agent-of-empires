import { useSyncExternalStore } from "react";

// One timer for every subscriber: it fires at the next local midnight, and a tab
// coming back from the background re-checks, since timers stall while it's hidden.
const listeners = new Set<() => void>();
let timer: ReturnType<typeof setTimeout> | undefined;

function today(): string {
  const now = new Date();
  return `${now.getFullYear()}-${now.getMonth()}-${now.getDate()}`;
}

function notify() {
  for (const listener of listeners) listener();
}

function schedule() {
  const midnight = new Date();
  midnight.setHours(24, 0, 0, 0);
  timer = setTimeout(() => {
    notify();
    schedule();
  }, midnight.getTime() - Date.now());
}

function onVisible() {
  if (document.visibilityState === "visible") notify();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  if (listeners.size === 1) {
    schedule();
    document.addEventListener("visibilitychange", onVisible);
  }
  return () => {
    listeners.delete(listener);
    if (listeners.size === 0) {
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", onVisible);
    }
  };
}

/** The local calendar day, so a component re-renders when it changes. */
export function useLocalDay(): string {
  return useSyncExternalStore(subscribe, today, today);
}
