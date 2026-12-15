// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { TerminalTypingBar } from "../TerminalTypingBar";

afterEach(cleanup);

const props = {
  title: "api",
  waiting: false,
  keyboardOpen: false,
  disabled: false,
  secretPrompt: false,
  onOpen: () => {},
  onClose: () => {},
};

describe("TerminalTypingBar", () => {
  it.each([
    { case: "keyboard closed", keyboardOpen: false, disabled: false, secretPrompt: false, given: true, shown: true },
    { case: "keyboard open", keyboardOpen: true, disabled: false, secretPrompt: false, given: true, shown: true },
    { case: "not connected", keyboardOpen: false, disabled: true, secretPrompt: false, given: true, shown: false },
    { case: "password prompt", keyboardOpen: true, disabled: false, secretPrompt: true, given: true, shown: false },
    {
      case: "key row has Compose",
      keyboardOpen: false,
      disabled: false,
      secretPrompt: false,
      given: false,
      shown: false,
    },
    {
      case: "saved draft",
      keyboardOpen: false,
      disabled: false,
      secretPrompt: false,
      given: true,
      shown: true,
      draft: true,
    },
    {
      case: "saved draft at a password prompt",
      keyboardOpen: false,
      disabled: false,
      secretPrompt: true,
      given: true,
      shown: false,
      draft: true,
    },
  ])("offers Compose: $case", ({ keyboardOpen, disabled, secretPrompt, given, shown, draft = false }) => {
    const onCompose = vi.fn();
    render(
      <TerminalTypingBar
        {...props}
        keyboardOpen={keyboardOpen}
        disabled={disabled}
        secretPrompt={secretPrompt}
        onCompose={given ? onCompose : undefined}
        hasDraft={draft}
      />,
    );
    const compose = screen.queryByRole("button", { name: draft ? "Compose, draft saved. Tap to continue" : "Compose" });
    if (!shown) return expect(screen.queryByRole("button", { name: /^Compose/ })).toBeNull();
    expect(compose!.textContent).toBe(draft ? "Draft" : "Compose");
    fireEvent.click(compose!);
    expect(onCompose).toHaveBeenCalledTimes(1);
  });

  it("puts the joystick last, after Compose, with the keyboard closed or open", () => {
    for (const keyboardOpen of [false, true]) {
      render(
        <TerminalTypingBar
          {...props}
          keyboardOpen={keyboardOpen}
          onCompose={() => {}}
          joystick={<button type="button">Arrow keys</button>}
        />,
      );
      const row = document.querySelector("[data-terminal-typing-bar]")!;
      const names = [...row.querySelectorAll("button")].map((b) => b.getAttribute("aria-label") ?? b.textContent);
      expect(names.slice(-2), `keyboard ${keyboardOpen ? "open" : "closed"}`).toEqual(["Compose", "Arrow keys"]);
      cleanup();
    }
  });

  it("does nothing on a tap before the socket opens", () => {
    const onOpen = vi.fn();
    render(<TerminalTypingBar {...props} disabled onOpen={onOpen} />);
    fireEvent.click(screen.getByRole("button", { name: /^Type in terminal/ }));
    expect(onOpen).not.toHaveBeenCalled();
  });
});
