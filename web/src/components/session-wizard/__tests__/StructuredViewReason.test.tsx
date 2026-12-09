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

  it.each([
    { name: "a refusal", failure: { message: "Couldn't download Node.", retry: false }, offered: false },
    {
      name: "a passphrase prompt",
      failure: { message: "Confirm your passphrase, then install again.", retry: true },
      offered: true,
    },
  ])("Install it reports $name and offers Install it again only when a retry can work", ({ failure, offered }) => {
    render(
      <StructuredViewReason
        block="adapter_missing"
        name="Claude"
        installCommand="npm install -g acp-claude"
        installable
        canFix
        onOpenSettings={vi.fn()}
        installError={failure}
        onInstall={vi.fn()}
      />,
    );
    expect(screen.getByRole("alert").textContent).toBe(failure.message);
    expect(!!screen.queryByRole("button", { name: "Install it" })).toBe(offered);
    expect(!!screen.queryByRole("button", { name: "Show install command" })).toBe(!offered);
  });

  it("Install it keeps focus while installing and ignores a second click", () => {
    const onInstall = vi.fn();
    const props = { block: "adapter_missing" as const, name: "Claude", installable: true, canFix: true };
    const { rerender } = render(<StructuredViewReason {...props} onOpenSettings={vi.fn()} onInstall={onInstall} />);
    const status = screen.getByRole("status");
    expect(status.textContent).toBe("");
    const button = screen.getByRole("button", { name: "Install it" });
    button.focus();
    fireEvent.click(button);
    expect(onInstall).toHaveBeenCalledOnce();
    rerender(<StructuredViewReason {...props} onOpenSettings={vi.fn()} installing onInstall={onInstall} />);
    const pending = screen.getByRole("button", { name: "Installing…" });
    expect(pending.getAttribute("aria-disabled")).toBe("true");
    expect(document.activeElement).toBe(pending);
    expect(screen.getByRole("status"), "progress went to a new, unannounced region").toBe(status);
    expect(status.textContent).toBe("Installing Claude's ACP adapter…");
    fireEvent.click(pending);
    expect(onInstall).toHaveBeenCalledOnce();
  });

  it("offers no Install it for an adapter aoe doesn't pin", () => {
    render(
      <StructuredViewReason
        block="adapter_missing"
        name="Gemini"
        installCommand="npm install -g @google/gemini-cli"
        canFix
        onOpenSettings={vi.fn()}
        onInstall={vi.fn()}
      />,
    );
    expect(screen.queryByRole("button", { name: "Install it" })).toBeNull();
    expect(screen.getByRole("button", { name: "Show install command" })).toBeTruthy();
  });
});
