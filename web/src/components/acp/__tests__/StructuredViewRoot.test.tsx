// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, render, screen } from "@testing-library/react";

const mockKeyboard = vi.hoisted(() => ({
  current: { isMobile: false, keyboardOpen: false, keyboardHeight: 0 },
}));
vi.mock("../../../hooks/useMobileKeyboard", () => ({
  useMobileKeyboard: () => mockKeyboard.current,
}));

import { StructuredViewRoot } from "../StructuredView";

afterEach(() => {
  cleanup();
  window.localStorage.clear();
  mockKeyboard.current = { isMobile: false, keyboardOpen: false, keyboardHeight: 0 };
});

function renderRoot(keyboardHeight: number, active = true) {
  mockKeyboard.current = { isMobile: true, keyboardOpen: keyboardHeight > 0, keyboardHeight };
  render(
    <StructuredViewRoot active={active}>
      <div>child</div>
    </StructuredViewRoot>,
  );
  return screen.getByTestId("structured-view-root");
}

describe("StructuredViewRoot", () => {
  it.each([
    [280, "280px"],
    [0, ""],
    [-12, ""],
  ])("reserves keyboard height %s as bottom padding", (height, padding) => {
    expect(renderRoot(height).style.paddingBottom).toBe(padding);
  });
});
