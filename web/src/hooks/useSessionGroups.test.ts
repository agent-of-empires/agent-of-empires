// @vitest-environment jsdom

import { act, renderHook } from "@testing-library/react";
import { beforeEach, expect, it, vi } from "vitest";
import { initWebUiSync } from "../lib/webUiSync";
import { useNestedSidebarGroups } from "./useNestedSidebarGroups";
import { useSessionGroups } from "./useSessionGroups";

const patchWebUiState = vi.hoisted(() => vi.fn());
vi.mock("../lib/api", async (real) => ({ ...(await real<object>()), patchWebUiState }));

beforeEach(() => localStorage.clear());

const nestedKey = (path: string) => `aoe-nested-group-collapsed-%2Frepo::${encodeURIComponent(path)}`;
const stored = ["aoe-group-collapsed-a", "aoe-group-collapsed-a/b", "aoe-group-collapsed-ab", nestedKey("a/b")];

it.each([
  // c/x is a gone Group's flag, left where the rename lands.
  ["a renamed Group stays collapsed under its new path, its collapsed children too, and its old keys go", false, []],
  ["a profile that refused keeps the old flags", true, stored],
])("%s", (_n, keepOld, kept) => {
  for (const key of [...stored, "aoe-group-collapsed-c/x"]) localStorage.setItem(key, "1");
  const flat = renderHook(() => useSessionGroups([], () => 0));
  const nested = renderHook(() => useNestedSidebarGroups([], () => 0));
  act(() => {
    flat.result.current.moveGroupCollapsed("a", "c", { keepOld, clearNew: true });
    nested.result.current.moveSubgroupCollapsed("a", "c", { keepOld, clearNew: true });
  });
  const moved = ["aoe-group-collapsed-c", "aoe-group-collapsed-c/b", nestedKey("c/b")];
  expect(Object.keys(localStorage).sort()).toEqual([...new Set(["aoe-group-collapsed-ab", ...moved, ...kept])].sort());
});

it("sends a fold move to the Daemon at once, so a reload straight after keeps it", () => {
  initWebUiSync();
  localStorage.setItem("aoe-group-collapsed-a", "1");
  const flat = renderHook(() => useSessionGroups([], () => 0));
  act(() => flat.result.current.moveGroupCollapsed("a", "c", { keepOld: false, clearNew: true }));
  expect(patchWebUiState).toHaveBeenCalledWith(
    expect.objectContaining({ "aoe-group-collapsed-c": "1", "aoe-group-collapsed-a": null }),
  );
});
