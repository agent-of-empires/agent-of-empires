// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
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

  it.each([
    { case: "keyboard closed", keyboardOpen: false, disabled: false, masked: false, given: true, shown: true },
    { case: "keyboard open", keyboardOpen: true, disabled: false, masked: false, given: true, shown: true },
    { case: "not connected", keyboardOpen: false, disabled: true, masked: false, given: true, shown: false },
    { case: "password prompt", keyboardOpen: true, disabled: false, masked: true, given: true, shown: false },
    { case: "key row has Compose", keyboardOpen: false, disabled: false, masked: false, given: false, shown: false },
  ])("offers Compose: $case", ({ keyboardOpen, disabled, masked, given, shown }) => {
    const onCompose = vi.fn();
    render(
      <TerminalTypingBar
        title="api"
        waiting={false}
        keyboardOpen={keyboardOpen}
        typed={{ ...EMPTY_TYPED_LINE, masked }}
        disabled={disabled}
        onOpen={() => {}}
        onClose={() => {}}
        onCompose={given ? onCompose : undefined}
      />,
    );
    const compose = screen.queryByRole("button", { name: "Compose" });
    if (!shown) return expect(compose).toBeNull();
    fireEvent.click(compose!);
    expect(onCompose).toHaveBeenCalledTimes(1);
  });
});
