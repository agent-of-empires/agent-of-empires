import { createContext } from "react";

import type { SettingsFieldDescriptor } from "./types";

export const RESTART_TAG = "Needs restart";
export const APPLIES_NOW_TAG = "Applies now";
export const EVERY_PROFILE_TAG = "Same for every Profile";

/** Whether the page shows the Profile picker, so a row a Profile can't change says so. */
export const ProfilePageContext = createContext(false);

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
 * that doesn't need a restart says "Applies now". On a page with the Profile picker a row a Profile can't change says
 * "Same for every Profile", unless its heading already does (`sharedAbove`).
 */
export function settingTags(
  d: SettingsFieldDescriptor,
  restartAbove = false,
  profilePage = false,
  sharedAbove = false,
): string[] {
  const tags = TAG_RULES.filter(([tag, applies]) => applies(d) && !(restartAbove && tag === RESTART_TAG)).map(
    ([tag]) => tag,
  );
  if (profilePage && !sharedAbove && !d.profile_overridable) tags.push(EVERY_PROFILE_TAG);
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
 * Most open rows need a restart, so the heading says it once and the rest say "Applies now". Folds keep their own row
 * tags.
 */
export function restartForAll(fields: SettingsFieldDescriptor[]): boolean {
  const primary = primaryFields(fields);
  return primary.filter((d) => d.restart).length * 2 > primary.length;
}

/** No open row can differ by Profile, so the heading says "Same for every Profile" once. Folds keep their own tags. */
export function sharedForAll(fields: SettingsFieldDescriptor[]): boolean {
  const primary = primaryFields(fields);
  return primary.length > 0 && primary.every((d) => !d.profile_overridable);
}

export const settingKey = (d: SettingsFieldDescriptor) => `${d.section}.${d.field}`;
