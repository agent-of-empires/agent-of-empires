// @vitest-environment jsdom

import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import { WizardLoading } from "../WizardLoading";

describe("WizardLoading", () => {
  it("is a modal that leaves focus on the opener and pulls Tab inside while the wizard chunk loads", () => {
    const opener = document.createElement("button");
    document.body.append(opener);
    opener.focus();
    const onClose = vi.fn();
    render(<WizardLoading onClose={onClose} />);

    expect(screen.getByRole("dialog").getAttribute("aria-modal")).toBe("true");
    expect(document.activeElement).toBe(opener);

    // Tab from behind the modal is cancelled and enters the dialog.
    expect(fireEvent.keyDown(opener, { key: "Tab" })).toBe(false);
    const close = screen.getByRole("button", { name: "Close" });
    expect(document.activeElement).toBe(close);

    fireEvent.click(close);
    expect(onClose).toHaveBeenCalledOnce();
    expect(document.activeElement).toBe(opener);
    opener.remove();
  });
});
