// @vitest-environment jsdom

import { beforeEach, describe, expect, it } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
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
  cleanup();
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

describe("TerminalSettings task sections", () => {
  it("groups settings by task and uses switches", () => {
    const { container } = render(<TerminalSettings />);
    for (const title of ["Text", "Phone keys", "Switching Sessions"]) {
      expect(screen.getByRole("heading", { name: title, exact: true })).toBeTruthy();
    }
    expect(screen.queryByText("This browser")).toBeNull();
    expect(container.querySelectorAll('input[type="checkbox"]')).toHaveLength(0);
    expect(screen.getAllByRole("switch")).toHaveLength(4);
  });

  it("persists switches and validates the conditional terminal limit", () => {
    seed({ persistentTerminals: false, maxPersistentTerminals: 5, autoOpenKeyboard: true });
    render(<TerminalSettings />);
    expect(screen.queryByRole("spinbutton")).toBeNull();

    fireEvent.click(screen.getByRole("switch", { name: "Keep terminals open" }));
    expect(readStored().persistentTerminals).toBe(true);

    const limit = screen.getByRole("spinbutton");
    fireEvent.change(limit, { target: { value: "99" } });
    fireEvent.blur(limit);
    expect(readStored().maxPersistentTerminals).toBe(5);

    fireEvent.change(limit, { target: { value: "0" } });
    fireEvent.blur(limit);
    expect(readStored().maxPersistentTerminals).toBe(5);

    fireEvent.change(limit, { target: { value: "50" } });
    fireEvent.blur(limit);
    expect(readStored().maxPersistentTerminals).toBe(50);

    fireEvent.change(limit, { target: { value: "1" } });
    fireEvent.blur(limit);
    expect(readStored().maxPersistentTerminals).toBe(1);

    fireEvent.click(screen.getByRole("switch", { name: "Open the keyboard when you pick a Session" }));
    expect(readStored().autoOpenKeyboard).toBe(false);

    fireEvent.click(screen.getByRole("switch", { name: "Keep terminals open" }));
    expect(screen.queryByRole("spinbutton")).toBeNull();
    expect(readStored().persistentTerminals).toBe(false);
    expect(readStored().maxPersistentTerminals).toBe(1);
  });
});
