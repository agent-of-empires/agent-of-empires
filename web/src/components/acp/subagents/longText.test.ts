import { describe, expect, it } from "vitest";

import { previewParagraphs, revealLines } from "./longText";

describe("revealLines", () => {
  it("closes a code fence the cut left open", () => {
    const text = ["```", "a", "b", "c", "```"].join("\n");
    expect(revealLines(text, 3).text.endsWith("```")).toBe(true);
  });
});

describe("previewParagraphs", () => {
  it("stops at a paragraph boundary near four lines", () => {
    const text = "one\ntwo\n\nthree\n\nfour\nfive\nsix";
    expect(previewParagraphs(text)).toEqual({ text: "one\ntwo\n\nthree", remaining: 4 });
  });
});
