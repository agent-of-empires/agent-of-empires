import { useSyncExternalStore } from "react";
import { safeGetItem, safeSetItem } from "./safeStorage";

// Kept per browser: how much a number on the sidebar distracts depends on the screen, so a phone and a desk can differ.
const KEY = "aoe-sidebar-counts";

const listeners = new Set<() => void>();

function subscribe(listener: () => void) {
  listeners.add(listener);
  // Another tab's choice, which its own writes never send back to it.
  window.addEventListener("storage", listener);
  return () => {
    listeners.delete(listener);
    window.removeEventListener("storage", listener);
  };
}

/** A choice storage refused, which stands until the page reloads. */
let unsaved: boolean | null = null;

const shown = () => unsaved ?? safeGetItem(KEY) !== "false";

export function setSidebarCountsShown(value: boolean): void {
  unsaved = safeSetItem(KEY, String(value)) ? null : value;
  for (const listener of listeners) listener();
}

/** Whether the sidebar's toggle and headers show how many Sessions need you. On by default. */
export const useSidebarCountsShown = () => useSyncExternalStore(subscribe, shown);
