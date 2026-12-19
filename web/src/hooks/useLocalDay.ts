import { useSyncExternalStore } from "react";

/** The viewer's local calendar day and time zone. */
export interface LocalDay {
  day: string;
  zone: string;
}

// One timer for every subscriber: it fires at the next local midnight, and a tab
// coming back from the background re-checks, since timers stall while it's hidden
// and the zone may have changed meanwhile.
const listeners = new Set<() => void>();
let timer: ReturnType<typeof setTimeout> | undefined;
let current: LocalDay = read();

function read(): LocalDay {
  const now = new Date();
  return {
    day: `${now.getFullYear()}-${now.getMonth()}-${now.getDate()}`,
    zone: Intl.DateTimeFormat().resolvedOptions().timeZone,
  };
}

// Resolving the zone builds a formatter, so it happens here rather than on every render.
function refresh() {
  const next = read();
  if (next.day !== current.day || next.zone !== current.zone) current = next;
}

function notify() {
  refresh();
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
  if (document.visibilityState !== "visible") return;
  // A zone change while hidden moves the next local midnight too.
  clearTimeout(timer);
  schedule();
  notify();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  if (listeners.size === 1) {
    refresh();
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

const snapshot = () => current;

/** The local day and zone, so a component re-renders when either changes. */
export function useLocalDay(): LocalDay {
  return useSyncExternalStore(subscribe, snapshot, snapshot);
}
