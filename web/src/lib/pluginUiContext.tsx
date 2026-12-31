/* eslint-disable react-refresh/only-export-components */
// One plugin UI-state poll shared by the whole dashboard.

import {
  createContext,
  useContext,
  useLayoutEffect,
  useMemo,
  useState,
  useSyncExternalStore,
  type ReactNode,
} from "react";
import { usePluginUiState } from "../hooks/usePluginUiState";
import { fetchPluginUiState, type PluginPage, type PluginUiEntry, type PluginUiState } from "./api";
import { entrySortValue, pluginAttentionSessionIds, sessionEntries } from "./pluginUi";

// Separate contexts so poll-driven flag and revision changes don't re-render every entry consumer.
const PluginUiEntriesContext = createContext<PluginUiEntry[]>([]);
const PluginPageCountEntriesContext = createContext<PluginUiEntry[]>([]);
const PluginUiPluginIdsKeyContext = createContext("");
interface ProjectedEntriesStore {
  getEntries: () => PluginUiEntry[];
  subscribe: (listener: () => void) => () => void;
  publish: (entries: PluginUiEntry[]) => void;
}
const PluginProjectedEntriesContext = createContext<ProjectedEntriesStore | null>(null);
const PluginUiAttentionContext = createContext<ReadonlySet<string>>(new Set());
const PluginUiRefreshingContext = createContext(false);
const PluginUiRevisionsContext = createContext<Record<string, Record<string, number>>>({});
const PluginUiGenerationContext = createContext(0);
const PluginUiRegistryRevisionContext = createContext(0);
const PluginUiConfigRevisionContext = createContext(0);
const PluginUiPokeContext = createContext<() => void>(() => {});
const PluginUiReadContext = createContext<() => Promise<PluginUiState | null>>(() => fetchPluginUiState());
const PluginUiPagesContext = createContext<PluginPage[] | null>(null);

/** A change to any entry delivers fresh entries, so keep the previous set while its members are unchanged to spare dependents the recompute. */
function useStableAttention(entries: PluginUiEntry[]): ReadonlySet<string> {
  const next = useMemo(() => pluginAttentionSessionIds(entries), [entries]);
  const [stable, setStable] = useState(next);
  const same = next.size === stable.size && [...next].every((id) => stable.has(id));
  if (!same) setStable(next);
  return same ? stable : next;
}

/** Only scalar presentation fields reach the shell; body payloads stay with the pane body. */
function paneEntries(entries: PluginUiEntry[], sessionId: string | null): PluginUiEntry[] {
  return sessionEntries(entries, "pane", sessionId ?? undefined).map((entry) => ({
    plugin_id: entry.plugin_id,
    slot: entry.slot,
    id: entry.id,
    session_id: entry.session_id,
    payload: {
      title: typeof entry.payload.title === "string" ? entry.payload.title : undefined,
      icon: typeof entry.payload.icon === "string" ? entry.payload.icon : undefined,
      default_location: entry.payload.default_location === "bottom" ? "bottom" : "right",
    },
  }));
}

function sidebarSortEntries(
  entries: PluginUiEntry[],
  selected: { pluginId: string; entryId: string } | null,
): PluginUiEntry[] {
  if (!selected) return [];
  // Match pluginSortSpecs' first valid global declaration before subscribing to its column values.
  const declaration = entries.find(
    (entry) =>
      entry.slot === "sort-key" &&
      entry.session_id == null &&
      entry.plugin_id === selected.pluginId &&
      entry.id === selected.entryId &&
      typeof entry.payload.label === "string" &&
      entry.payload.label.length > 0 &&
      typeof entry.payload.column === "string" &&
      entry.payload.column.length > 0,
  );
  if (!declaration) return [];
  return [
    declaration,
    ...entries.filter(
      (entry) =>
        entry.slot === "row-column" &&
        entry.plugin_id === selected.pluginId &&
        entry.id === declaration.payload.column &&
        entry.session_id != null,
    ),
  ].map((entry) => ({
    plugin_id: entry.plugin_id,
    slot: entry.slot,
    id: entry.id,
    session_id: entry.session_id,
    payload:
      entry.slot === "sort-key"
        ? {
            label: typeof entry.payload.label === "string" ? entry.payload.label : undefined,
            column: typeof entry.payload.column === "string" ? entry.payload.column : undefined,
            direction: entry.payload.direction === "desc" ? "desc" : "asc",
          }
        : { sort_value: entrySortValue(entry) },
  }));
}

/** Projections have fixed scalar payload fields, so body objects never need comparing. */
function sameProjectedEntries(next: PluginUiEntry[], previous: PluginUiEntry[]): boolean {
  return (
    next.length === previous.length &&
    next.every((entry, i) => {
      const before = previous[i]!;
      if (
        entry.plugin_id !== before.plugin_id ||
        entry.slot !== before.slot ||
        entry.id !== before.id ||
        entry.session_id !== before.session_id
      )
        return false;
      for (const key in entry.payload) {
        if (!Object.is(entry.payload[key], before.payload[key])) return false;
      }
      return true;
    })
  );
}

function projectedEntriesStore(initial: PluginUiEntry[]): ProjectedEntriesStore {
  let entries = initial;
  const listeners = new Set<() => void>();
  return {
    getEntries: () => entries,
    subscribe: (listener) => {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    publish: (next) => {
      if (next === entries) return;
      entries = next;
      listeners.forEach((listener) => listener());
    },
  };
}

function projectedSelection(
  store: ProjectedEntriesStore | null,
  project: (entries: PluginUiEntry[]) => PluginUiEntry[],
) {
  let source: PluginUiEntry[] | undefined;
  let snapshot: PluginUiEntry[] = [];
  return {
    subscribe: store?.subscribe ?? (() => () => {}),
    getSnapshot: () => {
      const entries = store?.getEntries();
      if (entries !== source) {
        source = entries;
        const next = project(entries ?? []);
        if (!sameProjectedEntries(next, snapshot)) snapshot = next;
      }
      return snapshot;
    },
  };
}

function useProjectedEntries(project: (entries: PluginUiEntry[]) => PluginUiEntry[]): PluginUiEntry[] {
  const store = useContext(PluginProjectedEntriesContext);
  const selection = useMemo(() => projectedSelection(store, project), [store, project]);
  return useSyncExternalStore(selection.subscribe, selection.getSnapshot, selection.getSnapshot);
}

function useStablePageCountEntries(entries: PluginUiEntry[]): PluginUiEntry[] {
  const next = useMemo(() => entries.filter((entry) => entry.slot === "page"), [entries]);
  const [stable, setStable] = useState(next);
  // Mixed snapshots can replace entry objects. Only the reserved page count state matters here.
  const same = useMemo(
    () =>
      next === stable ||
      (next.length === stable.length &&
        next.every((entry, i) => {
          const previous = stable[i]!;
          return (
            entry === previous ||
            (entry.plugin_id === previous.plugin_id &&
              entry.id === previous.id &&
              (entry.payload.aoe === previous.payload.aoe ||
                JSON.stringify(entry.payload.aoe) === JSON.stringify(previous.payload.aoe)))
          );
        })),
    [next, stable],
  );
  if (!same) setStable(next);
  return same ? stable : next;
}

function pluginIdsKey(entries: PluginUiEntry[]): string {
  const ids = new Set<string>();
  for (const entry of entries) ids.add(entry.plugin_id);
  return [...ids].sort().join("\u0000");
}

export function PluginUiProvider({ children }: { children: ReactNode }) {
  const { entries, revisions, generation, registryRevision, configRevision, pages, isRefreshing, poke, read } =
    usePluginUiState();
  const attention = useStableAttention(entries);
  const [projectedStore] = useState(() => projectedEntriesStore(entries));
  useLayoutEffect(() => projectedStore.publish(entries), [projectedStore, entries]);
  const pageCountEntries = useStablePageCountEntries(entries);
  const idsKey = useMemo(() => pluginIdsKey(entries), [entries]);
  return (
    <PluginUiEntriesContext.Provider value={entries}>
      <PluginUiAttentionContext.Provider value={attention}>
        <PluginUiRevisionsContext.Provider value={revisions}>
          <PluginUiGenerationContext.Provider value={generation}>
            <PluginUiRegistryRevisionContext.Provider value={registryRevision ?? 0}>
              <PluginUiConfigRevisionContext.Provider value={configRevision ?? 0}>
                <PluginUiPokeContext.Provider value={poke}>
                  <PluginUiReadContext.Provider value={read}>
                    <PluginUiRefreshingContext.Provider value={isRefreshing}>
                      <PluginUiPagesContext.Provider value={pages}>
                        <PluginProjectedEntriesContext.Provider value={projectedStore}>
                          <PluginPageCountEntriesContext.Provider value={pageCountEntries}>
                            <PluginUiPluginIdsKeyContext.Provider value={idsKey}>
                              {children}
                            </PluginUiPluginIdsKeyContext.Provider>
                          </PluginPageCountEntriesContext.Provider>
                        </PluginProjectedEntriesContext.Provider>
                      </PluginUiPagesContext.Provider>
                    </PluginUiRefreshingContext.Provider>
                  </PluginUiReadContext.Provider>
                </PluginUiPokeContext.Provider>
              </PluginUiConfigRevisionContext.Provider>
            </PluginUiRegistryRevisionContext.Provider>
          </PluginUiGenerationContext.Provider>
        </PluginUiRevisionsContext.Provider>
      </PluginUiAttentionContext.Provider>
    </PluginUiEntriesContext.Provider>
  );
}

/** Filter with the selectors in `pluginUi.ts`. */
export function usePluginUiEntries(): PluginUiEntry[] {
  return useContext(PluginUiEntriesContext);
}

/** Page entries for the count helpers only; fields outside `payload.aoe` may be stale. */
export function usePluginPageCountEntries(): PluginUiEntry[] {
  return useContext(PluginPageCountEntriesContext);
}

/** A scalar key for the set of plugin IDs present in the UI entries. */
export function usePluginUiPluginIdsKey(): string {
  return useContext(PluginUiPluginIdsKeyContext);
}

/** One session's pane identities and chrome, stable across other sessions and body updates. */
export function usePluginPaneEntries(sessionId: string | null): PluginUiEntry[] {
  const project = useMemo(() => (entries: PluginUiEntry[]) => paneEntries(entries, sessionId), [sessionId]);
  return useProjectedEntries(project);
}

/** Only the selected sort declaration and its column's values; inactive sorts subscribe to nothing. */
export function usePluginSidebarSortEntries(selected: { pluginId: string; entryId: string } | null): PluginUiEntry[] {
  const pluginId = selected?.pluginId;
  const entryId = selected?.entryId;
  const project = useMemo(() => {
    const ref = pluginId !== undefined && entryId !== undefined ? { pluginId, entryId } : null;
    return (entries: PluginUiEntry[]) => sidebarSortEntries(entries, ref);
  }, [pluginId, entryId]);
  return useProjectedEntries(project);
}

/** Session ids with a plugin danger/warn `row-column` tone; keeps its identity across polls while the membership is unchanged. */
export function usePluginAttention(): ReadonlySet<string> {
  return useContext(PluginUiAttentionContext);
}

/** True while a background poll runs past the indicator delay. */
export function usePluginUiRefreshing(): boolean {
  return useContext(PluginUiRefreshingContext);
}

/** Per-scope mutation counter; a pane action holds its spinner until it moves off the returned baseline. */
export function usePluginUiRevision(pluginId: string, sessionId?: string): number {
  return useContext(PluginUiRevisionsContext)[pluginId]?.[sessionId ?? ""] ?? 0;
}

/** Moves when the daemon may have been replaced (a poll failed and recovered, or a revision went backwards): revisions are not comparable across it. */
export function usePluginUiGeneration(): number {
  return useContext(PluginUiGenerationContext);
}

/** Changes when the active plugin registry changes, even when no UI entries change. */
export function usePluginUiRegistryRevision(): number {
  return useContext(PluginUiRegistryRevisionContext);
}

/** Changes when the effective configuration changes, even when no UI entries change. */
export function usePluginUiConfigRevision(): number {
  return useContext(PluginUiConfigRevisionContext);
}

/** Poll now and briefly boost the cadence so an action's result shows promptly. */
export function usePluginUiPoke(): () => void {
  return useContext(PluginUiPokeContext);
}

/** Read the state for a plugin page and show it here too, so a count in the sidebar changes with the page. */
export function usePluginUiRead(): () => Promise<PluginUiState | null> {
  return useContext(PluginUiReadContext);
}

/** Pages active plugins declare, `null` before the first poll; keeps its identity across polls while unchanged. */
export function usePluginPages(): PluginPage[] | null {
  return useContext(PluginUiPagesContext);
}
