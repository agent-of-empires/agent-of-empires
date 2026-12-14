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
    expect(rowLabels()).toEqual(["EscEscape", "TabTab", "PastePaste from clipboard"]);
    expect(screen.getByLabelText("Move Escape up")).toHaveProperty("disabled", true);

    fireEvent.click(screen.getByLabelText("Remove Paste from clipboard"));
    fireEvent.click(screen.getByLabelText("Add Compose"));
    fireEvent.click(screen.getByLabelText("Move Compose up"));
    fireEvent.click(screen.getByLabelText("Add Enter"));
    expect(stored().mobileToolbarKeys).toEqual(["esc", "compose", "tab", "enter"]);
    // Ctrl left the default but stays in the catalog.
    fireEvent.click(screen.getByLabelText("Add Ctrl"));
    expect(stored().mobileToolbarKeys).toEqual(["esc", "compose", "tab", "enter", "ctrl"]);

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
      case: "the default with Ctrl saved at revision 1",
      stored: { revision: 1, keys: ["esc", "tab", "ctrl", "paste"] },
      shown: DEFAULT_TOOLBAR_KEYS,
    },
    {
      case: "Compose added to the revision-1 default",
      stored: { revision: 1, keys: ["esc", "tab", "ctrl", "paste", "compose"] },
      shown: ["esc", "tab", "ctrl", "paste", "compose"],
    },
    {
      case: "a customised row with Ctrl saved at revision 1",
      stored: { revision: 1, keys: ["esc", "ctrl", "paste"] },
      shown: ["esc", "ctrl", "paste"],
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
  ])("upgrades $case only if it equals its revision's default, and stores the revision", ({ stored: row, shown }) => {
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
});
