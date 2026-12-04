// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, render, screen } from "@testing-library/react";
import { TerminalTypingBar } from "../TerminalTypingBar";
import { EMPTY_TYPED_LINE } from "../../lib/typedLine";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("TerminalTypingBar", () => {
  it("keeps the line's end in view when the bar narrows with the same line, as a phone rotation does", () => {
    const observers: (() => void)[] = [];
    vi.stubGlobal(
      "ResizeObserver",
      class {
        constructor(callback: () => void) {
          observers.push(callback);
        }
        observe() {}
        disconnect() {}
      },
    );
    let clientWidth = 300;
    vi.spyOn(HTMLElement.prototype, "offsetWidth", "get").mockReturnValue(250);
    vi.spyOn(HTMLElement.prototype, "clientWidth", "get").mockImplementation(() => clientWidth);
    render(
      <TerminalTypingBar
        title="api"
        waiting={false}
        keyboardOpen
        typed={{ ...EMPTY_TYPED_LINE, text: "a line that fits in landscape" }}
        disabled={false}
        onOpen={() => {}}
        onClose={() => {}}
      />,
    );
    const line = screen.getByTestId("terminal-typing-line");
    expect(line.className, "fits").not.toContain("justify-end");
    clientWidth = 200;
    act(() => observers.forEach((notify) => notify()));
    expect(line.className, "overflows after narrowing").toContain("justify-end");
  });
});
