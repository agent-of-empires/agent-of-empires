import { describe, expect, it } from "vitest";

import { descriptor } from "../components/settings/__tests__/fixtures";
import { restartForAll, settingTags, sharedForAll, type RowContext } from "./settingRow";

describe("restartForAll", () => {
  const f = (field: string, extra = {}) => descriptor({ section: "s", field, label: field, ...extra });
  it.each([
    ["half the open rows need it", [f("a", { restart: true }), f("b")], false],
    ["most open rows need it", [f("a", { restart: true }), f("b", { restart: true }), f("c")], true],
    ["no open rows", [], false],
  ])("%s", (_, fields, want) => {
    expect(restartForAll(fields)).toBe(want);
  });
});

describe("sharedForAll", () => {
  const f = (field: string, extra = {}) =>
    descriptor({ section: "s", field, label: field, profile_overridable: false, ...extra });
  it.each([
    ["every open row is the same for every Profile", [f("a"), f("b")], true],
    ["one open row can differ by Profile", [f("a"), f("b", { profile_overridable: true })], false],
  ])("%s", (_, fields, want) => {
    expect(sharedForAll(fields)).toBe(want);
  });
});

describe("settingTags", () => {
  const shared = { profile_overridable: false };
  const acp = { section: "acp" };
  it.each<[string, object, RowContext, string[]]>([
    ["a row that applies at once, under a Needs restart heading", {}, { restartAbove: true }, ["Applies now"]],
    ["a row a Profile can't change, on a Profile page", shared, { profilePage: true }, ["Same for every Profile"]],
    ["the same row on a page without the picker", shared, {}, []],
    ["a row a Profile can change, on a Profile page", {}, { profilePage: true }, []],
    [
      "a row a Profile can't change, under a heading that says so",
      shared,
      { profilePage: true, sharedAbove: true },
      [],
    ],
    ["a Structured view row under another heading", acp, { heading: "Idle" }, ["Structured view only"]],
    ["a Structured view row under a Structured view heading", acp, { heading: "Structured view" }, []],
    ["a dashboard row on a page with other rows", { web_only: true }, {}, ["Web dashboard only"]],
    ["a dashboard row on an all-dashboard page", { web_only: true }, { allWeb: true }, []],
    ["a terminal app row in the Terminal app section", { tui_only: true }, { heading: "Terminal app" }, []],
    ["a row for two platforms", { platforms: ["macos", "linux"] }, {}, ["macOS and Linux"]],
    ["a row for one platform", { platforms: ["linux"] }, {}, ["Linux only"]],
  ])("%s", (_, extra, ctx, want) => {
    const d = descriptor({ section: "web", field: "f", label: "L", ...extra });
    expect(settingTags(d, ctx)).toEqual(want);
  });
});
