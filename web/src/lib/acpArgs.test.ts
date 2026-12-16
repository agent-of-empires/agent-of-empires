import { describe, expect, it } from "vitest";

import { previewFromArgs, todoItemsFromArgs } from "./acpArgs";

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

describe("todoItemsFromArgs", () => {
  it("returns todo items with non-blank content, ignoring whitespace-only ones", () => {
    expect(
      todoItemsFromArgs({
        todos: [
          { content: " Check schema ", status: "completed" },
          { content: "   ", status: "pending" },
          { content: "\t", status: "in_progress" },
          { content: "Render todos", status: "in_progress" },
        ],
      }),
    ).toEqual([
      { content: " Check schema ", status: "completed" },
      { content: "Render todos", status: "in_progress" },
    ]);
  });
});
