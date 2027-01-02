import type { SettingsFieldDescriptor } from "../../lib/types";
import { pluginIdOf, tabOf, type TabId } from "./settingsRoutes";
import { groupSidebar, type SidebarItem } from "./settingsSidebar";
import { SETTINGS_SEARCH_ROWS, type SettingsSearchRow } from "./settingsSearchRows";

interface HitBase {
  /** Unique among hits; a setting's is its `section.field` key. */
  key: string;
  label: string;
  /** The plain line a hit shows after its location. */
  plain: string;
  /** Where the hit lives, read from the sidebar: "Group › Page", or the group alone for a page. */
  location: string;
  keywords: readonly string[];
  /** Text the fuzzy filter matches against, besides `keywords`. */
  searchText: string;
}

interface PageHit extends HitBase {
  tab: TabId;
  /** The plugin whose page the hit opens. */
  plugin?: string;
}

export type SettingsSearchHit =
  | (PageHit & { kind: "page" })
  | (PageHit & { kind: "row"; anchor: string })
  | (PageHit & { kind: "setting"; section: string; field: string; advanced: boolean });

/** The phone app's own settings, which are no page of this dashboard. */
export const THIS_APP_HIT = {
  kind: "app",
  key: "page:app",
  label: "This app",
  plain: "Settings kept in this app.",
  location: "",
  keywords: ["theme", "colors", "speech", "dictation", "phone", "privacy", "version"],
  searchText: "This app",
} as const satisfies HitBase & { kind: "app" };

/** Builds the hits for the pages in `sidebar`: each page, the hand-written rows and schema fields it renders.
 *  Each plugin has a page of its own. Locations come from `sidebar`, so renaming or regrouping a page there moves
 *  every hit with it. */
export function buildSettingsSearchIndex(
  schema: SettingsFieldDescriptor[],
  sidebar: readonly SidebarItem[],
  rows: readonly SettingsSearchRow[] = SETTINGS_SEARCH_ROWS,
  plugins: readonly { id: string; name: string }[] = [],
): SettingsSearchHit[] {
  const pages = new Map<TabId, { group: string | null; label: string }>();
  const hits: SettingsSearchHit[] = [];
  for (const group of groupSidebar(sidebar)) {
    for (const tab of group.tabs) {
      pages.set(tab.id, { group: group.label, label: tab.label });
      const plain = tab.blurb ?? "";
      hits.push({
        kind: "page",
        key: `page:${tab.id}`,
        tab: tab.id,
        label: tab.label,
        plain,
        location: group.label && group.label !== tab.label ? group.label : "",
        keywords: tab.keywords ?? [],
        searchText: `${tab.label} ${plain}`,
      });
    }
  }
  const locate = (tab: TabId) => {
    const page = pages.get(tab);
    if (!page) return undefined;
    return page.group && page.group !== page.label ? `${page.group} › ${page.label}` : page.label;
  };
  const pluginNames = new Map(plugins.map((p) => [p.id, p.name]));
  const pluginsLocation = locate("plugins");
  if (pluginsLocation !== undefined) {
    for (const { id, name } of plugins) {
      hits.push({
        kind: "page",
        key: `page:plugins/${id}`,
        tab: "plugins",
        plugin: id,
        label: name,
        plain: "",
        location: pluginsLocation,
        keywords: ["plugin"],
        searchText: `${name} ${id}`,
      });
    }
  }
  for (const row of rows) {
    const location = locate(row.tab);
    if (location === undefined || row.available?.() === false) continue;
    hits.push({
      kind: "row",
      key: `row:${row.id}`,
      anchor: row.id,
      tab: row.tab,
      label: row.label,
      plain: row.summary,
      location,
      keywords: row.keywords ?? [],
      searchText: `${row.label} ${row.summary}`,
    });
  }
  // Mirrors what SchemaSection renders: no `local_only` fields, and only fields on a page the sidebar shows.
  for (const d of schema) {
    if (d.web_write.policy === "local_only") continue;
    const tab = tabOf(d);
    const location = tab && locate(tab);
    if (!tab || location === undefined) continue;
    const key = `${d.section}.${d.field}`;
    const plugin = pluginIdOf(d.section);
    const pluginName = plugin && (pluginNames.get(plugin) ?? plugin);
    hits.push({
      kind: "setting",
      key,
      section: d.section,
      field: d.field,
      tab,
      plugin,
      label: d.label,
      plain: d.summary ?? "",
      location: pluginName ? `${location} › ${pluginName}` : location,
      advanced: d.advanced,
      keywords: pluginName ? [pluginName] : [],
      searchText: `${d.label} ${d.summary ?? ""} ${d.section} ${d.field}`,
    });
  }
  return hits;
}
