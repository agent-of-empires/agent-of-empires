// @vitest-environment jsdom
//
// Shared wrapper around per-kind tool-card bodies that surfaces the
// adapter's failure reason on err status. Without it, EditToolCard
// and similar drop the error text on the floor and the only signal
// is a tiny status dot.
//
// The parsing helper (parseToolError / describeToolErrorTag) is
// covered by toolErrorParse.test.ts; this spec pins what the wrapper
// does with the parser output.

import { afterEach, describe, expect, it } from "vitest";
import { cleanup, render } from "@testing-library/react";

import { ToolErrorBody } from "./ToolErrorBody";

afterEach(() => {
  cleanup();
});

describe("ToolErrorBody", () => {
  it("on err, shows the unwrapped body with linebreaks and the attempted action collapsed", () => {
    const { getByText, container } = render(
      <ToolErrorBody status="err" errorText={"<tool_use_error>line one\nline two</tool_use_error>"}>
        <div>attempted body</div>
      </ToolErrorBody>,
    );
    expect(getByText(/tool failed/i)).toBeTruthy();
    expect(getByText("agent-reported error")).toBeTruthy();
    expect(container.querySelector("pre")?.textContent).toBe("line one\nline two");
    expect(getByText(/Show attempted action/i)).toBeTruthy();
    expect(container.querySelector("details")?.hasAttribute("open")).toBe(false);
  });
});
