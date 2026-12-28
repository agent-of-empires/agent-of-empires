// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, render, renderHook, screen } from "@testing-library/react";

import { fetchCurrentTheme } from "../lib/api";
import { setResolvedTheme, THEME_STORAGE_KEY, type ResolvedTheme } from "../lib/theme";
import { useResolvedTheme } from "./useResolvedTheme";
import { useShikiTheme } from "./useShikiTheme";

vi.mock("../lib/api", () => ({
  fetchCurrentTheme: vi.fn(),
  fetchResolvedTheme: vi.fn(),
}));

const fetchCurrentThemeMock = vi.mocked(fetchCurrentTheme);

function makeTheme(name: string, appearance: "dark" | "light" = "dark"): ResolvedTheme {
  return {
    name,
    source: "builtin",
    appearance,
    web: { cssVars: { "--color-surface-900": `#${name.length}00000` } },
    terminal: { cssVars: {} },
    syntax: { shikiTheme: `${name}-shiki` },
  };
}

const never = () => new Promise<ResolvedTheme | null>(() => {});

beforeEach(() => {
  localStorage.clear();
  setResolvedTheme(makeTheme("start"));
});

afterEach(() => {
  vi.clearAllMocks();
});

// A pick in one window must repaint every mounted surface of every other window at once, not
// only screens mounted after it (which used to seed themselves from the shared cache).
describe("a theme picked in another window", () => {
  function SyntaxProbe() {
    return <span data-testid="shiki">{useShikiTheme().theme}</span>;
  }

  it("repaints <html> and already-mounted consumers without a remount", async () => {
    fetchCurrentThemeMock.mockImplementation(never);
    renderHook(() => useResolvedTheme(false));
    render(<SyntaxProbe />);
    expect(screen.getByTestId("shiki").textContent).toBe("start-shiki");

    const picked = makeTheme("dracula");
    act(() => {
      window.dispatchEvent(new StorageEvent("storage", { key: THEME_STORAGE_KEY, newValue: JSON.stringify(picked) }));
    });

    expect(screen.getByTestId("shiki").textContent).toBe("dracula-shiki");
    expect(document.documentElement.dataset.theme).toBe("dracula");
    expect(document.documentElement.style.getPropertyValue("--color-surface-900")).toBe("#700000");
  });
});
