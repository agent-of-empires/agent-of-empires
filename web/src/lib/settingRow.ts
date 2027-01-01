import { createContext } from "react";

import type { Platform, SettingsFieldDescriptor } from "./types";

export const RESTART_TAG = "Needs restart";
export const APPLIES_NOW_TAG = "Applies now";
export const EVERY_PROFILE_TAG = "Same for every Profile";
const WEB_ONLY_TAG = "Web dashboard only";
/** The title of the page section that gathers terminal app rows; its heading already says their tag. */
export const TERMINAL_APP_TITLE = "Terminal app";

/** What the page says once for all its rows: whether it shows the Profile picker, so a row a Profile can't change
 *  says so, and whether every row it shows is for the dashboard. `trackSave` runs the save of a row that writes by
 *  itself, so the page shows its progress, its result and its error. */
export const SettingsPageContext = createContext<{
  profilePage: boolean;
  allWeb: boolean;
  readOnly?: boolean;
  trackSave: (save: () => Promise<string | null>) => Promise<unknown>;
}>({ profilePage: false, allWeb: false, trackSave: (save) => save() });

const PLATFORM_NAMES: Record<Platform, string> = { macos: "macOS", linux: "Linux" };

function platformTag(platforms: readonly Platform[]): string {
  const names = platforms.map((p) => PLATFORM_NAMES[p]);
  return names.length === 1 ? `${names[0]} only` : names.join(" and ");
}

/** In display order, so every row reads the same. */
const TAG_RULES: [tag: string, applies: (d: SettingsFieldDescriptor) => boolean][] = [
  [RESTART_TAG, (d) => !!d.restart],
  [WEB_ONLY_TAG, (d) => !!d.web_only],
  [`${TERMINAL_APP_TITLE} only`, (d) => !!d.tui_only],
  // Every `acp` field qualifies; registry tests pin the section's field list.
  ["Structured view only", (d) => d.section === "acp"],
];

/** Where a row is drawn, and what is already said above it. */
export interface RowContext {
  /** Its heading says "Needs restart". */
  restartAbove?: boolean;
  /** Its heading says "Same for every Profile". */
  sharedAbove?: boolean;
  profilePage?: boolean;
  allWeb?: boolean;
  /** Its section's heading, which drops an "X only" tag that names it. */
  heading?: string;
}

/**
 * A row's tags. Under a heading that already says "Needs restart", a row drops that tag, and a row that doesn't need a
 * restart says "Applies now". On a page with the Profile picker a row a Profile can't change says "Same for every
 * Profile", unless its heading already does. A tag its heading or page already says is left off.
 */
export function settingTags(d: SettingsFieldDescriptor, ctx: RowContext = {}): string[] {
  const said = (tag: string) =>
    (ctx.restartAbove && tag === RESTART_TAG) ||
    (ctx.allWeb && tag === WEB_ONLY_TAG) ||
    (!!ctx.heading && tag.endsWith(" only") && ctx.heading.includes(tag.slice(0, -" only".length)));
  const tags = TAG_RULES.filter(([tag, applies]) => applies(d) && !said(tag)).map(([tag]) => tag);
  if (d.platforms?.length) tags.push(platformTag(d.platforms));
  if (ctx.profilePage && !ctx.sharedAbove && !d.profile_overridable) tags.push(EVERY_PROFILE_TAG);
  return ctx.restartAbove && !d.restart ? [APPLIES_NOW_TAG, ...tags] : tags;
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

/** Most of a card's open rows need a restart, so the heading says it once and the rest say "Applies now". */
export function restartForAll(open: SettingsFieldDescriptor[]): boolean {
  return open.filter((d) => d.restart).length * 2 > open.length;
}

/** None of a card's open rows can differ by Profile, so the heading says "Same for every Profile" once. */
export function sharedForAll(open: SettingsFieldDescriptor[]): boolean {
  return open.length > 0 && open.every((d) => !d.profile_overridable);
}

export const settingKey = (d: SettingsFieldDescriptor) => `${d.section}.${d.field}`;
