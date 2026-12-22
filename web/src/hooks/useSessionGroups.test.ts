// @vitest-environment jsdom

import { act, renderHook } from "@testing-library/react";
import { beforeEach, expect, it } from "vitest";
import { useNestedSidebarGroups } from "./useNestedSidebarGroups";
import { useSessionGroups } from "./useSessionGroups";

beforeEach(() => localStorage.clear());

it("a renamed Group stays collapsed under its new path, its collapsed children too, and its old keys go", () => {
  const nestedKey = (path: string) => `aoe-nested-group-collapsed-%2Frepo::${encodeURIComponent(path)}`;
  for (const key of ["aoe-group-collapsed-a", "aoe-group-collapsed-a/b", "aoe-group-collapsed-ab", nestedKey("a/b")])
    localStorage.setItem(key, "1");
  const flat = renderHook(() => useSessionGroups([], () => 0));
  const nested = renderHook(() => useNestedSidebarGroups([], () => 0));
  act(() => {
    flat.result.current.moveGroupCollapsed("a", "c");
    nested.result.current.moveSubgroupCollapsed("a", "c");
  });
  expect(Object.keys(localStorage).sort()).toEqual(
    ["aoe-group-collapsed-ab", "aoe-group-collapsed-c", "aoe-group-collapsed-c/b", nestedKey("c/b")].sort(),
  );
});
