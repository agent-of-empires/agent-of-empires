// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { revealSettingsAnchor } from "../settingsSearchRows";

beforeEach(() => vi.useFakeTimers());
afterEach(() => {
  vi.useRealTimers();
  document.body.innerHTML = "";
});

function insertAnchor(id: string) {
  const el = document.createElement("h3");
  el.dataset.settingsAnchor = id;
  const scroll = vi.fn();
  el.scrollIntoView = scroll;
  document.body.append(el);
  return { el, scroll };
}

describe("revealSettingsAnchor", () => {
  it("waits for a row that renders late, however long its page takes, until the caller stops it", async () => {
    revealSettingsAnchor("late");
    // A slow fetch: well past any fixed wait.
    vi.advanceTimersByTime(60_000);
    const late = insertAnchor("late");
    await vi.waitFor(() => expect(late.el.classList.contains("animate-settings-highlight")).toBe(true));
    vi.advanceTimersToNextFrame();
    expect(late.scroll).toHaveBeenCalled();

    const stop = revealSettingsAnchor("dropped");
    stop();
    const dropped = insertAnchor("dropped");
    await Promise.resolve();
    vi.advanceTimersToNextFrame();
    expect(dropped.el.classList.contains("animate-settings-highlight")).toBe(false);
    expect(dropped.scroll).not.toHaveBeenCalled();
  });
});
