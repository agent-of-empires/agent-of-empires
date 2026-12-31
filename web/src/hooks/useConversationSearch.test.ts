// @vitest-environment jsdom

import { renderHook, act } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { useConversationSearch } from "./useConversationSearch";
import * as api from "../lib/api";

beforeEach(() => {
  vi.useFakeTimers();
});

afterEach(() => {
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe("useConversationSearch", () => {
  it("drops a stale response when the query changes", async () => {
    let resolveFirst: (v: api.ConversationSearchHit[]) => void = () => {};
    const spy = vi
      .spyOn(api, "searchConversations")
      .mockImplementationOnce(() => new Promise((res) => (resolveFirst = res)))
      .mockResolvedValueOnce([{ session_id: "s2", seq: 1, kind: "user", snippet: "second", match_count: 1 }]);

    const { result, rerender } = renderHook(({ q }) => useConversationSearch(q), {
      initialProps: { q: "first" },
    });
    // The palette must not say "nothing" during the pause before the request.
    expect(result.current.loading).toBe(true);
    await act(async () => {
      vi.advanceTimersByTime(250);
      await Promise.resolve();
    });

    rerender({ q: "second" });
    await act(async () => {
      vi.advanceTimersByTime(250);
      await Promise.resolve();
    });

    await act(async () => {
      resolveFirst([{ session_id: "s1", seq: 9, kind: "agent", snippet: "first", match_count: 1 }]);
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(spy).toHaveBeenCalledTimes(2);
    expect(result.current.loading).toBe(false);
    expect(result.current.results).toEqual([
      { session_id: "s2", seq: 1, kind: "user", snippet: "second", match_count: 1 },
    ]);

    // The same text again is a new search, not the old answer.
    rerender({ q: "" });
    rerender({ q: "second" });
    expect(result.current).toEqual({ results: [], loading: true });
  });
});
