// @vitest-environment jsdom

import { useRef } from "react";
import { afterEach, describe, expect, it } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";

import { useFocusTrap } from "../useFocusTrap";

afterEach(cleanup);

function Modal() {
  const ref = useRef<HTMLDivElement>(null);
  useFocusTrap(() => ref.current);
  return (
    <div ref={ref} role="dialog" aria-modal="true">
      <button>first</button>
      <input type="radio" name="pick" aria-label="unchecked" />
      <input type="radio" name="pick" aria-label="checked" defaultChecked />
      <button disabled>disabled</button>
      <div role="dialog" aria-modal="true">
        <button>nested</button>
      </div>
      <button>last</button>
      <input type="radio" name="unpicked" aria-label="unpicked first" />
      <input type="radio" name="unpicked" aria-label="unpicked second" />
      <fieldset disabled>
        <button>disabled by its fieldset</button>
      </fieldset>
    </div>
  );
}

const Page = ({ open }: { open: boolean }) => open && <Modal />;

const button = (name: string) => screen.getByRole("button", { name });
/** Presses Tab where focus is; true when the trap took the key. */
const tab = (shiftKey = false) => !fireEvent.keyDown(document.activeElement ?? document.body, { key: "Tab", shiftKey });

describe("useFocusTrap", () => {
  it("wraps at either end and leaves Tab between stops to the browser", () => {
    render(<Page open />);
    // A radio group with nothing picked is still one stop, entered at its first radio.
    const lastStop = screen.getByRole("radio", { name: "unpicked first" });
    lastStop.focus();
    expect(tab()).toBe(true);
    expect(document.activeElement).toBe(button("first"));
    expect(tab(true)).toBe(true);
    expect(document.activeElement).toBe(lastStop);
    for (const between of [screen.getByRole("radio", { name: "checked" }), button("last")]) {
      between.focus();
      expect(tab()).toBe(false);
    }
  });
});
