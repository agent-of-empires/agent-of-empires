// This device's default surface, which is deliberately not a Daemon setting.
//
// The requested pairing is one device on cards and another on the terminal for the same
// Session, so the default has to stay with the browser rather than follow the user to
// their desk. `auto` keeps the dashboard's own rule and is the default, so an upgrade
// changes nothing for anyone who never touches it.

import { safeGetItem, safeSetItem } from "./safeStorage";
import { defaultSurface, type Surface, type SurfacePreference } from "./sessionSurface";

/** Per-browser view state, so it is not part of the `aoe-web-settings` mirror. */
export const SURFACE_PREFERENCE_KEY = "aoe-web-surface-preference";

const PREFERENCES: readonly SurfacePreference[] = ["auto", "terminal", "structured"];

const listeners = new Set<() => void>();

/** Storage that is denied outright reads as no choice, which is the default. */
export function readSurfacePreference(): SurfacePreference {
  const raw = safeGetItem(SURFACE_PREFERENCE_KEY);
  return PREFERENCES.find((value) => value === raw) ?? "auto";
}

/**
 * The preference that draws `surface`, `auto` included: a choice that matches what the Session
 * already does by default is not worth pinning, so the device follows its runtime again.
 */
export function preferenceFor(surface: Surface, view: "terminal" | "structured"): SurfacePreference {
  return surface === defaultSurface(view) ? "auto" : surface;
}

/** Listen for this browser's surface choice changing, in this tab or another. */
export function subscribeSurfacePreference(listener: () => void): () => void {
  listeners.add(listener);
  const onStorage = (event: StorageEvent) => {
    if (event.key !== null && event.key !== SURFACE_PREFERENCE_KEY) return;
    listener();
  };
  window.addEventListener("storage", onStorage);
  return () => {
    listeners.delete(listener);
    window.removeEventListener("storage", onStorage);
  };
}

/** A denied write leaves the choice standing until the page reloads. */
export function writeSurfacePreference(preference: SurfacePreference): void {
  safeSetItem(SURFACE_PREFERENCE_KEY, preference);
  for (const listener of listeners) listener();
}
