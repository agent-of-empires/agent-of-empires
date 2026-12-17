// @vitest-environment jsdom

import { afterEach, beforeEach, expect, it, vi } from "vitest";

import { safeGetItem, safeRemoveItem, safeSetItem } from "./safeStorage";

const KEY = "test:safe-storage";

beforeEach(() => window.localStorage.clear());
afterEach(() => vi.restoreAllMocks());

it("swallows every storage error and returns a fallback", () => {
  for (const error of [
    new DOMException("quota", "QuotaExceededError"),
    new DOMException("private mode", "SecurityError"),
    new Error("anything else"),
  ]) {
    const fail = () => {
      throw error;
    };
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(fail);
    vi.spyOn(Storage.prototype, "getItem").mockImplementation(fail);
    vi.spyOn(Storage.prototype, "removeItem").mockImplementation(fail);
    expect(safeSetItem(KEY, "v"), error.name).toBe(false);
    expect(safeGetItem(KEY), error.name).toBeNull();
    expect(() => safeRemoveItem(KEY), error.name).not.toThrow();
  }
});

it.each([
  new DOMException("denied", "SecurityError"),
  new DOMException("quota", "QuotaExceededError"),
  new Error("anything else"),
])("contains a throwing localStorage getter: $name", (error) => {
  const original = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
  Object.defineProperty(globalThis, "localStorage", {
    configurable: true,
    get() {
      throw error;
    },
  });
  try {
    expect(safeGetItem(KEY)).toBeNull();
    expect(safeSetItem(KEY, "v")).toBe(false);
    expect(safeRemoveItem(KEY)).toBe(true);
  } finally {
    if (original) Object.defineProperty(globalThis, "localStorage", original);
  }
});
