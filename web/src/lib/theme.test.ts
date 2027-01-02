// @vitest-environment jsdom
//
// The theme store paints both palettes on <html> and caches the payload.

import { readFileSync } from "node:fs";
import { resolve } from "node:path";

import { cleanup, render } from "@testing-library/react";
import { createElement } from "react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { ClockStrip } from "../components/ClockStrip";
import {
  fillCachedThemeFallbacks,
  readCachedResolvedTheme,
  setResolvedTheme,
  withThemeFallbacks,
  type ResolvedTheme,
} from "./theme";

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

// A grey palette from before the count colours: white unread text reads 4.17:1 on its #7c7c7c page.
describe("withThemeFallbacks", () => {
  const grey = {
    "--color-surface-900": "#7c7c7c",
    "--color-surface-800": "#101010",
    "--color-status-unread": "#fff",
    "--color-status-error": "red",
  };
  it.each([
    [
      "fills what a previous-format projection lacks",
      grey,
      {
        ...grey,
        "--color-status-unread-badge-text": "#000000",
        "--color-status-waiting-badge-text": "#000000",
        "--color-status-waiting-control-text": "#ffffff",
        "--color-status-unread-count": "#fff",
        "--color-status-unread-count-text": "#000000",
      },
    ],
    [
      "leaves a current projection alone",
      {
        ...grey,
        "--color-status-unread-badge-text": "#0f0f0f",
        "--color-status-waiting-badge-text": "#0f0f0f",
        "--color-status-waiting-control-text": "#0f0f0f",
        "--color-status-unread-count": "#fff1a",
        "--color-status-unread-count-text": "#111",
      },
      null,
    ],
    ["skips colours that aren't strings", { "--color-surface-900": 7, "--color-status-unread": 5 }, null],
  ])("%s", (_, vars, want) => {
    const input = vars as Record<string, string>;
    expect(withThemeFallbacks(input)).toEqual(want ?? input);
  });

  it("lifts missing status-word text until it reads on the cached light surfaces", () => {
    const light = {
      "--color-surface-900": "#eff1f5",
      "--color-surface-950": "#e3e5e9",
      "--color-surface-850": "#f5f6f9",
      "--color-surface-800": "#e8eaee",
      "--color-surface-700": "#bcc0cc",
      "--color-status-running": "#40a02b",
      "--color-status-starting": "#f59e0b",
      "--color-status-stopped": "#525252",
    };
    const out = withThemeFallbacks(light);
    for (const name of ["--color-status-running-text", "--color-status-starting-text", "--color-status-stopped-text"]) {
      expect(out[name]).toMatch(/^#[0-9a-f]{6}$/);
      expect(out[name]).not.toBe("#22c55e");
    }
  });

  it.each([
    ["a colour that isn't a string", { "--color-surface-900": 7 }],
    ["cssVars that aren't an object", "#7c7c7c"],
  ])("leaves the page alone before the first render for a cached theme with %s", (_, cssVars) => {
    localStorage.setItem(STORAGE_KEY, JSON.stringify({ ...theme(), web: { cssVars } }));
    fillCachedThemeFallbacks();
    expect(document.documentElement.getAttribute("style")).toBeNull();
  });
});

describe("readCachedResolvedTheme", () => {
  it("returns null on corrupt cached JSON", () => {
    localStorage.setItem(STORAGE_KEY, "{not json");
    expect(readCachedResolvedTheme()).toBeNull();
  });
});

describe("theme-color, which browsers tint their own bar from", () => {
  const surfaces = (s900: string, s950: string) =>
    theme({ web: { cssVars: { "--color-surface-900": s900, "--color-surface-950": s950 } } });
  const themeColor = () => document.querySelector('meta[name="theme-color"]')?.getAttribute("content");

  beforeEach(() => {
    document.head.innerHTML = '<meta name="theme-color" content="#1f1f1f">';
  });
  afterEach(() => {
    cleanup();
    document.head.innerHTML = "";
  });

  it("follows the theme and the surface under a phone's clock, and returns to the page's on other pages", () => {
    setResolvedTheme(surfaces("#282a36", "#161721"));
    expect(themeColor()).toBe("#282a36");

    const strip = render(createElement(ClockStrip, { surface: "950" }));
    expect(themeColor()).toBe("#161721");
    expect(document.documentElement.dataset.pageSurface).toBe("950");
    setResolvedTheme(surfaces("#eff1f5", "#dce0e8"));
    expect(themeColor()).toBe("#dce0e8");
    strip.rerender(createElement(ClockStrip, { surface: "900" }));
    expect(themeColor()).toBe("#eff1f5");
    strip.rerender(createElement(ClockStrip, { surface: "950" }));

    // Sign-in has no strip.
    strip.unmount();
    expect(themeColor()).toBe("#eff1f5");
    expect(document.documentElement.dataset.pageSurface).toBe("900");
  });

  const publicFile = (name: string) => readFileSync(resolve(import.meta.dirname, "../../public", name), "utf8");
  const bootstrap = () => new Function(publicFile("theme-bootstrap.js"))();
  const openOfflinePage = () => {
    const page = new Function("self", `${publicFile("sw.js")}; return OFFLINE_PAGE;`)({ addEventListener() {} });
    const { head, body } = new DOMParser().parseFromString(page, "text/html");
    expect(body.firstElementChild?.id).toBe("top-edge");
    document.head.innerHTML = head.innerHTML;
    new Function(head.querySelector("script")!.textContent!)();
  };

  it.each([
    ["before React", bootstrap],
    ["on the offline page", openOfflinePage],
  ])("is painted from the cached theme %s, and left alone without a readable one", (_where, open) => {
    for (const unreadable of [null, "{not json"]) {
      if (unreadable) localStorage.setItem(STORAGE_KEY, unreadable);
      open();
      expect(themeColor()).toBe("#1f1f1f");
      expect(document.documentElement.style.colorScheme).toBe("");
    }
    const light = { ...surfaces("#eff1f5", "#dce0e8"), appearance: "light" };
    localStorage.setItem(STORAGE_KEY, JSON.stringify(light));
    open();
    expect(themeColor()).toBe("#eff1f5");
    expect(document.documentElement.style.getPropertyValue("--color-surface-900")).toBe("#eff1f5");
    expect(document.documentElement.style.colorScheme).toBe("light");
  });
});
