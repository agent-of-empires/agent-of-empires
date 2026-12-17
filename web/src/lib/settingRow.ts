import type { SettingsFieldDescriptor } from "./types";

export const RESTART_TAG = "Needs restart";
export const APPLIES_NOW_TAG = "Applies now";

/** In display order, so every row reads the same. */
const TAG_RULES: [tag: string, applies: (d: SettingsFieldDescriptor) => boolean][] = [
  [RESTART_TAG, (d) => !!d.restart],
  ["Web dashboard only", (d) => !!d.web_only],
  ["Terminal app only", (d) => !!d.tui_only],
  // Every `acp` field qualifies; registry tests pin the section's field list.
  ["Structured view only", (d) => d.section === "acp"],
];

/**
 * A row's tags. Under a heading that already says "Needs restart" (`restartAbove`), a row drops that tag, and a row
 * that doesn't need a restart says "Applies now".
 */
export function settingTags(d: SettingsFieldDescriptor, restartAbove = false): string[] {
  const tags = TAG_RULES.filter(([tag, applies]) => applies(d) && !(restartAbove && tag === RESTART_TAG)).map(
    ([tag]) => tag,
  );
  return restartAbove && !d.restart ? [APPLIES_NOW_TAG, ...tags] : tags;
}

/** The fields a SchemaSection draws for `section`: web-writable, then narrowed by an allowlist and a denylist. */
export function visibleFields(
  schema: SettingsFieldDescriptor[],
  section: string,
  onlyFields?: readonly string[],
  hideFields?: readonly string[],
): SettingsFieldDescriptor[] {
  return schema.filter(
    (d) =>
      d.section === section &&
      d.web_write.policy !== "local_only" &&
      (!onlyFields || onlyFields.includes(d.field)) &&
      !hideFields?.includes(d.field),
  );
}

/** The rows shown open, outside the Advanced and Terminal UI folds. */
export const primaryFields = (fields: SettingsFieldDescriptor[]) => fields.filter((d) => !d.advanced && !d.tui_only);

/**
 * Every open row needs a restart, so the heading says it once. Folds keep their own row tags. `appliesNow` names open
 * rows that take effect at once and don't count against the heading; they say "Applies now" instead.
 */
export function restartForAll(fields: SettingsFieldDescriptor[], appliesNow: readonly string[] = []): boolean {
  const primary = primaryFields(fields).filter((d) => !appliesNow.includes(d.field));
  return primary.length > 0 && primary.every((d) => d.restart);
}

export const settingKey = (d: SettingsFieldDescriptor) => `${d.section}.${d.field}`;
