import type { ReactNode } from "react";
import type { TabId } from "./settingsRoutes";

export type SidebarTab = {
  kind: "tab";
  id: TabId;
  label: string;
  icon?: ReactNode;
  /** One plain line saying what the page is for, shown by search. */
  blurb?: string;
  /** Other words people search for this page by. */
  keywords?: readonly string[];
};

export type SidebarItem = SidebarTab | { kind: "divider"; label: string };

/** Splits the sidebar at its dividers, as the phone's section list groups it. */
export function groupSidebar(items: readonly SidebarItem[]) {
  const groups: { label: string | null; tabs: SidebarTab[] }[] = [];
  for (const item of items) {
    if (item.kind === "divider") groups.push({ label: item.label, tabs: [] });
    else {
      if (groups.length === 0) groups.push({ label: null, tabs: [] });
      groups[groups.length - 1]!.tabs.push(item);
    }
  }
  return groups;
}
