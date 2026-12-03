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
  ])(
    "Install it reports $name and offers Install it again only when a retry can work",
    async ({ failure, offered }) => {
      const onInstall = vi.fn().mockResolvedValue(failure);
      render(
        <StructuredViewReason
          block="adapter_missing"
          name="Claude"
          installCommand="npm install -g acp-claude"
          installable
          canFix
          onOpenSettings={vi.fn()}
          onInstall={onInstall}
        />,
      );
      fireEvent.click(screen.getByRole("button", { name: "Install it" }));
      expect((await screen.findByRole("alert")).textContent).toBe(failure.message);
      expect(onInstall).toHaveBeenCalledOnce();
      expect(!!screen.queryByRole("button", { name: "Install it" })).toBe(offered);
      expect(!!screen.queryByRole("button", { name: "Show install command" })).toBe(!offered);
    },
  );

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
