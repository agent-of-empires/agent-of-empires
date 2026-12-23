import { describe, expect, it } from "vitest";
import { showsEveryProfile } from "../settingsRoutes";
import { descriptor } from "./fixtures";

const field = (key: string, web_tab?: string) => {
  const [section, name] = key.split(".");
  return descriptor({ section, field: name, label: name, web_tab });
};

describe("showsEveryProfile", () => {
  const global = (key: string, over: Partial<ReturnType<typeof descriptor>> = {}) => ({
    ...field(key),
    profile_overridable: false,
    ...over,
  });
  it.each([
    ["a page whose fields are all global", [global("theme.name"), global("theme.color_mode")], "theme", true],
    ["a page with a per-Profile field", [global("theme.name"), field("theme.idle_decay_minutes")], "theme", false],
    [
      "a per-Profile field that moved off the page",
      [global("theme.name"), { ...field("theme.idle_decay_minutes"), web_tab: "layout" }],
      "theme",
      true,
    ],
    [
      "a local-only per-Profile field, which the page doesn't show",
      [global("theme.name"), { ...field("theme.x"), web_write: { policy: "local_only" as const } }],
      "theme",
      true,
    ],
    ["a page with no fields", [], "theme", false],
    ["a page whose fields are only plugins'", [global("plugin:acme.depth")], "plugins", false],
  ] as const)("%s", (_, schema, tab, shown) => {
    expect(showsEveryProfile([...schema], tab)).toBe(shown);
  });
});
