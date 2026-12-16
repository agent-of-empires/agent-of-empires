// @vitest-environment jsdom
// Keyboard opening and Tab order need a real browser: tests/wizard-worktree-info.spec.ts.
import { afterEach, describe, expect, it } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { InfoPopover } from "../InfoPopover";

afterEach(cleanup);

function renderPopover() {
  render(
    <>
      <InfoPopover title="What's a worktree?">
        <a href="/settings/worktree">Worktree settings ›</a>
      </InfoPopover>
      <p>outside</p>
      <button type="button">wizard field</button>
    </>,
  );
  return screen.getByRole("button", { name: "What's a worktree?" });
}

const dialog = () => screen.queryByRole("dialog", { name: "What's a worktree?" });

describe("InfoPopover", () => {
  it("opens a dialog that takes focus, and a second click closes it", () => {
    const icon = renderPopover();
    expect(icon.getAttribute("aria-expanded")).toBe("false");
    fireEvent.click(icon);
    expect(dialog()).not.toBeNull();
    expect(document.activeElement).toBe(dialog());
    expect(icon.getAttribute("aria-expanded")).toBe("true");
    expect(icon.getAttribute("aria-controls")).toBe(dialog()!.id);
    fireEvent.click(icon);
    expect(dialog()).toBeNull();
  });
});
