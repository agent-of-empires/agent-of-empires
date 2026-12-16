import { describe, expect, it } from "vitest";

import { diffPair } from "./diffPair";
import { unifiedDiff } from "./unifiedDiff";

describe("unifiedDiff", () => {
  it("prefixes each line with its change and heads the hunk with its path and range", () => {
    const { hunk } = diffPair("a\nb\nc\n", "a\nB\nc\n");
    expect(unifiedDiff("src/x.rs", hunk)).toBe(
      [
        "--- src/x.rs",
        "+++ src/x.rs",
        `@@ -${hunk.old_start},${hunk.old_lines} +${hunk.new_start},${hunk.new_lines} @@`,
        " a",
        "-b",
        "+B",
        " c",
      ].join("\n"),
    );
  });
});
