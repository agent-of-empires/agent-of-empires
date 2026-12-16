import { expect, it } from "vitest";
import { pickMemoryRecall } from "./memoryRecall";

it("pickMemoryRecall reads parsed args, then raw argsText, else undefined", () => {
  const recall = { mode: "recall", paths: ["/a.md"] };
  expect(pickMemoryRecall({ _aoe_memory_recall: recall }, undefined)).toEqual(recall);
  expect(pickMemoryRecall(undefined, JSON.stringify({ _aoe_memory_recall: recall }))).toEqual(recall);
  expect(pickMemoryRecall(undefined, undefined)).toBeUndefined();
  expect(pickMemoryRecall({}, "{}")).toBeUndefined();
  expect(pickMemoryRecall(undefined, "not json")).toBeUndefined();
  expect(pickMemoryRecall({ _aoe_memory_recall: { synthesized_text: "x" } }, undefined)).toBeUndefined();
});
