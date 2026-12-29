import { safeGetItem, safeRemoveItem, safeSetItem } from "../../lib/safeStorage";
import type { MenuSelection } from "./filterGroups";

// The open filter bar is this browser's view state, so a reload brings it back. A closed one stores nothing.
const KEY = "aoe-sidebar-filter-bar";

export interface FilterBar {
  text: string;
  needsYou: boolean;
  menu: MenuSelection;
  /** Picked values by facet, as `useFacetFilter` keys them. */
  facets: Map<string, Set<string>>;
}

/** The bar this browser left open, or null. */
export function loadFilterBar(): FilterBar | null {
  try {
    const { text, needsYou, menu, facets } = JSON.parse(safeGetItem(KEY) ?? "") as {
      text: string;
      needsYou: boolean;
      menu: Record<keyof MenuSelection, string[]>;
      facets: [string, string[]][];
    };
    return {
      text: String(text),
      needsYou,
      menu: { status: new Set(menu.status), agent: new Set(menu.agent), project: new Set(menu.project) },
      facets: new Map(facets.map(([key, values]) => [key, new Set(values)])),
    };
  } catch {
    return null;
  }
}

/** Null is a closed bar. */
export function saveFilterBar(bar: FilterBar | null): void {
  const list = (_: string, v: unknown) => (v instanceof Set || v instanceof Map ? [...v] : v);
  if (bar) safeSetItem(KEY, JSON.stringify(bar, list));
  else safeRemoveItem(KEY);
}
