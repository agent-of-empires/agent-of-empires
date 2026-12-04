import { useCallback, useSyncExternalStore } from "react";

import { DEFAULT_HISTORY_WINDOW } from "../lib/acpHistoryWindow";
import { DEFAULT_CONVERSATION_FONT_SIZE, normalizeConversationFontSize } from "../lib/conversationFontSize";
import {
  DEFAULT_PERSISTENT_STRUCTURED_VIEWS,
  normalizePersistentStructuredViewLimit,
} from "../lib/persistentStructuredViews";
import { DEFAULT_PERSISTENT_TERMINALS, normalizePersistentTerminalLimit } from "../lib/persistentTerminals";
import { safeGetItem, safeSetItem } from "../lib/safeStorage";
import { normalizeStructuredHistoryWindow } from "../lib/structuredHistoryWindow";
import { DEFAULT_TERMINAL_FONT, normalizeTerminalFontFamily } from "../lib/terminalFonts";
import {
  DEFAULT_TOOLBAR_KEYS,
  normalizeToolbarKeys,
  TOOLBAR_KEYS_REVISION,
  upgradeToolbarKeys,
  type ToolbarKeyId,
} from "../lib/terminalToolbarKeys";

const STORAGE_KEY = "aoe-web-settings";

export interface WebSettings {
  mobileFontSize: number;
  desktopFontSize: number;
  structuredMobileFontSize: number;
  structuredDesktopFontSize: number;
  /** Rows a structured view shows when a session opens. */
  structuredHistoryWindow: number;
  /** A listed font name, or "" for the bundled default. */
  terminalFontFamily: string;
  autoOpenKeyboard: boolean;
  persistentTerminals: boolean;
  maxPersistentTerminals: number;
  persistentStructuredViews: boolean;
  maxPersistentStructuredViews: number;
  diffViewMode: "flat" | "tree";
  diffViewLayout: "unified" | "split";
  markdownPreview: "rendered" | "raw";
  fileEditing: boolean;
  collapsedDiffDirs: string[];
  sidebarCompact: boolean;
  /** Ordered key row above the soft keyboard in the live terminal. */
  mobileToolbarKeys: ToolbarKeyId[];
  /** The default-row revision `mobileToolbarKeys` was stored under. */
  mobileToolbarKeysRevision: number;
  /** "keyboard" hides the key row while the soft keyboard is closed. */
  mobileKeyBar: "always" | "keyboard";
  showArrowJoystick: boolean;
  /** Scroll control beside a full-screen mouse app, which has no scrollbar of its own. */
  showForwardScrollbar: boolean;
}

function getDefaults(): WebSettings {
  return {
    mobileFontSize: 8,
    desktopFontSize: 14,
    structuredMobileFontSize: DEFAULT_CONVERSATION_FONT_SIZE,
    structuredDesktopFontSize: DEFAULT_CONVERSATION_FONT_SIZE,
    structuredHistoryWindow: DEFAULT_HISTORY_WINDOW,
    terminalFontFamily: DEFAULT_TERMINAL_FONT,
    autoOpenKeyboard: true,
    persistentTerminals: false,
    maxPersistentTerminals: DEFAULT_PERSISTENT_TERMINALS,
    persistentStructuredViews: false,
    maxPersistentStructuredViews: DEFAULT_PERSISTENT_STRUCTURED_VIEWS,
    diffViewMode: window.innerWidth < 768 ? "flat" : "tree",
    diffViewLayout: "unified",
    markdownPreview: "rendered",
    fileEditing: false,
    collapsedDiffDirs: [],
    sidebarCompact: false,
    mobileToolbarKeys: [...DEFAULT_TOOLBAR_KEYS],
    mobileToolbarKeysRevision: TOOLBAR_KEYS_REVISION,
    mobileKeyBar: "always",
    showArrowJoystick: true,
    showForwardScrollbar: false,
  };
}

function normalizeBool(value: unknown, fallback: boolean): boolean {
  return typeof value === "boolean" ? value : fallback;
}

function normalizeSnapshot(settings: WebSettings): WebSettings {
  const defaults = getDefaults();
  return {
    ...settings,
    persistentTerminals: normalizeBool(settings.persistentTerminals, defaults.persistentTerminals),
    maxPersistentTerminals: normalizePersistentTerminalLimit(settings.maxPersistentTerminals),
    persistentStructuredViews: normalizeBool(settings.persistentStructuredViews, defaults.persistentStructuredViews),
    maxPersistentStructuredViews: normalizePersistentStructuredViewLimit(settings.maxPersistentStructuredViews),
    structuredMobileFontSize: normalizeConversationFontSize(settings.structuredMobileFontSize),
    structuredDesktopFontSize: normalizeConversationFontSize(settings.structuredDesktopFontSize),
    structuredHistoryWindow: normalizeStructuredHistoryWindow(settings.structuredHistoryWindow),
    terminalFontFamily: normalizeTerminalFontFamily(settings.terminalFontFamily),
    fileEditing: normalizeBool(settings.fileEditing, defaults.fileEditing),
    sidebarCompact: normalizeBool(settings.sidebarCompact, defaults.sidebarCompact),
    mobileToolbarKeys: normalizeToolbarKeys(
      upgradeToolbarKeys(settings.mobileToolbarKeys, settings.mobileToolbarKeysRevision),
    ),
    mobileToolbarKeysRevision: TOOLBAR_KEYS_REVISION,
    mobileKeyBar: settings.mobileKeyBar === "keyboard" ? "keyboard" : defaults.mobileKeyBar,
    showArrowJoystick: normalizeBool(settings.showArrowJoystick, defaults.showArrowJoystick),
    showForwardScrollbar: normalizeBool(settings.showForwardScrollbar, defaults.showForwardScrollbar),
    markdownPreview:
      settings.markdownPreview === "rendered" || settings.markdownPreview === "raw"
        ? settings.markdownPreview
        : defaults.markdownPreview,
  };
}

function getSnapshot(): WebSettings {
  const raw = safeGetItem(STORAGE_KEY);
  if (raw) {
    try {
      // A stored row without a revision predates revisions.
      return normalizeSnapshot({ ...getDefaults(), mobileToolbarKeysRevision: 0, ...JSON.parse(raw) });
    } catch {
      // Malformed JSON; use defaults.
    }
  }
  return getDefaults();
}

export { getSnapshot as getWebSettingsSnapshot };

const listeners = new Set<() => void>();

function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => void listeners.delete(listener);
}

let cachedRaw: string | null = null;
let cachedSettings: WebSettings = getDefaults();

function getStableSnapshot(): WebSettings {
  const raw = safeGetItem(STORAGE_KEY);
  if (raw !== cachedRaw) {
    cachedRaw = raw;
    cachedSettings = getSnapshot();
  }
  return cachedSettings;
}

export function useWebSettings() {
  const settings = useSyncExternalStore(subscribe, getStableSnapshot);

  const update = useCallback((patch: Partial<WebSettings>) => {
    const current = getSnapshot();
    const next = { ...current, ...patch };
    if (!safeSetItem(STORAGE_KEY, JSON.stringify(next))) {
      console.warn("aoe-web-settings: failed to persist (storage full or disabled)");
    }
    cachedRaw = null;
    for (const l of listeners) l();
  }, []);

  return { settings, update };
}
