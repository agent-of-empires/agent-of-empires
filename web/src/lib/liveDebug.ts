import { useSyncExternalStore } from "react";
import { safeGetItem, safeRemoveItem, safeSetItem } from "./safeStorage";

// The live terminal's debug overlay. Kept per device, since it diagnoses this device's viewport and keyboard; an
// installed app has no URL bar for `?livedebug=1`, so Settings > Logging switches it on here.
const KEY = "aoe-live-debug";
const FROM_URL = typeof location !== "undefined" && new URLSearchParams(location.search).has("livedebug");

let stored = safeGetItem(KEY) === "true";
const listeners = new Set<() => void>();

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function setLiveDebugStored(on: boolean): void {
  stored = on;
  if (on) safeSetItem(KEY, "true");
  else safeRemoveItem(KEY);
  for (const listener of listeners) listener();
}

/** The Settings switch: this device's saved choice, which `?livedebug=1` does not change. */
export function useLiveDebugStored(): boolean {
  return useSyncExternalStore(
    subscribe,
    () => stored,
    () => false,
  );
}

/** Whether the overlay shows: the saved choice or `?livedebug=1`. */
export function useLiveDebug(): boolean {
  return useLiveDebugStored() || FROM_URL;
}
