import { describe, expect, it } from "vitest";

import { descriptor } from "../components/settings/__tests__/fixtures";
import { restartForAll, settingTags, sharedForAll } from "./settingRow";

describe("restartForAll", () => {
  const f = (field: string, extra = {}) => descriptor({ section: "s", field, label: field, ...extra });
  it.each([
    ["half the open rows need it", [f("a", { restart: true }), f("b")], false],
    ["most open rows need it", [f("a", { restart: true }), f("b", { restart: true }), f("c")], true],
    ["folded rows are left out", [f("a", { restart: true }), f("b", { advanced: true })], true],
    ["no open rows", [f("b", { restart: true, tui_only: true })], false],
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
    ["a folded row that can differ is left out", [f("a"), f("b", { profile_overridable: true, advanced: true })], true],
  ])("%s", (_, fields, want) => {
    expect(sharedForAll(fields)).toBe(want);
  });
});

describe("settingTags", () => {
  const shared = { profile_overridable: false };
  it.each([
    ["a row that applies at once, under a Needs restart heading", {}, true, false, ["Applies now"]],
    [
      "a row a Profile can't change, on a page with the Profile picker",
      shared,
      false,
      true,
      ["Same for every Profile"],
    ],
    ["the same row on a page without the picker", shared, false, false, []],
    ["a row a Profile can change, on a page with the picker", {}, false, true, []],
    ["a row a Profile can't change, under a heading that says so", shared, false, true, [], true],
  ])("%s", (_, extra, restartAbove, profilePage, want, sharedAbove = false) => {
    const d = descriptor({ section: "web", field: "f", label: "L", ...extra });
    expect(settingTags(d, restartAbove, profilePage, sharedAbove)).toEqual(want);
  });
});
