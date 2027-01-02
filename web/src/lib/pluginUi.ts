// Pure selectors over the plugin UI-state snapshot.

import {
  createElement,
  forwardRef,
  lazy,
  Suspense,
  useState,
  type ComponentType,
  type CSSProperties,
  type ReactElement,
} from "react";
import { Puzzle, type LucideIcon, type LucideProps } from "lucide-react";
import type { PluginUiEntry, PluginUiSlot, PluginUiTone } from "./api";
import { isAllowedHref } from "./pluginHref";
import { ErrorBoundary } from "../components/ErrorBoundary";

// Vite supplies the installed package's names without its dynamic import registry.
declare const __AOE_LUCIDE_ICON_NAMES__: readonly string[];
const VALID = new Set<string>(__AOE_LUCIDE_ICON_NAMES__);
const AnyIcon = lazy(() =>
  import("lucide-react/dynamic").then((m) => ({
    default: m.DynamicIcon as ComponentType<LucideProps & { name: string; fallback: () => ReactElement }>,
  })),
);
const cache = new Map<string, LucideIcon>();

/** Identity is cached per name so the icon does not remount. */
export function lucideIcon(name: string | undefined): LucideIcon | undefined {
  if (!name || !VALID.has(name)) return undefined;
  const hit = cache.get(name);
  if (hit) return hit;
  const Icon = forwardRef<SVGSVGElement, LucideProps>((props, ref) => {
    const placeholder = createElement(Puzzle, props);
    return createElement(ErrorBoundary, {
      fallback: createElement(Puzzle, { ...props, ref }),
      children: createElement(
        Suspense,
        { fallback: placeholder },
        createElement(AnyIcon, { ...props, name, ref, fallback: () => placeholder }),
      ),
    });
  });
  cache.set(name, Icon);
  return Icon;
}

/** Resets when the URL changes, so a failure on one URL doesn't hide a later working one. */
export function useAssetFailed(url: string | null | undefined): [boolean, () => void] {
  const [failed, setFailed] = useState(false);
  const [trackedUrl, setTrackedUrl] = useState(url);
  if (url !== trackedUrl) {
    setTrackedUrl(url);
    setFailed(false);
  }
  return [failed, () => setFailed(true)];
}

/** A tone as text; neutral has none of its own. */
export function toneText(tone: PluginUiTone | undefined): string | undefined {
  switch (tone) {
    case "info":
      return "text-status-unread-text";
    case "success":
      return "text-status-running-text";
    case "warn":
      return "text-status-waiting-text";
    case "danger":
      return "text-status-error-text";
  }
}

/** `undefined` or unknown tones fall back to neutral. */
export function toneClasses(tone: PluginUiTone | undefined): string {
  switch (tone) {
    case "info":
      return `bg-status-unread/15 ${toneText(tone)}`;
    case "success":
      return `bg-status-running/15 ${toneText(tone)}`;
    case "warn":
      return `bg-status-waiting/15 ${toneText(tone)}`;
    case "danger":
      return `bg-status-error/15 ${toneText(tone)}`;
    default:
      // Text takes the secondary role: the raw idle hue is not contrast-lifted.
      return "bg-status-idle/15 text-text-secondary";
  }
}

/** A chip's tone: its tint over an opaque page base, so its text reads as on the page whatever the chip sits on. */
export function chipToneClasses(tone: PluginUiTone | undefined): string {
  const base = "bg-surface-900 bg-linear-to-r";
  switch (tone) {
    case "info":
      return `${base} from-status-unread/15 to-status-unread/15 ${toneText(tone)}`;
    case "success":
      return `${base} from-status-running/15 to-status-running/15 ${toneText(tone)}`;
    case "warn":
      return `${base} from-status-waiting/15 to-status-waiting/15 ${toneText(tone)}`;
    case "danger":
      return `${base} from-status-error/15 to-status-error/15 ${toneText(tone)}`;
    default:
      return `${base} from-status-idle/15 to-status-idle/15 text-text-secondary`;
  }
}

export function globalEntries(entries: PluginUiEntry[], slot: PluginUiSlot): PluginUiEntry[] {
  return entries.filter((e) => e.slot === slot && e.session_id == null);
}

/** By payload `order` (default 0, lowest first); the sort is stable, so ties keep snapshot order. Sorts in place. */
export function byOrder(entries: PluginUiEntry[]): PluginUiEntry[] {
  const order = (e: PluginUiEntry) => (typeof e.payload.order === "number" ? e.payload.order : 0);
  return entries.sort((a, b) => order(a) - order(b));
}

export const entryKey = (e: PluginUiEntry) => JSON.stringify([e.plugin_id, e.slot, e.id, e.session_id ?? null]);

export function chipEntries(entries: PluginUiEntry[], slot: PluginUiSlot): PluginUiEntry[] {
  return byOrder(globalEntries(entries, slot));
}

/** Also the tearing guard: entries for vanished sessions never match. */
export function sessionEntries(
  entries: PluginUiEntry[],
  slot: PluginUiSlot,
  sessionId: string | undefined,
): PluginUiEntry[] {
  if (!sessionId) return [];
  return entries.filter((e) => e.slot === slot && e.session_id === sessionId);
}

export function payloadStr(entry: PluginUiEntry, key: string): string {
  const v = entry.payload[key];
  return typeof v === "string" ? v : "";
}

export function entryText(entry: PluginUiEntry): string {
  return payloadStr(entry, "text");
}

/** Only `#rgb`/`#rrggbb` becomes lowercase `#rrggbb`, so the value can never carry arbitrary CSS. */
export function validColor(v: unknown): string | undefined {
  if (typeof v !== "string") return undefined;
  const short = /^#([0-9a-f]{3})$/i.exec(v)?.[1];
  if (short) {
    return ("#" + short.replace(/./g, (c) => c + c)).toLowerCase();
  }
  return /^#[0-9a-f]{6}$/i.test(v) ? v.toLowerCase() : undefined;
}

/** Only a validated hex reaches fixed color properties, never a class or raw CSS. */
export function accentStyle(color: unknown, withFill = false): CSSProperties | undefined {
  const c = validColor(color);
  if (!c) return undefined;
  return withFill ? { color: c, backgroundColor: `color-mix(in oklab, ${c} 15%, transparent)` } : { color: c };
}

export function validTone(t: unknown): PluginUiTone | undefined {
  if (t === "info" || t === "success" || t === "warn" || t === "danger" || t === "neutral") {
    return t;
  }
  return undefined;
}

export function entryTone(entry: PluginUiEntry): PluginUiTone | undefined {
  return validTone(entry.payload.tone);
}

export function toneTextClass(tone: PluginUiTone | undefined): string {
  return (
    toneClasses(tone)
      .split(" ")
      .find((c) => c.startsWith("text-")) ?? "text-text-secondary"
  );
}

/** Sessions with any plugin `row-column` entry toned `danger` or `warn`, for the sidebar attention sort and badges. */
export function pluginAttentionSessionIds(entries: PluginUiEntry[]): Set<string> {
  const ids = new Set<string>();
  for (const e of entries) {
    if (e.slot !== "row-column" || e.session_id == null) continue;
    const tone = entryTone(e);
    if (tone === "danger" || tone === "warn") ids.add(e.session_id);
  }
  return ids;
}

// `sort-key` and `filter-facet` are global entries referencing a per-session `row-column` by id; sorting and filtering run client-side.

/** Matches the host's untagged `SortValue`. */
export type PluginSortValue = number | string;

export function entrySortValue(entry: PluginUiEntry): PluginSortValue | undefined {
  const v = entry.payload.sort_value;
  if (typeof v === "number" && Number.isFinite(v)) return v;
  if (typeof v === "string") return v;
  return undefined;
}

export function entryFilterValues(entry: PluginUiEntry): string[] {
  const v = entry.payload.filter_values;
  return Array.isArray(v) ? v.filter((x): x is string => typeof x === "string") : [];
}

/** Missing values sink in both directions; numbers sort before strings when mixed. */
export function compareSortValues(
  a: PluginSortValue | undefined,
  b: PluginSortValue | undefined,
  direction: "asc" | "desc",
): number {
  if (a === undefined && b === undefined) return 0;
  if (a === undefined) return 1;
  if (b === undefined) return -1;
  let cmp: number;
  if (typeof a === "number" && typeof b === "number") cmp = a < b ? -1 : a > b ? 1 : 0;
  else if (typeof a === "string" && typeof b === "string") cmp = a.localeCompare(b);
  else cmp = typeof a === "number" ? -1 : 1;
  return direction === "desc" ? -cmp : cmp;
}

export interface SessionRecordLink {
  key: string;
  url: string;
  provider: string;
  label: string;
}

/** Links carried by a Session's `row-badge` and `row-column` entries, in snapshot order and deduplicated by href. */
export function sessionRecordLinks(entries: PluginUiEntry[], sessionId: string | undefined): SessionRecordLink[] {
  if (!sessionId) return [];
  const out: SessionRecordLink[] = [];
  const seen = new Set<string>();
  const push = (entry: PluginUiEntry, itemKey: string, href: unknown, label: unknown) => {
    if (typeof href !== "string" || !isAllowedHref(href) || seen.has(href)) return;
    seen.add(href);
    const provider = (entry.plugin_name ?? "").trim() || entry.plugin_id;
    const text = typeof label === "string" ? label.trim() : "";
    // `itemKey` stays stable when the item's href changes, so a live republish
    // does not unmount a focused menu link.
    out.push({ key: `${entry.plugin_id}:${entry.slot}:${entry.id}:${itemKey}`, url: href, provider, label: text });
  };
  for (const entry of entries) {
    if (entry.session_id !== sessionId || (entry.slot !== "row-badge" && entry.slot !== "row-column")) continue;
    const items = Array.isArray(entry.payload.items) ? entry.payload.items : null;
    if (items) {
      items.forEach((raw, index) => {
        if (!raw || typeof raw !== "object") return;
        const item = raw as Record<string, unknown>;
        push(entry, String(index), item.href, item.tooltip ?? item.text);
      });
    }
    // Only fall back to the top-level `href` when there is no `items` array at
    // all. When `items` is present (including `[]`), it replaces the top-level
    // fields per the Plugin API contract.
    if (items === null) push(entry, "top", entry.payload.href, entry.payload.tooltip ?? entry.payload.text);
  }
  return out;
}

/** The text of a record link's menu item, shared by the row menu and a phone's ⋯. */
export function recordLinkLabel({ label, provider }: SessionRecordLink): string {
  return `${label ? `Open ${label} in ${provider}` : `Open in ${provider}`} ↗`;
}

export interface PluginSortSpec {
  pluginId: string;
  entryId: string;
  label: string;
  column: string;
  direction: "asc" | "desc";
}

/** Entries missing a label or column are skipped; direction defaults to ascending. */
export function pluginSortSpecs(entries: PluginUiEntry[]): PluginSortSpec[] {
  const out: PluginSortSpec[] = [];
  for (const e of entries) {
    if (e.slot !== "sort-key" || e.session_id != null) continue;
    const label = payloadStr(e, "label");
    const column = payloadStr(e, "column");
    if (!label || !column) continue;
    out.push({
      pluginId: e.plugin_id,
      entryId: e.id,
      label,
      column,
      direction: e.payload.direction === "desc" ? "desc" : "asc",
    });
  }
  return out;
}

export interface PluginFacetSpec {
  pluginId: string;
  entryId: string;
  label: string;
  column: string;
  options: { value: string; label: string; tone: PluginUiTone | undefined }[];
}

/** Entries missing a label or column, and options missing a value, are skipped. */
export function pluginFacetSpecs(entries: PluginUiEntry[]): PluginFacetSpec[] {
  const out: PluginFacetSpec[] = [];
  for (const e of entries) {
    if (e.slot !== "filter-facet" || e.session_id != null) continue;
    const label = payloadStr(e, "label");
    const column = payloadStr(e, "column");
    if (!label || !column) continue;
    const raw = Array.isArray(e.payload.options) ? e.payload.options : [];
    const options = raw
      .filter((o): o is Record<string, unknown> => typeof o === "object" && o !== null && !Array.isArray(o))
      .map((o) => ({
        value: typeof o.value === "string" ? o.value : "",
        label: typeof o.label === "string" && o.label ? o.label : typeof o.value === "string" ? o.value : "",
        tone: validTone(o.tone),
      }))
      .filter((o) => o.value !== "");
    out.push({ pluginId: e.plugin_id, entryId: e.id, label, column, options });
  }
  return out;
}

/** Sessions without a comparable scalar are omitted and sink. */
export function buildSortValueMap(
  entries: PluginUiEntry[],
  pluginId: string,
  column: string,
): Map<string, PluginSortValue> {
  const map = new Map<string, PluginSortValue>();
  for (const e of entries) {
    if (e.slot !== "row-column" || e.plugin_id !== pluginId || e.id !== column || e.session_id == null) continue;
    const v = entrySortValue(e);
    if (v !== undefined) map.set(e.session_id, v);
  }
  return map;
}

export interface ActiveFacet {
  pluginId: string;
  column: string;
  values: Set<string>;
}

/** Each session's filter values per plugin column, keyed by `facetValueKey`. */
export type FacetValueIndex = ReadonlyMap<string, readonly string[]>;

const facetValueKey = (pluginId: string, column: string, sessionId: string) =>
  `${pluginId}\u0000${column}\u0000${sessionId}`;

/** One walk over the entries; a session's first row-column entry for a column wins. */
export function facetValueIndex(entries: PluginUiEntry[]): FacetValueIndex {
  const index = new Map<string, string[]>();
  for (const e of entries) {
    if (e.slot !== "row-column" || e.session_id == null) continue;
    const key = facetValueKey(e.plugin_id, e.id, e.session_id);
    if (!index.has(key)) index.set(key, entryFilterValues(e));
  }
  return index;
}

/** AND across facets, OR within one; a session without the column fails that facet. */
export function sessionMatchesFacets(index: FacetValueIndex, sessionId: string, active: ActiveFacet[]): boolean {
  return active.every((f) => {
    const values = index.get(facetValueKey(f.pluginId, f.column, sessionId));
    return values !== undefined && values.some((v) => f.values.has(v));
  });
}

/** How many of `sessionIds` carry each value of one plugin column, a session counted once per value. */
export function tallyFacetValues(
  index: FacetValueIndex,
  pluginId: string,
  column: string,
  sessionIds: readonly string[],
): Map<string, number> {
  const counts = new Map<string, number>();
  for (const id of sessionIds) {
    for (const v of new Set(index.get(facetValueKey(pluginId, column, id)))) counts.set(v, (counts.get(v) ?? 0) + 1);
  }
  return counts;
}
