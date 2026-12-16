import type { SettingsFieldDescriptor } from "./types";

/** In display order, so every row reads the same. */
const TAG_RULES: [tag: string, applies: (d: SettingsFieldDescriptor) => boolean][] = [
  ["Needs restart", (d) => !!d.restart],
  ["Web dashboard only", (d) => !!d.web_only],
  ["Terminal app only", (d) => !!d.tui_only],
  // Every `acp` field qualifies except plugin_session_count, which also governs
  // auto-start's per-project count for terminal Sessions. Registry tests pin the
  // section's field list.
  ["Structured view only", (d) => d.section === "acp" && d.field !== "plugin_session_count"],
];

export function settingTags(d: SettingsFieldDescriptor): string[] {
  return TAG_RULES.filter(([, applies]) => applies(d)).map(([tag]) => tag);
}

export const settingKey = (d: SettingsFieldDescriptor) => `${d.section}.${d.field}`;
