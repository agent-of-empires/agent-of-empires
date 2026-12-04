// @vitest-environment jsdom

import { beforeEach, describe, expect, it } from "vitest";
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { MobileKeysSettings } from "../MobileKeysSettings";
import { DEFAULT_TOOLBAR_KEYS, MAX_TOOLBAR_KEYS, TOOLBAR_KEYS_REVISION } from "../../../lib/terminalToolbarKeys";

const KEY = "aoe-web-settings";

const stored = () => JSON.parse(window.localStorage.getItem(KEY) ?? "{}") as Record<string, unknown>;
const seed = (settings: Record<string, unknown>) => window.localStorage.setItem(KEY, JSON.stringify(settings));
const rowLabels = () =>
  within(screen.getByRole("list", { name: "Keys in the row" }))
    .getAllByRole("listitem")
    .map((li) => li.textContent?.split(/[↑↓×]/)[0]);

beforeEach(() => {
  cleanup();
  window.localStorage.clear();
});

describe("MobileKeysSettings", () => {
  it("edits the row: remove, reorder, add, and reset", () => {
    render(<MobileKeysSettings />);
    expect(rowLabels()).toEqual(["EscEscape", "TabTab", "CtrlCtrl", "PastePaste from clipboard"]);
    expect(screen.getByLabelText("Move Escape up")).toHaveProperty("disabled", true);

    fireEvent.click(screen.getByLabelText("Remove Paste from clipboard"));
    fireEvent.click(screen.getByLabelText("Add Compose"));
    fireEvent.click(screen.getByLabelText("Move Compose up"));
    fireEvent.click(screen.getByLabelText("Add Enter"));
    expect(stored().mobileToolbarKeys).toEqual(["esc", "tab", "compose", "ctrl", "enter"]);

    fireEvent.click(screen.getByRole("button", { name: "Reset to default" }));
    expect(stored().mobileToolbarKeys).toEqual(DEFAULT_TOOLBAR_KEYS);
  });

  it.each([
    {
      case: "a past default saved before revisions",
      stored: { revision: undefined, keys: ["esc", "tab", "ctrl", "paste", "compose"] },
      shown: DEFAULT_TOOLBAR_KEYS,
    },
    {
      case: "the same row saved at the current revision",
      stored: { revision: TOOLBAR_KEYS_REVISION, keys: ["esc", "tab", "ctrl", "paste", "compose"] },
      shown: ["esc", "tab", "ctrl", "paste", "compose"],
    },
    {
      case: "a customised row saved before revisions",
      stored: { revision: undefined, keys: ["esc", "compose"] },
      shown: ["esc", "compose"],
    },
  ])("upgrades $case only if it equals a past default, and stores the revision", ({ stored: row, shown }) => {
    seed({ mobileToolbarKeys: row.keys, mobileToolbarKeysRevision: row.revision, showArrowJoystick: true });
    render(<MobileKeysSettings />);
    expect(rowLabels()).toHaveLength(shown.length);
    fireEvent.click(screen.getByRole("checkbox", { name: /joystick/i }));
    expect(stored().mobileToolbarKeys).toEqual(shown);
    expect(stored().mobileToolbarKeysRevision).toBe(TOOLBAR_KEYS_REVISION);
  });

  it("caps the row, and drops unknown or repeated stored ids", () => {
    seed({ mobileToolbarKeys: ["esc", "bogus", "esc", "tab", "ctrl", "enter", "home", "end", "ctrl-c", "ctrl-o"] });
    render(<MobileKeysSettings />);
    expect(rowLabels()).toHaveLength(MAX_TOOLBAR_KEYS);
    expect(screen.getByLabelText("Add Paste from clipboard")).toHaveProperty("disabled", true);
  });

  it("toggles the arrow joystick", () => {
    render(<MobileKeysSettings />);
    const toggle = screen.getByRole("checkbox", { name: /Arrow joystick/ });
    expect(toggle).toHaveProperty("checked", true);
    fireEvent.click(toggle);
    expect(stored().showArrowJoystick).toBe(false);
  });

  it("chooses when the key bar shows: Always by default, and anything unknown reads as Always", () => {
    // (case, stored value, checked option)
    const cases: [string, unknown, string][] = [
      ["nothing stored", undefined, "Always"],
      ["always", "always", "Always"],
      ["only with keyboard", "keyboard", "Only with keyboard"],
      ["unknown value", "sometimes", "Always"],
    ];
    for (const [name, value, checked] of cases) {
      window.localStorage.clear();
      if (value !== undefined) seed({ mobileKeyBar: value });
      render(<MobileKeysSettings />);
      const group = screen.getByRole("group", { name: "Key bar" });
      expect(within(group).getByRole<HTMLInputElement>("radio", { checked: true }).labels?.[0]?.textContent, name).toBe(
        checked,
      );
      cleanup();
    }
    render(<MobileKeysSettings />);
    fireEvent.click(screen.getByRole("radio", { name: "Only with keyboard" }));
    expect(stored().mobileKeyBar).toBe("keyboard");
    fireEvent.click(screen.getByRole("radio", { name: "Always" }));
    expect(stored().mobileKeyBar).toBe("always");
  });
});
