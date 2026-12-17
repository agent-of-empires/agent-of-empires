import { describe, expect, it } from "vitest";

import { descriptor } from "../components/settings/__tests__/fixtures";
import { restartForAll } from "./settingRow";

describe("restartForAll", () => {
  const f = (field: string, extra = {}) => descriptor({ section: "s", field, label: field, ...extra });
  it.each([
    ["one open row doesn't", [f("a", { restart: true }), f("b")], false],
    ["folded rows that don't need it are ignored", [f("a", { restart: true }), f("b", { advanced: true })], true],
    ["no open rows", [f("b", { restart: true, tui_only: true })], false],
  ])("%s", (_, fields, want) => {
    expect(restartForAll(fields)).toBe(want);
  });
});
