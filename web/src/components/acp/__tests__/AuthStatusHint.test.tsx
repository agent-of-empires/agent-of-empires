// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";

vi.mock("../../../lib/api", () => ({ restartSession: vi.fn() }));

import { AuthStatusHint } from "../ComposerControls";
import type { SignInContext } from "../SignInPopover";

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

const chip = () => screen.queryByTestId("composer-auth-status");

describe("AuthStatusHint", () => {
  it("keeps the account email out of the rendered text", () => {
    render(
      <AuthStatusHint
        authStatus={{
          kind: "account",
          label: "Claude Max",
          account: { email: "someone@example.com", organization: "Acme", plan: "max" },
        }}
      />,
    );
    const el = chip()!;
    // The chip sits in every screenshot and screen share; details are hover only.
    expect(el.textContent).not.toContain("someone@example.com");
    expect(el.textContent).not.toContain("Acme");
    expect(el.getAttribute("aria-label")).toContain("someone@example.com");
    // Named and focusable, so keyboard and screen reader users reach the details.
    expect(screen.getByRole("img", { name: /someone@example\.com/ })).toBe(el);
    expect(el.tabIndex).toBe(0);
    fireEvent.focus(el);
    expect(screen.getByRole("tooltip").textContent).toContain("someone@example.com");
  });
});

describe("AuthStatusHint signed out", () => {
  const signIn = (over: Partial<SignInContext> = {}): SignInContext => ({
    sessionId: "s1",
    agent: "claude",
    agentName: "Claude Code",
    sandboxed: false,
    onOpenTerminal: vi.fn(),
    canRestart: true,
    ...over,
  });
  const renderSignedOut = (context?: SignInContext) =>
    render(<AuthStatusHint authStatus={{ kind: "none", label: "Not logged in" }} signIn={context} />);
  const trigger = () => screen.getByRole("button", { name: "Not logged in" });
  const dialog = () => screen.queryByRole("dialog");

  it.each([
    [true, "container"],
    [false, "host"],
  ])("Open Terminal in a Session sandboxed: %s opens its %s shell", (sandboxed, mode) => {
    const onOpenTerminal = vi.fn();
    renderSignedOut(signIn({ sandboxed, onOpenTerminal }));
    fireEvent.click(trigger());
    fireEvent.click(screen.getByRole("button", { name: "Open Terminal" }));
    expect(onOpenTerminal).toHaveBeenCalledWith(mode);
    expect(dialog()).toBeNull();
  });
});
