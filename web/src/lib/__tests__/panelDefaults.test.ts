import { describe, expect, it } from "vitest";
import { LOADING_PANELS, parsePanelDefaults } from "../panelDefaults";
import type { SettingsResponse } from "../api";

describe("parsePanelDefaults", () => {
  it("opens only panels whose stored value is true", () => {
    const settings = {
      web: { auto_open_terminal_pane: true, auto_open_diff_pane: "yes" },
    } as unknown as SettingsResponse;
    expect(parsePanelDefaults(settings)).toEqual({ diff: false, terminal: true, plugins: false });
    expect(parsePanelDefaults(null)).toEqual(LOADING_PANELS);
  });
});
