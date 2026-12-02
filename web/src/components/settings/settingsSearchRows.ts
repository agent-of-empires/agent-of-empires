import type { TabId } from "../SettingsView";

/** A hand-written settings row search can reach. Its component renders `label` as the row's heading and marks it
 *  with `data-settings-anchor={id}`, so the heading and the hit cannot drift apart. */
export interface SettingsSearchRow {
  id: string;
  tab: TabId;
  label: string;
  summary: string;
  keywords?: readonly string[];
}

export const CONNECTED_DEVICES_ROW: SettingsSearchRow = {
  id: "connected-devices",
  tab: "devices",
  label: "Connected devices",
  summary: "Browsers and phones signed in to the Web dashboard; sign one out.",
  keywords: ["phone", "sign out", "log out", "browser"],
};

export const PASSKEYS_ROW: SettingsSearchRow = {
  id: "passkeys",
  tab: "devices",
  label: "Passkeys",
  summary: "Sign in with Touch ID, Face ID or a security key.",
  keywords: ["webauthn", "fingerprint", "security key", "login"],
};

export const SPLIT_DIFF_ROW: SettingsSearchRow = {
  id: "diff-split",
  tab: "diff",
  label: "Side-by-side diff",
  summary: "Show changes in two columns instead of one.",
  keywords: ["split", "unified"],
};

export const TREE_DIFF_ROW: SettingsSearchRow = {
  id: "diff-tree",
  tab: "diff",
  label: "Tree file list",
  summary: "Group changed files into folders.",
  keywords: ["flat", "folders"],
};

export const MOBILE_KEYS_ROW: SettingsSearchRow = {
  id: "mobile-keys",
  tab: "terminal",
  label: "Mobile key row",
  summary: "Extra keys above a phone's keyboard in the live terminal.",
  keywords: ["phone", "toolbar", "keyboard", "esc", "ctrl"],
};

export const SETTINGS_SEARCH_ROWS: readonly SettingsSearchRow[] = [
  CONNECTED_DEVICES_ROW,
  PASSKEYS_ROW,
  SPLIT_DIFF_ROW,
  TREE_DIFF_ROW,
  MOBILE_KEYS_ROW,
];

/** Scrolls to and highlights the row marked `data-settings-anchor={id}`, waiting up to `waitMs` for a page that
 *  renders it after its own fetch. Returns a cleanup that stops waiting. */
export function revealSettingsAnchor(id: string, waitMs = 3000): () => void {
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
    clearTimeout(timer);
    reveal(el);
  });
  observer.observe(document.body, { childList: true, subtree: true });
  const timer = setTimeout(() => observer.disconnect(), waitMs);
  return () => {
    observer.disconnect();
    clearTimeout(timer);
    cancelAnimationFrame(raf);
  };
}
