import { expect, it } from "vitest";
import { diffPair } from "./diffPair";

it("counts adds and dels without double-counting context", () => {
  const fifty = Array.from({ length: 50 }, (_, i) => `line ${i}`).join("\n");
  const cases: [string, string, string, number, number][] = [
    ["both empty", "", "", 0, 0],
    ["one-line change", "line 1\nline 2\nline 3", "line 1\nline TWO\nline 3", 1, 1],
    ["change amid context", fifty, fifty.replace("line 25", "line TWENTY-FIVE"), 1, 1],
    ["pure append", "a\nb\nc", "a\nb\nc\nd\ne", 2, 0],
    ["pure deletion", "a\nb\nc\nd", "a\nd", 0, 2],
    ["added trailing newline", "a\nb", "a\nb\n", 0, 0],
    ["removed trailing newline", "a\nb\n", "a\nb", 0, 0],
    ["pure write", "", "a\nb\nc", 3, 0],
    ["full delete", "a\nb\nc", "", 0, 3],
  ];
  for (const [name, a, b, adds, dels] of cases) expect(diffPair(a, b), name).toMatchObject({ adds, dels });
});
