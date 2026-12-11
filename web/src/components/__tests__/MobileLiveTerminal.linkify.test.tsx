// @vitest-environment jsdom
// Output URLs render as new-tab anchors (#2685), on the cursor row too.

import { describe, expect, it } from "vitest";
import { render } from "@testing-library/react";
import { Row } from "../live-terminal/TermRow";
import { linkifyLine } from "../../lib/liveTermLines";

const renderRow = (text: string, cursorCol: number | null = null) =>
  render(<Row segs={linkifyLine([{ text, style: {} }])} cursorCol={cursorCol} />).container;

describe("Row URL linkification", () => {
  it("renders a URL in output as a new-tab anchor", () => {
    const a = renderRow("PR: https://github.com/o/r/pull/1").querySelector("a")!;
    expect(a.getAttribute("href")).toBe("https://github.com/o/r/pull/1");
    expect(a.getAttribute("target")).toBe("_blank");
    expect(a.getAttribute("rel")).toBe("noopener noreferrer");
    expect(a.textContent).toBe("https://github.com/o/r/pull/1");
  });

  it("links a URL on the cursor row and keeps the cursor cell in it", () => {
    const container = renderRow("$ open https://example.com", 10);
    const a = container.querySelector("a")!;
    expect(a.getAttribute("href")).toBe("https://example.com");
    expect(a.textContent).toBe("https://example.com");
    expect(a.querySelector("[data-live-cursor]")!.textContent).toBe("p");
    expect(container.textContent).toBe("$ open https://example.com");
  });

  it("keeps a focused link mounted as the cursor arrives on its row and leaves", () => {
    const segs = linkifyLine([{ text: "$ open https://example.com", style: {} }]);
    const view = render(<Row segs={segs} cursorCol={null} />);
    const a = view.container.querySelector("a")!;
    a.focus();
    for (const cursorCol of [26, null]) {
      view.rerender(<Row segs={segs} cursorCol={cursorCol} />);
      expect(view.container.querySelector("a")).toBe(a);
      expect(document.activeElement).toBe(a);
    }
  });

  it("anchors glued non-ASCII glyphs while keeping their cell boxes (#3342)", () => {
    const container = renderRow("voir https://github.com/o/r를 suite");
    const a = container.querySelector("a")!;
    expect(a.getAttribute("href")).toBe("https://github.com/o/r를");
    expect(a.textContent).toBe("https://github.com/o/r를");
    expect(a.querySelector("span[style*='inline-block']")!.textContent).toBe("를");
    expect(container.textContent).toBe("voir https://github.com/o/r를 suite");
  });
});
