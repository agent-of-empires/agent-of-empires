// @vitest-environment jsdom
// Output URLs render as new-tab anchors (#2685).

import { describe, expect, it } from "vitest";
import { render } from "@testing-library/react";
import { Row } from "../live-terminal/TermRow";
import { linkifyLine } from "../../lib/liveTermLines";

const renderRow = (text: string) =>
  render(<Row segs={linkifyLine([{ text, style: {} }])} cursorCol={null} />).container;

describe("Row URL linkification", () => {
  it("renders a URL in output as a new-tab anchor", () => {
    const a = renderRow("PR: https://github.com/o/r/pull/1").querySelector("a")!;
    expect(a.getAttribute("href")).toBe("https://github.com/o/r/pull/1");
    expect(a.getAttribute("target")).toBe("_blank");
    expect(a.getAttribute("rel")).toBe("noopener noreferrer");
    expect(a.textContent).toBe("https://github.com/o/r/pull/1");
  });
});
