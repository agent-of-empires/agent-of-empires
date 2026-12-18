import type { SettingsFieldDescriptor } from "../../lib/types";
import {
  SETTINGS_GROUPS as SHARED_SETTINGS_GROUPS,
  SLEEP_FIELDS as SHARED_SLEEP_FIELDS,
  TRASH_FIELDS as SHARED_TRASH_FIELDS,
} from "../../lib/generated/settingsLayout";

interface RoutePage {
  id: string;
  label: string;
  /** One plain line saying what the page is for, shown by search. */
  blurb?: string;
  /** A line under the page's heading, saying what its settings change. */
  intro?: string;
  /** Says it applies to every Profile in place of the Profile picker, while every field it shows does. */
  everyProfile?: true;
  /** Other words people search for this page by. */
  keywords?: readonly string[];
  /** Earlier tab ids that now open this page. */
  replaces?: readonly string[];
  /** Config sections whose fields render here by default. Shared with the TUI. */
  sections?: readonly string[];
  /** No content yet: hidden everywhere until its page issue lands. */
  unavailable?: true;
  /** Sections on this page that apply only where the Daemon runs on Linux: hidden, with their fields, on any other or
   *  unknown platform, while the rest of the page shows. */
  linuxOnlySections?: readonly string[];
}

/** Every Settings page, grouped and ordered as the sidebar, phone list, and TUI show them. */
export const SETTINGS_GROUPS = SHARED_SETTINGS_GROUPS satisfies readonly {
  label: string;
  pages: readonly RoutePage[];
}[];

export type SettingsGroup = (typeof SETTINGS_GROUPS)[number];
export type SettingsPage = SettingsGroup["pages"][number] & RoutePage;
export type TabId = SettingsPage["id"];

const PAGES = SETTINGS_GROUPS.flatMap((g): readonly SettingsPage[] => g.pages);
const ALL_TAB_IDS = new Set<string>(PAGES.map((p) => p.id));

export function isTabId(value: unknown): value is TabId {
  return typeof value === "string" && ALL_TAB_IDS.has(value);
}

export function settingsPage(id: TabId): SettingsPage {
  return PAGES.find((p) => p.id === id)!;
}

/** Whether page `id` shows `section` to a Daemon on `platform` (`ServerAbout.platform`); an unknown platform is not
 *  Linux, so a Linux-only section stays hidden until the answer says otherwise. */
export function sectionShownOn(id: TabId, section: string, platform: string | undefined): boolean {
  const p = settingsPage(id);
  return !("linuxOnlySections" in p && p.linuxOnlySections?.includes(section)) || platform === "linux";
}

/** Whether a field applies to a Daemon on `platform`: a field in a section its page hides is left out with it. */
export function fieldShownOn(
  d: Pick<SettingsFieldDescriptor, "section" | "field" | "web_tab">,
  platform: string | undefined,
): boolean {
  const tab = tabOf(d);
  return tab === undefined || sectionShownOn(tab, d.section, platform);
}

/** CityHall client mode's short nav, in order. */
export const CITYHALL_TAB_IDS: readonly TabId[] = ["theme", "trash", "mcp-servers", "usage-data", "plugins"];

/** The `session` fields Idle & sleep groups under Sleep; its other `session` fields are idle ones. */
export const SLEEP_FIELDS: readonly string[] = SHARED_SLEEP_FIELDS;

/** The `session` fields the Trash page renders, and the only ones CityHall surfaces. */
export const TRASH_FIELDS: readonly string[] = SHARED_TRASH_FIELDS;

/** Sections without a page are not searchable. */
function sectionTab(section: string): TabId | undefined {
  return PAGES.find((p) => p.sections?.includes(section))?.id;
}

/** The page that renders a field: its `web_tab` (an earlier tab id, mapped forward) when the dashboard knows it,
 *  else its section's. Trash fields have their own page, and virtual `plugin:<id>` sections render on Plugins. */
export function tabOf(d: Pick<SettingsFieldDescriptor, "section" | "field" | "web_tab">): TabId | undefined {
  const fromWebTab = d.web_tab ? pageForTabId(d.web_tab, false) : undefined;
  if (fromWebTab) return fromWebTab;
  if (d.section === "session" && TRASH_FIELDS.includes(d.field)) return "trash";
  return d.section.startsWith("plugin:") ? "plugins" : sectionTab(d.section);
}

/** Pages that render a field a Profile can override, in nav order: Settings shows the Profile picker on each, and a
 *  Profile's view links to each. */
export function profileScopedPages(schema: readonly SettingsFieldDescriptor[]): TabId[] {
  const tabs = new Set(schema.filter((d) => d.profile_overridable && d.web_write.policy !== "local_only").map(tabOf));
  return PAGES.map((p) => p.id).filter((id) => tabs.has(id));
}

/** Names of `section` fields rendered on `tab`. */
export function fieldsOnTab(schema: SettingsFieldDescriptor[], section: string, tab: TabId): string[] {
  return schema.filter((d) => d.section === section && tabOf(d) === tab).map((d) => d.field);
}

/** Whether `tab` shows the Every Profile chip: the page opts in, and no field it shows can differ per Profile. */
export function showsEveryProfile(schema: readonly SettingsFieldDescriptor[], tab: TabId): boolean {
  if (!("everyProfile" in settingsPage(tab))) return false;
  const shown = schema.filter((d) => d.web_write.policy !== "local_only" && tabOf(d) === tab);
  return shown.length > 0 && shown.every((d) => !d.profile_overridable);
}

/** Sections with a field rendered on `tab`, in schema order. */
export function sectionsOnTab(schema: readonly SettingsFieldDescriptor[], tab: TabId): string[] {
  return [...new Set(schema.filter((d) => tabOf(d) === tab).map((d) => d.section))];
}

/** The page an id names: a current one as is, or an earlier tab's id mapped to the page that took it over. */
export function pageForTabId(id: string, cityhall: boolean): TabId | undefined {
  if (isTabId(id)) return id;
  // CityHall's "Sessions" tab held only the trash fields, and it has no Defaults.
  if (cityhall && id === "session") return "trash";
  return PAGES.find((p) => p.replaces?.includes(id))?.id;
}

/** Where a Settings URL should be: the page to replace it with, or null when it already is right.
 *  `?field=` wins over the tab, so the page that now holds the key opens; earlier tab ids map forward. The field's
 *  page needs the schema (a `web_tab` can move it), so until it loads only the tab is resolved. */
export function resolveSettingsRoute(
  tab: string | null,
  field: string | null,
  cityhall: boolean,
  schema: readonly SettingsFieldDescriptor[] | null,
): TabId | null {
  const descriptor = field ? schema?.find((d) => `${d.section}.${d.field}` === field) : undefined;
  const fieldTab = descriptor ? tabOf(descriptor) : undefined;
  const target =
    fieldTab && (!cityhall || CITYHALL_TAB_IDS.includes(fieldTab))
      ? fieldTab
      : tab === null
        ? undefined
        : pageForTabId(tab, cityhall);
  return target !== undefined && target !== tab ? target : null;
}
