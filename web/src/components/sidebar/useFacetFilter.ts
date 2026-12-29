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

/** Plugin facet selection, `saved` at first; a selection for a facet missing from the snapshot is ignored, not
 *  dropped. */
export function useFacetFilter(entries: ReturnType<typeof usePluginUiEntries>, saved?: Map<string, Set<string>>) {
  const facetSpecs = useMemo(() => pluginFacetSpecs(entries), [entries]);
  const index = useMemo(() => facetValueIndex(entries), [entries]);
  const [selection, setSelection] = useState(saved ?? new Map<string, Set<string>>());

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

  /** Drops the values that a facet of the snapshot doesn't offer. */
  const dropGone = () => {
    const next = new Map(selection);
    for (const f of facetSpecs) {
      const key = facetKey(f.pluginId, f.entryId);
      const values = f.options.map((o) => o.value).filter((v) => selection.get(key)?.has(v));
      if (values.length > 0) next.set(key, new Set(values));
      else next.delete(key);
    }
    setSelection(next);
  };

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

  return {
    selection,
    facetSpecs,
    activeFacets,
    toggleValue,
    clearFacets,
    dropGone,
    sessionTest,
    tally,
    selectedValues,
  };
}
