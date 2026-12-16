// Folded Settings tab intros, kept in synced web UI state so they follow the user to every Device.

import { safeGetItem, safeRemoveItem, safeSetItem } from "./safeStorage";

/** The Settings tabs that open with an intro. */
export const SETTINGS_INTRO_IDS = ["worktree", "plugins", "structured-view"] as const;
export type SettingsIntroId = (typeof SETTINGS_INTRO_IDS)[number];

export function isSettingsIntroId(tab: string): tab is SettingsIntroId {
  return (SETTINGS_INTRO_IDS as readonly string[]).includes(tab);
}

/** Synced by prefix in `webUiSync`. */
export const SETTINGS_INTRO_KEY_PREFIX = "aoe-settings-intro-";
const FOLDED = "folded";

const introKey = (id: SettingsIntroId) => `${SETTINGS_INTRO_KEY_PREFIX}${id}`;
// A read-only dashboard can't write synced state, and hydration would put the Daemon's value
// back over its choice. It keeps its folds in this unsynced key, which hydration
// never touches and which overrides the synced one.
const deviceKey = (id: SettingsIntroId) => `aoe-local-settings-intro-${id}`;

export function isSettingsIntroFolded(id: SettingsIntroId): boolean {
  return (safeGetItem(deviceKey(id)) ?? safeGetItem(introKey(id))) === FOLDED;
}

// Choices made before the Daemon's about says whether it is read-only, kept until it does.
const unsettled = new Map<SettingsIntroId, string>();
// Once settled, a caller that still passes `undefined` uses it.
let knownReadOnly: boolean | undefined;

/** `readOnly` is undefined until the Daemon's about loads. */
function setIntro(id: SettingsIntroId, value: string, callerReadOnly: boolean | undefined): void {
  const readOnly = callerReadOnly ?? knownReadOnly;
  if (readOnly === true) {
    safeSetItem(deviceKey(id), value);
    return;
  }
  safeSetItem(introKey(id), value);
  // A device key overrides the synced one, so an unknown dashboard can't write it yet: on a
  // writable one it would shadow the Daemon's value.
  if (readOnly === undefined) {
    unsettled.set(id, value);
    return;
  }
  // On a writable dashboard, a choice made while read-only must not outlive one the Daemon stores.
  safeRemoveItem(deviceKey(id));
}

/** Once the Daemon's about loads: a read-only one keeps the earlier choices on the device. */
export function settleSettingsIntrosReadOnly(readOnly: boolean): void {
  knownReadOnly = readOnly;
  for (const [id, value] of unsettled) setIntro(id, value, readOnly);
  unsettled.clear();
}

export function foldSettingsIntro(id: SettingsIntroId, readOnly: boolean | undefined): void {
  setIntro(id, FOLDED, readOnly);
}
