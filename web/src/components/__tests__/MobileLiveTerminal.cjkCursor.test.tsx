// @vitest-environment jsdom
// `cursorCol` counts terminal cells, and wide glyphs take two cells per code unit (#2665).

import { describe, expect, it } from "vitest";
import { render } from "@testing-library/react";
import { Row } from "../live-terminal/TermRow";

function renderRow(texts: string[], cursorCol: number) {
  const { container } = render(<Row segs={texts.map((text) => ({ text, style: {} }))} cursorCol={cursorCol} />);
  return {
    cell: container.querySelector("[data-live-cursor]") as HTMLElement,
    spans: [...container.querySelectorAll("span")],
  };
}
const width = (cells: number) => `calc(var(--term-cell, 1em) * ${cells})`;

describe("Row cursor placement with wide characters", () => {
  it("slices a coalesced stretch at cluster boundaries under the cursor", () => {
    const { cell, spans } = renderRow(["한글"], 2);
    expect(spans.map((s) => s.textContent)).toEqual(["한", "글"]);
    expect(spans[0]!.style.width).toBe(width(2));
    expect(cell.textContent).toBe("글");
  });
});
