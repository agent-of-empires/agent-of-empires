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

const page = (id: string, over: Partial<api.PluginPage> = {}) =>
  ({ plugin_id: "acme", id, title: id, url: `/pages/${id}`, search: true, ...over }) as api.PluginPage;
const pages = [
  page("notes", { search_worker: "1" }),
  page("wiki"),
  page("off", { hidden: true }),
  page("plain", { search: false }),
];
const found: api.PluginSearchResults = { total: 1, results: [{ title: "Cache", link: "n.1" }] };
const pause = () => act(() => vi.advanceTimersByTimeAsync(200));

/** The search for `query`, which only the notes answer. */
function search(query: string) {
  const spy = vi
    .spyOn(api, "searchPluginPage")
    .mockImplementation((url) => Promise.resolve(url === "/pages/notes" ? found : null));
  const { result, rerender } = renderHook(
    ({ query, pages }: { query: string; pages: api.PluginPage[] }) => usePluginSearch(query, pages),
    { initialProps: { query, pages } },
  );
  const answers = () => result.current.answers.map(({ page, found, stale }) => [page.id, found, stale]);
  return { spy, result, rerender, answers };
}

it("asks each listed page with a search, and tells an answer to an earlier text apart", async () => {
  const { spy, result, rerender, answers } = search("c");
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
  expect(answers()).toEqual([
    ["notes", found, false],
    ["wiki", null, false],
  ]);

  rerender({ query: "zebra", pages });
  expect(answers()).toEqual([["notes", found, true]]);
  expect(result.current.loading).toBe(true);
  rerender({ query: "", pages });
  rerender({ query: "zebra", pages });
  expect(result.current).toEqual({ answers: [], loading: true });
});

it("takes no result of a worker that is gone and asks the next one the same text, but not when a poll repeats the pages", async () => {
  const { spy, result, rerender, answers } = search("cache");
  await pause();
  rerender({ query: "cache", pages: pages.map((page) => ({ ...page })) });
  await pause();
  expect(spy).toHaveBeenCalledTimes(2);

  // The worker goes, and then the next one is ready.
  for (const search_worker of [undefined, "2"]) {
    rerender({ query: "cache", pages: [page("notes", { search_worker }), page("wiki")] });
    expect(answers()).toEqual([
      ["notes", found, true],
      ["wiki", null, false],
    ]);
    expect(result.current.loading).toBe(true);
    await pause();
    expect(answers()[0]).toEqual(["notes", found, false]);
  }
  rerender({ query: "cache", pages: [page("wiki")] });
  expect(answers()).toEqual([["wiki", null, false]]);
});
