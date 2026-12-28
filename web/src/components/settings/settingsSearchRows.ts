import { passkeysSupported } from "../../lib/passkeySupport";
import type { TabId } from "./settingsRoutes";

/** A hand-written settings row search can reach. Its component renders `label` as the row's heading and marks it
 *  with `data-settings-anchor={id}`, so the heading and the hit cannot drift apart. */
export interface SettingsSearchRow {
  id: string;
  tab: TabId;
  label: string;
  summary: string;
  keywords?: readonly string[];
  /** False when the row's component won't render it here, so search doesn't offer a jump to nothing. */
  available?: () => boolean;
}

export const CONNECTED_DEVICES_ROW: SettingsSearchRow = {
  id: "connected-devices",
  tab: "devices",
  label: "Connected devices",
  summary: "Browsers and phones signed in to the Web dashboard; add one, or sign one out.",
  keywords: ["phone", "add a device", "pair", "qr code", "sign in", "sign out", "log out", "browser"],
};

export const PASSKEYS_ROW: SettingsSearchRow = {
  id: "passkeys",
  tab: "devices",
  label: "Passkeys",
  summary: "Sign in with Touch ID, Face ID or a security key.",
  keywords: ["webauthn", "fingerprint", "security key", "login"],
  // The section hides when this browser can't add one and the account has none. Offering it only where a passkey can
  // be added never points at nothing; a browser that can't add one but has some still shows them, unsearched.
  available: passkeysSupported,
};

export const SPLIT_DIFF_ROW: SettingsSearchRow = {
  id: "diff-split",
  tab: "layout",
  label: "Side-by-side diff",
  summary: "Show changes in two columns instead of one.",
  keywords: ["split", "unified"],
};

export const TREE_DIFF_ROW: SettingsSearchRow = {
  id: "diff-tree",
  tab: "layout",
  label: "Tree file list",
  summary: "Group changed files into folders.",
  keywords: ["flat", "folders"],
};

export const MOBILE_KEYS_ROW: SettingsSearchRow = {
  id: "mobile-keys",
  tab: "web-terminal",
  label: "Mobile key row",
  summary: "Extra keys above a phone's keyboard in the live terminal.",
  keywords: ["phone", "toolbar", "keyboard", "esc", "ctrl"],
};

export const FONT_ROW: SettingsSearchRow = {
  id: "font-family",
  tab: "theme",
  label: "Font",
  summary: "Font for the whole dashboard, terminals included.",
  keywords: ["typeface", "family", "monospace", "nerd font", "terminal"],
};

/** Only with the user's own Speech server. */
export const SUGGEST_WORDS_ROW: SettingsSearchRow = {
  id: "suggest-words",
  tab: "speech",
  label: "Suggest words I fix twice",
  summary: "Fix the same dictated word in two messages, and it waits under Suggested in My words.",
  keywords: ["dictation", "correction", "speech.suggest_words"],
};

export const SETTINGS_SEARCH_ROWS: readonly SettingsSearchRow[] = [
  FONT_ROW,
  CONNECTED_DEVICES_ROW,
  PASSKEYS_ROW,
  SPLIT_DIFF_ROW,
  TREE_DIFF_ROW,
  MOBILE_KEYS_ROW,
  SUGGEST_WORDS_ROW,
];

/** Scrolls to and highlights the row marked `data-settings-anchor={id}`, waiting for it if its page has not rendered
 *  it yet. There is no time limit: the caller's cleanup, run on any later navigation, stops the wait. */
export function revealSettingsAnchor(id: string): () => void {
  const selector = `[data-settings-anchor="${id}"]`;
  let raf = 0;
  const reveal = (el: Element) => {
    const reduce = window.matchMedia?.("(prefers-reduced-motion: reduce)")?.matches ?? false;
    raf = requestAnimationFrame(() => el.scrollIntoView({ block: "center", behavior: reduce ? "auto" : "smooth" }));
    el.classList.add("animate-settings-highlight");
    el.addEventListener("animationend", () => el.classList.remove("animate-settings-highlight"), { once: true });
  };
  const found = document.querySelector(selector);
  if (found) {
    reveal(found);
    return () => cancelAnimationFrame(raf);
  }
  const observer = new MutationObserver(() => {
    const el = document.querySelector(selector);
    if (!el) return;
    observer.disconnect();
    reveal(el);
  });
  observer.observe(document.body, { childList: true, subtree: true });
  return () => {
    observer.disconnect();
    cancelAnimationFrame(raf);
  };
}
