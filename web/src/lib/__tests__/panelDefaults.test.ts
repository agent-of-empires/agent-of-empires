import { describe, expect, it } from "vitest";
import { LOADING_PANELS, parsePanelDefaults } from "../panelDefaults";
import type { SettingsFieldDescriptor } from "../types";
import type { SettingsResponse } from "../api";
import { descriptor } from "../../components/settings/__tests__/fixtures";

const field = (name: string, def?: unknown): SettingsFieldDescriptor =>
  descriptor({ section: "web", field: name, label: name, default: def });

describe("parsePanelDefaults", () => {
  const schema = [
    field("auto_open_diff_pane", true),
    field("auto_open_terminal_pane", false),
    field("auto_open_plugin_panes", "yes"),
  ];

  it("prefers a stored boolean, then a boolean schema default, else closed", () => {
    const settings = { web: { auto_open_terminal_pane: true } } as unknown as SettingsResponse;
    expect(parsePanelDefaults(settings, schema)).toEqual({ diff: true, terminal: true, plugins: false });
    expect(parsePanelDefaults(null, null)).toEqual(LOADING_PANELS);
  });
});
