// @vitest-environment jsdom

import { beforeEach, describe, expect, it } from "vitest";
import { fireEvent, render } from "@testing-library/react";
import { TerminalSettings } from "../TerminalSettings";

const KEY = "aoe-web-settings";

function readStored(): Record<string, unknown> {
  const raw = window.localStorage.getItem(KEY);
  return raw ? (JSON.parse(raw) as Record<string, unknown>) : {};
}

function seed(settings: Record<string, unknown>) {
  window.localStorage.setItem(KEY, JSON.stringify(settings));
}

beforeEach(() => {
  window.localStorage.clear();
});

describe("TerminalSettings localStorage contract", () => {
  it("preserves unrelated keys when persisting an update", () => {
    const seeded = {
      mobileFontSize: 8,
      desktopFontSize: 14,
      autoOpenKeyboard: true,
      persistentTerminals: false,
      maxPersistentTerminals: 5,
      diffViewMode: "tree",
      collapsedDiffDirs: ["a/b"],
    };
    seed(seeded);
    const { container } = render(<TerminalSettings />);
    fireEvent.change(container.querySelectorAll("input[type=range]")[0]!, { target: { value: "12" } });
    expect(readStored()).toMatchObject({ ...seeded, mobileFontSize: 12 });
  });
});
