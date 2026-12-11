// @vitest-environment jsdom

import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";

import { StructuredViewReason } from "../StructuredViewReason";

describe("StructuredViewReason", () => {
  it("shows an open install command only while the adapter is what's missing", () => {
    const props = {
      name: "Claude",
      installCommand: "npm i -g acp-claude",
      canFix: true,
      onOpenSettings: vi.fn(),
    };
    const { rerender } = render(<StructuredViewReason block="adapter_missing" {...props} />);
    fireEvent.click(screen.getByRole("button", { name: "Show install command" }));
    expect(screen.getByTestId("wizard-structured-install-command")).toBeTruthy();
    rerender(<StructuredViewReason block="not_allowed" {...props} />);
    expect(
      screen.queryByTestId("wizard-structured-install-command"),
      "the install command stayed under another reason",
    ).toBeNull();
  });

  it("points at doctor when aoe installs the adapter itself", () => {
    render(<StructuredViewReason block="adapter_missing" name="Claude" canFix onOpenSettings={vi.fn()} />);
    expect(screen.getByText(/Run aoe acp doctor there to see why\./)).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Show install command" })).toBeNull();
  });
});
