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

/** What the plugins of pages with a `search` find for `query`. Results stay, as stale, until the page's next answer. */
export function usePluginSearch(
  query: string,
  pages: PluginPage[] | null,
): { answers: PluginSearchAnswer[]; loading: boolean } {
  const [byUrl, setByUrl] = useState<Record<string, { query: string; found: PluginSearchResults | null }>>({});
  const asked = useMemo(() => listedPluginPages(pages).filter((page) => page.search), [pages]);
  // A poll replaces the page objects, which must not ask again.
  const urls = asked.map((page) => page.url).join("\n");
  const normalized = query.trim();
  const enabled = normalized.length >= MIN_CHARS && urls !== "";
  if (!enabled && Object.keys(byUrl).length > 0) setByUrl({});

  useEffect(() => {
    if (!enabled) return;
    const controller = new AbortController();
    const timer = setTimeout(() => {
      for (const url of urls.split("\n")) {
        void searchPluginPage(url, normalized, controller.signal).then((found) => {
          if (!controller.signal.aborted) setByUrl((prev) => ({ ...prev, [url]: { query: normalized, found } }));
        });
      }
    }, DEBOUNCE_MS);
    return () => {
      clearTimeout(timer);
      controller.abort();
    };
  }, [normalized, enabled, urls]);

  if (!enabled) return { answers: [], loading: false };
  return {
    answers: asked.flatMap((page) => {
      const answer = byUrl[page.url];
      if (!answer) return [];
      const stale = answer.query !== normalized;
      return stale && !answer.found ? [] : [{ page, found: answer.found, stale }];
    }),
    loading: asked.some((page) => byUrl[page.url]?.query !== normalized),
  };
}
