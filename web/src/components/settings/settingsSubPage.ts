/**
 * A Settings page that opens a page of its own on a phone (a Profile from the Profiles list) pushes a history entry
 * carrying this, so the header titles that page and its back button, like the browser's, pops to the page below.
 */
export interface SettingsSubPage {
  /** The header's title while the sub-page is open. */
  label: string;
  /** The page the back button returns to, for its accessible name. */
  back: string;
  /** The Profile the Profiles page shows. */
  profile?: string;
}

/** The Settings header's title, which a sub-page focuses on entry so its name is announced. */
export const SETTINGS_TITLE_ID = "settings-title";

/** A phone's right swipe in Settings, which the header answers as its back button does. */
export const SETTINGS_BACK_EVENT = "aoe:settings-back";

export function settingsSubPageOf(state: unknown): SettingsSubPage | null {
  const sub = (state as { settingsSubPage?: unknown } | null)?.settingsSubPage;
  if (!sub || typeof sub !== "object") return null;
  const { label, back, profile } = sub as Record<string, unknown>;
  if (typeof label !== "string" || typeof back !== "string") return null;
  return { label, back, profile: typeof profile === "string" ? profile : undefined };
}
