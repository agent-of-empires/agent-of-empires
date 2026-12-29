import { useEffect, useState } from "react";
import { searchConversations, type ConversationSearchHit } from "../lib/api";

const DEBOUNCE_MS = 200;
const MIN_CHARS = 2;

interface SearchState {
  query: string;
  results: ConversationSearchHit[];
}

interface SearchResult {
  results: ConversationSearchHit[];
  /** From the first key on, so the pause before the request counts too. */
  loading: boolean;
}

export function useConversationSearch(query: string): SearchResult {
  const [state, setState] = useState<SearchState>({ query: "", results: [] });
  const normalized = query.trim();
  const enabled = normalized.length >= MIN_CHARS;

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
  const answered = state.query === normalized;
  return { results: answered ? state.results : [], loading: !answered };
}
