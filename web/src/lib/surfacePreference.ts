// This device's default surface, which is deliberately not a Daemon setting.
//
// The requested pairing is one device on cards and another on the terminal for the same
// Session, so the default has to stay with the browser rather than follow the user to
// their desk. `auto` keeps the dashboard's own rule and is the default, so an upgrade
// changes nothing for anyone who never touches it.

import type { SurfacePreference } from "./sessionSurface";

/** Per-browser view state, so it is not part of the `aoe-web-settings` mirror. */
export const SURFACE_PREFERENCE_KEY = "aoe-web-surface-preference";

const PREFERENCES: readonly SurfacePreference[] = ["auto", "terminal", "structured"];

export function readSurfacePreference(): SurfacePreference {
  try {
    const raw = localStorage.getItem(SURFACE_PREFERENCE_KEY);
    return PREFERENCES.find((value) => value === raw) ?? "auto";
  } catch {
    // Storage can be denied outright (private modes, disabled cookies), and a lost
    // preference is not worth failing the dashboard over.
    return "auto";
  }
}

export function writeSurfacePreference(preference: SurfacePreference): void {
  try {
    localStorage.setItem(SURFACE_PREFERENCE_KEY, preference);
  } catch {
    // Same as a read failure: the choice applies until the page reloads.
  }
}
