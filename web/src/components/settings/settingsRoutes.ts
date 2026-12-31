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

/** The plugin a virtual `plugin:<id>` section belongs to. */
export function pluginIdOf(section: string): string | undefined {
  return section.startsWith("plugin:") ? section.slice("plugin:".length) : undefined;
}

/** A plugin writes one text per setting, its description, which the row shows as its plain line. */
export function describePluginField(d: SettingsFieldDescriptor): SettingsFieldDescriptor {
  return pluginIdOf(d.section) && !d.summary && d.description ? { ...d, summary: d.description } : d;
}

/** A plugin's own page under Settings > Plugins. */
export function pluginSettingsPath(id: string): string {
  return `/settings/plugins/${encodeURIComponent(id)}`;
}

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
  return pluginIdOf(d.section) ? "plugins" : sectionTab(d.section);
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

/** The fields `tab` shows. A plugin's show on its own page, not on Plugins. */
const shownOn = (schema: readonly SettingsFieldDescriptor[], tab: TabId) =>
  schema.filter((d) => d.web_write.policy !== "local_only" && tabOf(d) === tab && !pluginIdOf(d.section));

/** Whether `tab` shows the "Same for every Profile" chip in place of the Profile picker: it shows fields, and none
 *  can differ per Profile. */
export function showsEveryProfile(schema: readonly SettingsFieldDescriptor[], tab: TabId): boolean {
  const shown = shownOn(schema, tab);
  return shown.length > 0 && shown.every((d) => !d.profile_overridable);
}

/** Whether every field `tab` shows outside its Terminal app section is for the dashboard only. */
export function allWebOnly(schema: readonly SettingsFieldDescriptor[], tab: TabId): boolean {
  const shown = shownOn(schema, tab).filter((d) => !d.tui_only);
  return shown.length > 0 && shown.every((d) => d.web_only);
}

/** The page an id names: a current one as is, or an earlier tab's id mapped to the page that took it over. */
export function pageForTabId(id: string, cityhall: boolean): TabId | undefined {
  if (isTabId(id)) return id;
  // CityHall's "Sessions" tab held only the trash fields, and it has no Defaults.
  if (cityhall && id === "session") return "trash";
  return PAGES.find((p) => p.replaces?.includes(id))?.id;
}

/** Where a Settings URL should be: the path to replace it with, or null when it already is right.
 *  `?field=` wins over the tab, so the page that now holds the key opens; earlier tab ids map forward. The field's
 *  page needs the schema (a `web_tab` can move it), so until it loads only the tab is resolved. A plugin's field
 *  opens that plugin's page; `plugin` is the one the URL names. */
export function resolveSettingsRoute(
  tab: string | null,
  field: string | null,
  cityhall: boolean,
  schema: readonly SettingsFieldDescriptor[] | null,
  plugin: string | null = null,
): string | null {
  const descriptor = field ? schema?.find((d) => `${d.section}.${d.field}` === field) : undefined;
  const fieldTab = descriptor ? tabOf(descriptor) : undefined;
  const target =
    fieldTab && (!cityhall || CITYHALL_TAB_IDS.includes(fieldTab))
      ? fieldTab
      : tab === null
        ? undefined
        : pageForTabId(tab, cityhall);
  if (target === undefined) return null;
  const fieldPlugin = descriptor && target === fieldTab ? pluginIdOf(descriptor.section) : undefined;
  if (fieldPlugin !== undefined && fieldPlugin !== plugin) return pluginSettingsPath(fieldPlugin);
  return target !== tab ? `/settings/${target}` : null;
}
