export type ToolbarKeyId =
  | "esc"
  | "tab"
  | "shift-tab"
  | "ctrl"
  | "backspace"
  | "up"
  | "down"
  | "left"
  | "right"
  | "enter"
  | "ctrl-c"
  | "ctrl-o"
  | "page-up"
  | "page-down"
  | "home"
  | "end"
  | "paste"
  | "compose";

export interface ToolbarKeySpec {
  id: ToolbarKeyId;
  label: string;
  /** Accessible name. */
  name: string;
  /** Bytes for a plain key; Ctrl, Paste, and Compose act instead of sending. */
  data?: string;
  repeat?: boolean;
}

// Shift+Tab cycles Claude Code's mode and Ctrl+O expands its transcript.
export const TOOLBAR_KEY_CATALOG: readonly ToolbarKeySpec[] = [
  { id: "esc", label: "Esc", name: "Escape", data: "\x1b" },
  { id: "tab", label: "Tab", name: "Tab", data: "\t" },
  { id: "shift-tab", label: "⇧Tab", name: "Shift+Tab", data: "\x1b[Z" },
  { id: "ctrl", label: "Ctrl", name: "Ctrl" },
  { id: "backspace", label: "⌫", name: "Backspace", data: "\x7f", repeat: true },
  // Arrows also live in the joystick; these keep them reachable with it hidden.
  { id: "up", label: "↑", name: "Arrow up", data: "\x1b[A", repeat: true },
  { id: "down", label: "↓", name: "Arrow down", data: "\x1b[B", repeat: true },
  { id: "left", label: "←", name: "Arrow left", data: "\x1b[D", repeat: true },
  { id: "right", label: "→", name: "Arrow right", data: "\x1b[C", repeat: true },
  { id: "enter", label: "⏎", name: "Enter", data: "\r" },
  { id: "ctrl-c", label: "^C", name: "Ctrl+C interrupt", data: "\x03" },
  { id: "ctrl-o", label: "^O", name: "Ctrl+O", data: "\x0f" },
  { id: "page-up", label: "PgUp", name: "Page up", data: "\x1b[5~", repeat: true },
  { id: "page-down", label: "PgDn", name: "Page down", data: "\x1b[6~", repeat: true },
  { id: "home", label: "Home", name: "Home", data: "\x1b[H" },
  { id: "end", label: "End", name: "End", data: "\x1b[F" },
  { id: "paste", label: "Paste", name: "Paste from clipboard" },
  { id: "compose", label: "Compose", name: "Compose" },
];

// Compose opens from the typing bar; the key stays in the catalog for a row that wants it.
export const DEFAULT_TOOLBAR_KEYS: readonly ToolbarKeyId[] = ["esc", "tab", "paste"];

/** Bumped with the default row. Any settings write stores the row, so a stored default is not a choice. */
export const TOOLBAR_KEYS_REVISION = 2;
/** The default row each earlier revision shipped, by revision; 0 is a row stored before revisions. */
const PAST_DEFAULTS: readonly (readonly ToolbarKeyId[])[] = [
  ["esc", "tab", "ctrl", "paste", "compose"],
  ["esc", "tab", "ctrl", "paste"],
];

/**
 * A row stored before the current revision follows the current default only if it equals the default of the
 * revision it was stored at: a row that matches another revision's default was chosen.
 */
export function upgradeToolbarKeys(value: unknown, revision: unknown): unknown {
  const stored = typeof revision === "number" ? revision : 0;
  if (stored >= TOOLBAR_KEYS_REVISION) return value;
  const then = PAST_DEFAULTS[stored];
  const isThatDefault =
    Array.isArray(value) && !!then && then.length === value.length && then.every((id, i) => id === value[i]);
  return isThatDefault ? [...DEFAULT_TOOLBAR_KEYS] : value;
}

/** Eight keys stay at least 40px wide on a 360px phone, so the row never scrolls. */
export const MAX_TOOLBAR_KEYS = 8;

const SPECS = new Map(TOOLBAR_KEY_CATALOG.map((spec) => [spec.id, spec]));

export function toolbarKeySpec(id: ToolbarKeyId): ToolbarKeySpec {
  return SPECS.get(id)!;
}

/**
 * Keys drawn for one keyboard state. While typing, Ctrl is present: a saved Ctrl keeps its place, and otherwise
 * it is inserted after Tab, or at the front when Tab is absent, dropping the last key when the row is already
 * full. While the keyboard is closed, Ctrl is omitted, unless `keepSavedCtrl` leaves a saved Ctrl in place.
 * An empty row stays empty.
 */
export function visibleToolbarKeys(
  keys: readonly ToolbarKeyId[],
  keyboardUp: boolean,
  keepSavedCtrl = false,
): ToolbarKeyId[] {
  if (keys.length === 0) return [];
  if (!keyboardUp) return keepSavedCtrl ? [...keys] : keys.filter((id) => id !== "ctrl");
  if (keys.includes("ctrl")) return [...keys];
  const row = [...keys];
  if (row.length >= MAX_TOOLBAR_KEYS) row.pop();
  const tab = row.indexOf("tab");
  row.splice(tab >= 0 ? tab + 1 : 0, 0, "ctrl");
  return row;
}

/** Known ids in stored order, without duplicates, capped; anything but an array is the default row. */
export function normalizeToolbarKeys(value: unknown): ToolbarKeyId[] {
  if (!Array.isArray(value)) return [...DEFAULT_TOOLBAR_KEYS];
  const ids = value.filter((id): id is ToolbarKeyId => typeof id === "string" && SPECS.has(id as ToolbarKeyId));
  return [...new Set(ids)].slice(0, MAX_TOOLBAR_KEYS);
}
