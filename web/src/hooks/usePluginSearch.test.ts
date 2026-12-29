// @vitest-environment jsdom

import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

import { usePluginSearch } from "./usePluginSearch";
import * as api from "../lib/api";

beforeEach(() => {
  vi.useFakeTimers();
});

afterEach(() => {
  vi.restoreAllMocks();
  vi.useRealTimers();
});

it("asks each listed page with a search, and tells an answer to an earlier text apart", async () => {
  const page = (id: string, over: Partial<api.PluginPage> = {}) =>
    ({ plugin_id: "acme", id, title: id, url: `/pages/${id}`, search: true, ...over }) as api.PluginPage;
  const pages = [page("notes"), page("wiki"), page("off", { hidden: true }), page("plain", { search: false })];
  const found: api.PluginSearchResults = { total: 1, direct: false, results: [{ title: "Cache", link: "n.1" }] };
  const spy = vi
    .spyOn(api, "searchPluginPage")
    .mockImplementation((url) => Promise.resolve(url === "/pages/notes" ? found : null));
  const { result, rerender } = renderHook(({ query, pages }) => usePluginSearch(query, pages), {
    initialProps: { query: "c", pages },
  });
  const pause = () => act(() => vi.advanceTimersByTimeAsync(200));
  await pause();
  expect(spy).not.toHaveBeenCalled();

  rerender({ query: " cache ", pages });
  expect(result.current).toEqual({ answers: [], loading: true });
  await pause();
  expect(spy.mock.calls.map(([url, query]) => [url, query])).toEqual([
    ["/pages/notes", "cache"],
    ["/pages/wiki", "cache"],
  ]);
  expect(result.current.loading).toBe(false);
  const answers = () => result.current.answers.map(({ page, found, stale }) => [page.id, found, stale]);
  expect(answers()).toEqual([
    ["notes", found, false],
    ["wiki", null, false],
  ]);

  // A poll replaces the pages; that asks nothing again.
  rerender({ query: "cache", pages: pages.map((page) => ({ ...page })) });
  await pause();
  expect(spy).toHaveBeenCalledTimes(2);

  // An update replaces a page at its address; the old page's answer goes.
  const updated = pages.map((p) => (p.id === "notes" ? { ...p, revision: "2" } : p));
  rerender({ query: "cache", pages: updated });
  expect(answers()).toEqual([["wiki", null, false]]);
  expect(result.current.loading).toBe(true);
  await pause();
  expect(answers()[0]).toEqual(["notes", found, false]);
  rerender({ query: "cache", pages });

  rerender({ query: "zebra", pages });
  expect(answers()).toEqual([["notes", found, true]]);
  expect(result.current.loading).toBe(true);
  rerender({ query: "", pages });
  rerender({ query: "zebra", pages });
  expect(result.current).toEqual({ answers: [], loading: true });
});
