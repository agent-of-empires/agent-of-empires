import { createContext, useContext } from "react";

import type { SettingsResponse } from "./api";

/** The Daemon's `web.show_sidebar_counts`: whether the sidebar's button and headers show how many Sessions need you. */
export function parseSidebarCountsShown(settings: SettingsResponse | null | undefined): boolean {
  return settings?.web?.show_sidebar_counts !== false;
}

export const SidebarCountsShownContext = createContext(true);

export function useSidebarCountsShown(): boolean {
  return useContext(SidebarCountsShownContext);
}
