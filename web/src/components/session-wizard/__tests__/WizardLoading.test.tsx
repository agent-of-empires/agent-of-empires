// @vitest-environment jsdom

import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import { WizardLoading } from "../WizardLoading";

describe("WizardLoading", () => {
  it("is a modal that takes focus and keeps Tab inside while the wizard chunk loads", () => {
    const outside = document.createElement("button");
    document.body.append(outside);
    outside.focus();
    const onClose = vi.fn();
    const { unmount } = render(<WizardLoading onClose={onClose} />);

    expect(screen.getByRole("dialog").getAttribute("aria-modal")).toBe("true");
    const close = screen.getByRole("button", { name: "Close" });
    expect(document.activeElement).toBe(close);

    // The trap cancels the Tab, so focus cannot leave for the dashboard.
    expect(fireEvent.keyDown(close, { key: "Tab" })).toBe(false);

    fireEvent.click(close);
    expect(onClose).toHaveBeenCalledOnce();
    unmount();
    expect(document.activeElement).toBe(outside);
    outside.remove();
  });
});
