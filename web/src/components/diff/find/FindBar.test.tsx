// @vitest-environment jsdom
import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { FindBar } from "./FindBar";
import type { FindMatch, SearchableLine } from "./findMatches";

const LINES: SearchableLine[] = [
  { side: "old", lineNumber: 2, text: "beta" },
  { side: "new", lineNumber: 1, text: "alpha beta" },
  { side: "new", lineNumber: 2, text: "gamma beta" },
];

function setup() {
  const onJump = vi.fn<(m: FindMatch | null) => void>();
  const onClose = vi.fn();
  render(<FindBar lines={LINES} onJump={onJump} onClose={onClose} />);
  const input = screen.getByRole("textbox", {
    name: "Find in diff",
  }) as HTMLInputElement;
  return { onJump, onClose, input };
}

const IME_ENTER = [
  ["keyCode 229", { key: "Enter", keyCode: 229 }],
  ["isComposing", { key: "Enter", isComposing: true }],
] as const;

describe("FindBar", () => {
  it("steps forward on Enter and wraps backwards on Shift+Enter", () => {
    const { onJump, input } = setup();
    fireEvent.change(input, { target: { value: "beta" } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(screen.getByText("2/3")).toBeTruthy();
    const last = onJump.mock.calls.at(-1)?.[0];
    expect(last?.side).toBe("new");
    fireEvent.keyDown(input, { key: "Enter", shiftKey: true });
    fireEvent.keyDown(input, { key: "Enter", shiftKey: true });
    expect(screen.getByText("3/3")).toBeTruthy();
  });

  it.each(IME_ENTER)("ignores Enter while an IME composes (%s)", (_n, init) => {
    const { input } = setup();
    fireEvent.change(input, { target: { value: "beta" } });
    fireEvent.keyDown(input, init);
    expect(screen.getByText("1/3")).toBeTruthy();
    fireEvent.keyDown(input, { key: "Enter" });
    expect(screen.getByText("2/3")).toBeTruthy();
  });
});
