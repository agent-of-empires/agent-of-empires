// @vitest-environment jsdom

import { describe, expect, it } from "vitest";
import { curateCityhallSchema, resolveSelectedProfile } from "../SettingsView";
import { descriptor } from "../settings/__tests__/fixtures";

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
