// @vitest-environment jsdom
import { fireEvent, render } from "@testing-library/react";
import { createElement, type KeyboardEvent as ReactKeyboardEvent } from "react";
import { describe, expect, it, vi } from "vitest";

import { isImeComposing } from "../ime";

describe("isImeComposing", () => {
  it.each([
    ["isComposing", true, 13, true],
    ["keyCode 229", false, 229, true],
    ["plain Enter", false, 13, false],
  ])("handles %s in native and React events", (_name, isComposing, keyCode, expected) => {
    const init = { key: "Enter", isComposing, keyCode, bubbles: true };
    const event = new KeyboardEvent("keydown", init);
    expect(isImeComposing(event)).toBe(expected);

    const onKeyDown = vi.fn((reactEvent: ReactKeyboardEvent) => isImeComposing(reactEvent));
    const { getByRole, unmount } = render(createElement("button", { onKeyDown }));
    fireEvent(getByRole("button"), event);
    expect(onKeyDown).toHaveReturnedWith(expected);
    unmount();
  });
});
