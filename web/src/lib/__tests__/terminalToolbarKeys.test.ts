import { describe, expect, it } from "vitest";
import { DEFAULT_TOOLBAR_KEYS, MAX_TOOLBAR_KEYS, visibleToolbarKeys, type ToolbarKeyId } from "../terminalToolbarKeys";

const fullWithoutCtrl: ToolbarKeyId[] = ["esc", "tab", "shift-tab", "backspace", "enter", "paste", "compose", "home"];

describe("visibleToolbarKeys", () => {
  it("drops Ctrl while the keyboard is closed and inserts it after Tab while typing", () => {
    expect(visibleToolbarKeys(DEFAULT_TOOLBAR_KEYS, false)).toEqual(["esc", "tab", "paste"]);
    expect(visibleToolbarKeys(DEFAULT_TOOLBAR_KEYS, true)).toEqual(["esc", "tab", "ctrl", "paste"]);
    expect(visibleToolbarKeys(["esc", "paste"], true)).toEqual(["ctrl", "esc", "paste"]);
    expect(visibleToolbarKeys(["paste", "ctrl", "esc"], true)).toEqual(["paste", "ctrl", "esc"]);
    expect(visibleToolbarKeys(["paste", "ctrl", "esc"], false)).toEqual(["paste", "esc"]);
    expect(visibleToolbarKeys(["paste", "ctrl", "esc"], false, true)).toEqual(["paste", "ctrl", "esc"]);
    expect(visibleToolbarKeys(["ctrl"], false, true)).toEqual(["ctrl"]);
    expect(visibleToolbarKeys(DEFAULT_TOOLBAR_KEYS, false, true)).toEqual(["esc", "tab", "paste"]);
    expect(visibleToolbarKeys([], true)).toEqual([]);
    expect(visibleToolbarKeys([], false)).toEqual([]);
    expect(fullWithoutCtrl).toHaveLength(MAX_TOOLBAR_KEYS);
    expect(visibleToolbarKeys(fullWithoutCtrl, true)).toEqual([
      "esc",
      "tab",
      "ctrl",
      "shift-tab",
      "backspace",
      "enter",
      "paste",
      "compose",
    ]);
  });
});
