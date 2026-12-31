/* eslint-disable react-refresh/only-export-components */
// One plugin UI-state poll shared by the whole dashboard.

import { createContext, useContext, useMemo, useState, type ReactNode } from "react";
import { usePluginUiState } from "../hooks/usePluginUiState";
import { fetchPluginUiState, type PluginPage, type PluginUiEntry, type PluginUiState } from "./api";
import { pluginAttentionSessionIds } from "./pluginUi";

// Separate contexts so poll-driven flag and revision changes don't re-render every entry consumer.
const PluginUiEntriesContext = createContext<PluginUiEntry[]>([]);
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

export function PluginUiProvider({ children }: { children: ReactNode }) {
  const { entries, revisions, generation, registryRevision, configRevision, pages, isRefreshing, poke, read } =
    usePluginUiState();
  const attention = useStableAttention(entries);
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
                      <PluginUiPagesContext.Provider value={pages}>{children}</PluginUiPagesContext.Provider>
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
