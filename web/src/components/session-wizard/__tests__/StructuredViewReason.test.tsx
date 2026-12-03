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

  it("Install it runs the install, and a failure says why and falls back to the command", async () => {
    const onInstall = vi.fn().mockResolvedValue("npm failed: EACCES");
    render(
      <StructuredViewReason
        block="adapter_missing"
        name="Claude"
        installCommand="npm install -g acp-claude"
        canFix
        onOpenSettings={vi.fn()}
        onInstall={onInstall}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "Install it" }));
    expect((await screen.findByRole("alert")).textContent).toBe("npm failed: EACCES");
    expect(onInstall).toHaveBeenCalledOnce();
    expect(screen.queryByRole("button", { name: "Install it" })).toBeNull();
    expect(screen.getByRole("button", { name: "Show install command" })).toBeTruthy();
  });

  it("offers no Install it for an adapter npm can't install", () => {
    render(
      <StructuredViewReason
        block="adapter_missing"
        name="Kiro"
        installCommand="curl -fsSL https://example.test/install | bash"
        canFix
        onOpenSettings={vi.fn()}
        onInstall={vi.fn()}
      />,
    );
    expect(screen.queryByRole("button", { name: "Install it" })).toBeNull();
    expect(screen.getByRole("button", { name: "Show install command" })).toBeTruthy();
  });
});
