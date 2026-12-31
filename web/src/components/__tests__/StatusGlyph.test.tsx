// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { act, cleanup, render } from "@testing-library/react";
import { StatusGlyph } from "../StatusGlyph";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

it.each([false, true])("a Running glyph moves only without reduced motion (reduced %s)", (reduce) => {
  vi.useFakeTimers();
  vi.stubGlobal(
    "matchMedia",
    vi.fn((query: string) => ({
      matches: reduce && query === "(prefers-reduced-motion: reduce)",
      media: query,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    })),
  );
  const { container } = render(<StatusGlyph status="Running" createdAt={new Date().toISOString()} />);
  const first = container.textContent;
  act(() => void vi.advanceTimersByTime(660));
  expect(container.textContent === first).toBe(reduce);
});
