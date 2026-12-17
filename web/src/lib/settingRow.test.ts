import { describe, expect, it } from "vitest";

import { descriptor } from "../components/settings/__tests__/fixtures";
import { restartForAll, settingTags } from "./settingRow";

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

it("says Applies now on a row under a Needs restart heading that applies at once", () => {
  expect(settingTags(descriptor({ section: "web", field: "f", label: "L" }), true)).toEqual(["Applies now"]);
});
