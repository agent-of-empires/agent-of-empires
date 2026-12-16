import { describe, expect, it } from "vitest";

import { descriptor } from "../components/settings/__tests__/fixtures";
import { settingTags } from "./settingRow";

describe("settingTags", () => {
  it.each([
    ["a plain row", descriptor({ section: "session", field: "f", label: "L" }), []],
    ["restart", descriptor({ section: "logging", field: "output", label: "L", restart: true }), ["Needs restart"]],
    [
      "web_only",
      descriptor({ section: "web", field: "auto_open_diff_pane", label: "L", web_only: true }),
      ["Web dashboard only"],
    ],
    ["tui_only", descriptor({ section: "session", field: "f", label: "L", tui_only: true }), ["Terminal app only"]],
    ["section acp", descriptor({ section: "acp", field: "f", label: "L" }), ["Structured view only"]],
    [
      "acp plugin_session_count also governs terminal auto-start",
      descriptor({ section: "acp", field: "plugin_session_count", label: "L" }),
      [],
    ],
    [
      "section systemd: the page shows only on Linux, so its rows carry no tag",
      descriptor({ section: "systemd", field: "f", label: "L" }),
      [],
    ],
    ["a section only named like acp", descriptor({ section: "plugin:acp", field: "f", label: "L" }), []],
    [
      "several, in display order",
      descriptor({ section: "systemd", field: "f", label: "L", restart: true, tui_only: true }),
      ["Needs restart", "Terminal app only"],
    ],
    [
      "false flags",
      descriptor({ section: "session", field: "f", label: "L", restart: false, web_only: false, tui_only: false }),
      [],
    ],
  ])("%s", (_, d, tags) => {
    expect(settingTags(d)).toEqual(tags);
  });
});
