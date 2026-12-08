import type { SettingsFieldDescriptor } from "../../lib/types";
import { groupSidebar, type SidebarItem } from "./settingsSidebar";
import { SETTINGS_SEARCH_ROWS, type SettingsSearchRow } from "./settingsSearchRows";
import { isTabId, type TabId } from "./settingsTabs";

// Section to settings tab; sections without a web tab are not searchable.
export const SECTION_TO_TAB: Record<string, TabId> = {
  session: "session",
  sandbox: "sandbox",
  worktree: "worktree",
  theme: "theme",
  sound: "sound",
  tmux: "tmux",
  systemd: "systemd",
  updates: "updates",
  serve: "updates",
  logging: "logging",
  web: "notifications",
  acp: "structured-view",
  mcp: "mcp",
};

/** The tab that renders a field: its `web_tab` when the dashboard knows it, else its section's.
 *  Virtual `plugin:<id>` sections render on the plugins tab. */
export function tabOf(d: Pick<SettingsFieldDescriptor, "section" | "web_tab">): TabId | undefined {
  if (isTabId(d.web_tab)) return d.web_tab;
  return d.section.startsWith("plugin:") ? "plugins" : SECTION_TO_TAB[d.section];
}

/** Names of `section` fields rendered on `tab`. */
export function fieldsOnTab(schema: SettingsFieldDescriptor[], section: string, tab: TabId): string[] {
  return schema.filter((d) => d.section === section && tabOf(d) === tab).map((d) => d.field);
}

interface HitBase {
  /** Unique among hits; a setting's is its `section.field` key. */
  key: string;
  tab: TabId;
  label: string;
  /** The plain line a hit shows after its location. */
  plain: string;
  /** Where the hit lives, read from the sidebar: "Group › Page", or the group alone for a page. */
  location: string;
  keywords: readonly string[];
  /** Text the fuzzy filter matches against, besides `keywords`. */
  searchText: string;
}

export type SettingsSearchHit =
  | (HitBase & { kind: "page" })
  | (HitBase & { kind: "row"; anchor: string })
  | (HitBase & { kind: "setting"; section: string; field: string; advanced: boolean });

/** Builds the hits for the pages in `sidebar`: each page, the hand-written rows and schema fields it renders.
 *  Locations come from `sidebar`, so renaming or regrouping a page there moves every hit with it. */
export function buildSettingsSearchIndex(
  schema: SettingsFieldDescriptor[],
  sidebar: readonly SidebarItem[],
  rows: readonly SettingsSearchRow[] = SETTINGS_SEARCH_ROWS,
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
    hits.push({
      kind: "setting",
      key,
      section: d.section,
      field: d.field,
      tab,
      label: d.label,
      plain: d.summary ?? "",
      location,
      advanced: d.advanced,
      keywords: [],
      searchText: `${d.label} ${d.summary ?? ""} ${d.section} ${d.field}`,
    });
  }
  return hits;
}
