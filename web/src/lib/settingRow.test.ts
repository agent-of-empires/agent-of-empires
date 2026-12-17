import { describe, expect, it } from "vitest";

import { descriptor } from "../components/settings/__tests__/fixtures";
import { restartForAll, settingTags } from "./settingRow";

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

describe("settingTags with restartAbove", () => {
  it("drops only Needs restart", () => {
    const d = descriptor({ section: "acp", field: "f", label: "L", restart: true, web_only: true });
    expect(settingTags(d, true)).toEqual(["Web dashboard only", "Structured view only"]);
  });
  it("says Applies now on a row that doesn't need a restart", () => {
    const d = descriptor({ section: "web", field: "f", label: "L", restart: false, web_only: true });
    expect(settingTags(d, true)).toEqual(["Applies now", "Web dashboard only"]);
    expect(settingTags(d)).toEqual(["Web dashboard only"]);
  });
});

describe("restartForAll", () => {
  const f = (field: string, extra = {}) => descriptor({ section: "s", field, label: field, ...extra });
  it.each([
    ["every open row needs it", [f("a", { restart: true }), f("b", { restart: true })], true],
    ["one open row doesn't", [f("a", { restart: true }), f("b")], false],
    ["only folded rows need it", [f("a"), f("b", { restart: true, advanced: true })], false],
    ["folded rows that don't need it are ignored", [f("a", { restart: true }), f("b", { advanced: true })], true],
    ["no open rows", [f("b", { restart: true, tui_only: true })], false],
  ])("%s", (_, fields, want) => {
    expect(restartForAll(fields)).toBe(want);
  });
  it.each([
    ["the open row that doesn't is named", ["b"], true],
    ["a different row is named", ["c"], false],
    ["only the named row is open", ["a", "b"], false],
  ])("appliesNow: %s", (_, appliesNow, want) => {
    expect(restartForAll([f("a", { restart: true }), f("b")], appliesNow)).toBe(want);
  });
});
