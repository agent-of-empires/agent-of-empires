import type { NumberUnit, ZeroMeaning } from "./types";

/** A picker's choices for a unit with larger ones, smallest first: its word and how many stored units it holds. */
const SCALES: Partial<Record<NumberUnit, [string, number][]>> = {
  seconds: [
    ["sec", 1],
    ["min", 60],
    ["h", 3600],
    ["days", 86400],
  ],
  minutes: [
    ["min", 1],
    ["h", 60],
    ["days", 1440],
  ],
  mib: [
    ["MiB", 1],
    ["GiB", 1024],
  ],
};

/** The word after a value whose unit has no picker; the terminal app shows the same. */
const WORDS: Record<NumberUnit, string> = {
  seconds: "sec",
  minutes: "min",
  mib: "MiB",
  percent: "%",
  columns: "columns",
  rows: "rows",
  events: "events",
  tasks: "tasks",
  sessions: "Sessions",
  files: "files",
  lines: "lines",
};

export const unitWord = (unit: NumberUnit) => WORDS[unit];

/** The picker's choices, or none for a unit shown as a fixed word. */
export const unitScale = (unit: NumberUnit): [string, number][] | null => SCALES[unit] ?? null;

/** The largest of `scale`'s units that divides `stored` evenly, and the value in it. */
export function shownIn(stored: number, scale: [string, number][]): { value: number; factor: number } {
  for (let i = scale.length - 1; i > 0; i--) {
    const factor = scale[i]![1];
    if (stored !== 0 && stored % factor === 0) return { value: stored / factor, factor };
  }
  return { value: stored, factor: 1 };
}

/** The words on a switch for a 0 that is not an amount; `off` has none, the switch is the setting itself. */
export const ZERO_LABEL: Record<ZeroMeaning, string | null> = {
  off: null,
  unlimited: "No limit",
  forever: "Keep forever",
  default: "Use default",
};
