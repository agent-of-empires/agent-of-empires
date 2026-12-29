import { useEffect, useMemo, useState } from "react";
import { searchPluginPage, type PluginPage, type PluginSearchResults } from "../lib/api";
import { listedPluginPages } from "../lib/pluginPages";

const DEBOUNCE_MS = 200;
const MIN_CHARS = 2;

export interface PluginSearchAnswer {
  page: PluginPage;
  /** Null when the page's plugin gave no answer. */
  found: PluginSearchResults | null;
  /** The answer is to an earlier text. */
  stale: boolean;
}

/** What the plugins of pages with a `search` find for `query`. Results stay, as stale, until the page's next answer, but
 *  go when `revision` changes: the Daemon's plugins are then others, also when a page kept its address. */
export function usePluginSearch(
  query: string,
  pages: PluginPage[] | null,
  revision: string,
): { answers: PluginSearchAnswer[]; loading: boolean } {
  const [byPage, setByPage] = useState<Record<string, { query: string; found: PluginSearchResults | null }>>({});
  const asked = useMemo(() => listedPluginPages(pages).filter((page) => page.search), [pages]);
  const keyOf = (page: PluginPage) => `${page.url} ${revision}`;
  // A poll replaces the page objects, which must not ask again.
  const keys = asked.map(keyOf).join("\n");
  const normalized = query.trim();
  const enabled = normalized.length >= MIN_CHARS && keys !== "";
  if (!enabled && Object.keys(byPage).length > 0) setByPage({});

  useEffect(() => {
    if (!enabled) return;
    const controller = new AbortController();
    const timer = setTimeout(() => {
      for (const key of keys.split("\n")) {
        void searchPluginPage(key.split(" ")[0]!, normalized, controller.signal).then((found) => {
          if (!controller.signal.aborted) setByPage((prev) => ({ ...prev, [key]: { query: normalized, found } }));
        });
      }
    }, DEBOUNCE_MS);
    return () => {
      clearTimeout(timer);
      controller.abort();
    };
  }, [normalized, enabled, keys]);

  if (!enabled) return { answers: [], loading: false };
  return {
    answers: asked.flatMap((page) => {
      const answer = byPage[keyOf(page)];
      if (!answer) return [];
      const stale = answer.query !== normalized;
      return stale && !answer.found ? [] : [{ page, found: answer.found, stale }];
    }),
    loading: asked.some((page) => byPage[keyOf(page)]?.query !== normalized),
  };
}
