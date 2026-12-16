// @vitest-environment jsdom

import { describe, expect, it } from "vitest";
import { buildSidebar, curateCityhallSchema, resolveSelectedProfile } from "../SettingsView";
import { descriptor } from "../settings/__tests__/fixtures";

// The pure config is asserted because the DOM renders the list twice.
describe("buildSidebar", () => {
  const order = (suggestions = false) =>
    buildSidebar(suggestions).map((item) => (item.kind === "tab" ? item.id : `-- ${item.label}`));

  it("groups the pages that have content, in order, leaving out the four with none yet", () => {
    expect(order()).toEqual([
      "-- Appearance",
      "theme",
      "layout",
      "-- Notifications",
      "notifications",
      "-- Access",
      "devices",
      "security",
      "-- Agents & tools",
      "mcp-servers",
      "skills",
      "plugins",
      "-- New Sessions",
      "defaults",
      "worktrees",
      "sandbox",
      "-- Sessions",
      "profiles",
      "idle-and-sleep",
      "trash",
      "-- Terminal",
      "web-terminal",
      "tmux",
      "-- System",
      "updates",
      "usage-data",
      "logs",
      "cityhall",
    ]);
  });

  it("adds Suggestions after Plugins only with a suggestion provider", () => {
    expect(order(true)).toEqual([...order().slice(0, 12), "suggestions", ...order().slice(12)]);
  });
});

describe("resolveSelectedProfile", () => {
  const both = (defaultName: string) => [
    { name: "default", is_default: defaultName === "default" },
    { name: "work", is_default: defaultName === "work" },
  ];
  it.each([
    ["keeps a still-valid selection", "work", both("default"), "work"],
    ["falls back to the default-flagged profile", "scratch", both("work"), "work"],
    ["falls back to 'default' with no default flag", "missing", [{ name: "scratch", is_default: false }], "default"],
  ])("%s", (_n, current, profiles, expected) => {
    expect(resolveSelectedProfile(current, profiles)).toBe(expected);
  });
});

describe("curateCityhallSchema", () => {
  it("keeps fields CityHall renders and drops plugin sections, which it never mounts", () => {
    const schema = [
      descriptor({ section: "theme", field: "name", label: "Theme" }),
      descriptor({ section: "plugin:demo", field: "api_url", label: "API URL" }),
    ];
    expect(curateCityhallSchema(schema).map((d) => d.section)).toEqual(["theme"]);
  });
});
