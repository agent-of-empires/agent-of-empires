import { expect, it } from "vitest";

import { previewFromArgs } from "./acpArgs";

it.each<[string, string | null]>([
  [JSON.stringify({ command: "ls -al" }), "ls -al"],
  [JSON.stringify({ filepath: "/tmp/opencode" }), "/tmp/opencode"],
  [JSON.stringify({ _aoe_title: "Run the suite" }), "Run the suite"],
  ["{}", null],
  [JSON.stringify({ _aoe_parent: "p" }), null],
  ["not json", null],
])("previewFromArgs(%s) is %j", (args, expected) => {
  expect(previewFromArgs(args)).toBe(expected);
});
