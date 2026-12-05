import { useCallback, useMemo, useState } from "react";
import type { Workspace } from "../../lib/types";
import {
  type ActiveFacet,
  type PluginFacetSpec,
  facetValueIndex,
  pluginFacetSpecs,
  sessionMatchesFacets,
  tallyFacetValues,
} from "../../lib/pluginUi";
import type { usePluginUiEntries } from "../../lib/pluginUiContext";

type Session = Workspace["sessions"][number];

const facetKey = (pluginId: string, entryId: string) => `${pluginId}\u0000${entryId}`;

/** Ephemeral plugin facet selection; a selection for a facet missing from the snapshot is ignored, not dropped. */
export function useFacetFilter(entries: ReturnType<typeof usePluginUiEntries>) {
  const facetSpecs = useMemo(() => pluginFacetSpecs(entries), [entries]);
  const index = useMemo(() => facetValueIndex(entries), [entries]);
  const [selection, setSelection] = useState<Map<string, Set<string>>>(new Map());

  const toggleValue = useCallback((pluginId: string, entryId: string, value: string) => {
    const key = facetKey(pluginId, entryId);
    setSelection((prev) => {
      const next = new Map(prev);
      const values = new Set(next.get(key));
      if (values.has(value)) values.delete(value);
      else values.add(value);
      if (values.size === 0) next.delete(key);
      else next.set(key, values);
      return next;
    });
  }, []);

  const clearFacets = useCallback(() => setSelection(new Map()), []);

  const activeFacets = useMemo<ActiveFacet[]>(
    () =>
      facetSpecs.flatMap((f) => {
        const values = selection.get(facetKey(f.pluginId, f.entryId));
        return values && values.size > 0 ? [{ pluginId: f.pluginId, column: f.column, values }] : [];
      }),
    [facetSpecs, selection],
  );

  /** Null while no facet is on, so it adds no Session test. */
  const sessionTest = useMemo(
    () => (activeFacets.length === 0 ? null : (s: Session) => sessionMatchesFacets(index, s.id, activeFacets)),
    [activeFacets, index],
  );

  /** How many of `sessionIds` carry each of the facet's values. */
  const tally = useCallback(
    (f: PluginFacetSpec, sessionIds: readonly string[]) => tallyFacetValues(index, f.pluginId, f.column, sessionIds),
    [index],
  );

  const selectedValues = (pluginId: string, entryId: string) => selection.get(facetKey(pluginId, entryId));

  return { facetSpecs, activeFacets, toggleValue, clearFacets, sessionTest, tally, selectedValues };
}
