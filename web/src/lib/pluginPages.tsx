import { PluginIdentityIcon } from "../components/settings/PluginIdentityIcon";
import type { CommandAction } from "../components/command-palette/types";
import type { PluginPage, PluginUiEntry } from "./api";
import { isRecord } from "./pluginBridge";
import { requestNavigate } from "./sessionRoute";

export function pluginPagePath(page: Pick<PluginPage, "plugin_id" | "id">): string {
  return `/plugins/${encodeURIComponent(page.plugin_id)}/${encodeURIComponent(page.id)}`;
}

/** The pages a list offers: all but those whose setting is off. Resolve a URL against the full list instead. */
export function listedPluginPages(pages: PluginPage[] | null): PluginPage[] {
  return pages?.filter((page) => !page.hidden) ?? [];
}

export const inSidebar = (page: PluginPage) => page.placement === "sidebar";

/** The pages the TopBar shows: sidebar pages join the header ones while the sidebar is hidden, so none is left only
 *  in the palette. */
export function headerPages(pages: PluginPage[] | null, sidebarVisible: boolean): PluginPage[] {
  return listedPluginPages(pages).filter((page) => !sidebarVisible || !inSidebar(page));
}

const pageAoe = (entries: PluginUiEntry[], page: PluginPage) =>
  entries.find((e) => e.slot === "page" && e.plugin_id === page.plugin_id && e.id === page.id)?.payload.aoe;

/** The Sessions a page speaks for, from `aoe.sessions` beside a valid count. */
export function pageCountedSessions(entries: PluginUiEntry[], page: PluginPage): unknown[] {
  const aoe = pageAoe(entries, page);
  if (!isRecord(aoe) || !Number.isSafeInteger(aoe.count) || (aoe.count as number) < 0) return [];
  return Array.isArray(aoe.sessions) ? aoe.sessions : [];
}

/** The count a page's pushed state carries under its reserved `aoe` key. `label` says it in words. */
export function pageCount(entries: PluginUiEntry[], page: PluginPage): { count: number; label: string } | null {
  const aoe = pageAoe(entries, page);
  if (!isRecord(aoe) || !Number.isSafeInteger(aoe.count)) return null;
  const count = aoe.count as number;
  if (count <= 0) return null;
  const { label } = aoe;
  return { count, label: typeof label === "string" && label && label.length <= 80 ? label : String(count) };
}

/** The page's title with its count in words, as a control's name. */
export function pageName(entries: PluginUiEntry[], page: PluginPage): string {
  const count = pageCount(entries, page);
  return count ? `${page.title}, ${count.label}` : page.title;
}

export function buildPluginPageActions(pages: PluginPage[] | null): CommandAction[] {
  return listedPluginPages(pages).map((page) => ({
    id: `plugin-page:${page.plugin_id}:${page.id}`,
    title: page.title,
    subtitle: page.plugin_id,
    group: "Pages",
    keywords: ["page", "plugin", page.plugin_id, page.id],
    icon: <PluginIdentityIcon icon={page.icon} />,
    perform: () => requestNavigate(pluginPagePath(page)),
  }));
}
