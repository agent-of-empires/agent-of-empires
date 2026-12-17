// @vitest-environment jsdom
//
// The theme store paints both palettes on <html> and caches the payload.

import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { readCachedResolvedTheme, setResolvedTheme, type ResolvedTheme } from "./theme";

const STORAGE_KEY = "aoe-resolved-theme";

function theme(over: Partial<ResolvedTheme> = {}): ResolvedTheme {
  return {
    name: "dracula",
    source: "builtin",
    appearance: "dark",
    web: { cssVars: { "--bg": "#000", "--fg": "#fff" } },
    terminal: { cssVars: { "--term-bg": "#111" } },
    syntax: { shikiTheme: "dracula" },
    ...over,
  };
}

beforeEach(() => {
  localStorage.clear();
  document.documentElement.removeAttribute("style");
  document.documentElement.removeAttribute("data-theme");
});
afterEach(() => localStorage.clear());

describe("setResolvedTheme", () => {
  it("sets web + terminal css vars, dataset, colorScheme, and caches", () => {
    setResolvedTheme(theme());
    const root = document.documentElement;
    expect(root.style.getPropertyValue("--bg")).toBe("#000");
    expect(root.style.getPropertyValue("--fg")).toBe("#fff");
    expect(root.style.getPropertyValue("--term-bg")).toBe("#111");
    expect(root.dataset.theme).toBe("dracula");
    expect(root.dataset.themeAppearance).toBe("dark");
    expect(root.style.colorScheme).toBe("dark");
    expect(localStorage.getItem(STORAGE_KEY)).toContain("dracula");
  });
});

describe("readCachedResolvedTheme", () => {
  it("returns null on corrupt cached JSON", () => {
    localStorage.setItem(STORAGE_KEY, "{not json");
    expect(readCachedResolvedTheme()).toBeNull();
  });
});
