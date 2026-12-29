import { useEffect, useState } from "react";
import { searchConversations, type ConversationSearchHit } from "../lib/api";

const DEBOUNCE_MS = 200;
const MIN_CHARS = 2;

interface SearchState {
  query: string;
  /** Null until this search is answered. */
  results: ConversationSearchHit[] | null;
}

interface SearchResult {
  results: ConversationSearchHit[];
  /** From the first key on, so the pause before the request counts too. */
  loading: boolean;
}

export function useConversationSearch(query: string): SearchResult {
  const normalized = query.trim();
  const [state, setState] = useState<SearchState>({ query: normalized, results: null });
  const enabled = normalized.length >= MIN_CHARS;
  // Every change starts a new search, also one back to an earlier text.
  if (state.query !== normalized) setState({ query: normalized, results: null });

  useEffect(() => {
    if (!enabled) return;
    const controller = new AbortController();
    const timer = setTimeout(() => {
      void searchConversations(normalized, controller.signal).then((results) => {
        if (controller.signal.aborted) return;
        setState({ query: normalized, results });
      });
    }, DEBOUNCE_MS);

    return () => {
      clearTimeout(timer);
      controller.abort();
    };
  }, [normalized, enabled]);

  if (!enabled) return { results: [], loading: false };
  return { results: state.results ?? [], loading: state.results === null };
}
