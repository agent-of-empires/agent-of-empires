import { useEffect, useMemo, useState } from "react";
import { searchPluginPage, type PluginPage, type PluginSearchResults } from "../lib/api";
import { listedPluginPages } from "../lib/pluginPages";

const DEBOUNCE_MS = 200;
const MIN_CHARS = 2;

export interface PluginSearchAnswer {
  page: PluginPage;
  /** Null when the page's plugin gave no answer. */
  found: PluginSearchResults | null;
  /** The answer is to an earlier text or of an earlier worker. */
  stale: boolean;
}

/** What the plugins of pages with a `search` find for `query`. Results stay, as stale, until the page's next answer. A
 *  new worker is asked again. */
export function usePluginSearch(
  query: string,
  pages: PluginPage[] | null,
): { answers: PluginSearchAnswer[]; loading: boolean } {
  const [byPage, setByPage] = useState<Record<string, { asked: string; found: PluginSearchResults | null }>>({});
  const asked = useMemo(() => listedPluginPages(pages).filter((page) => page.search), [pages]);
  const targetOf = (page: PluginPage) => `${page.url} ${page.search_worker ?? ""}`;
  // A poll replaces the page objects, which must not ask again.
  const targets = asked.map(targetOf).join("\n");
  const normalized = query.trim();
  const enabled = normalized.length >= MIN_CHARS && targets !== "";
  if (!enabled && Object.keys(byPage).length > 0) setByPage({});

  useEffect(() => {
    if (!enabled) return;
    const controller = new AbortController();
    const timer = setTimeout(() => {
      for (const target of targets.split("\n")) {
        const url = target.split(" ")[0]!;
        void searchPluginPage(url, normalized, controller.signal).then((found) => {
          if (controller.signal.aborted) return;
          setByPage((prev) => ({ ...prev, [url]: { asked: `${target} ${normalized}`, found } }));
        });
      }
    }, DEBOUNCE_MS);
    return () => {
      clearTimeout(timer);
      controller.abort();
    };
  }, [normalized, enabled, targets]);

  if (!enabled) return { answers: [], loading: false };
  const isStale = (page: PluginPage) => byPage[page.url]?.asked !== `${targetOf(page)} ${normalized}`;
  return {
    answers: asked.flatMap((page) => {
      const answer = byPage[page.url];
      const stale = isStale(page);
      return !answer || (stale && !answer.found) ? [] : [{ page, found: answer.found, stale }];
    }),
    loading: asked.some(isStale),
  };
}
