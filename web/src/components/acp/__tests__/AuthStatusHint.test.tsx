// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";

vi.mock("../../../lib/clipboard", () => ({ writeClipboard: vi.fn(() => Promise.resolve(true)) }));
vi.mock("../../../lib/api", () => ({ restartSession: vi.fn() }));

import { AuthStatusHint } from "../ComposerControls";
import type { SignInContext } from "../SignInPopover";
import { restartSession } from "../../../lib/api";

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
  vi.unstubAllGlobals();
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

  it("is a button that opens the Agent's sign-in steps", () => {
    renderSignedOut(signIn());
    const button = trigger();
    // A native button, so Enter and Space open it too.
    expect(button.tagName).toBe("BUTTON");
    expect(button.getAttribute("type")).toBe("button");
    expect(button.getAttribute("aria-haspopup")).toBe("dialog");
    expect(button.getAttribute("aria-expanded")).toBe("false");
    // It reports the identity, so it must not claim a credential failed.
    expect(button.getAttribute("aria-describedby")).toBeTruthy();
    expect(document.getElementById(button.getAttribute("aria-describedby")!)!.textContent).not.toMatch(
      /invalid|expired/i,
    );

    fireEvent.click(button);
    expect(button.getAttribute("aria-expanded")).toBe("true");
    // Focus enters the dialog, so a screen reader announces it.
    expect(document.activeElement).toBe(screen.getByRole("dialog", { name: "Claude Code isn't signed in" }));
    expect(screen.getByTestId("sign-in-command").textContent).toBe("claude auth login");
    expect(dialog()!.textContent).toContain("host terminal");
    expect(dialog()!.textContent).toContain("ANTHROPIC_API_KEY");
  });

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

  it("Restart Agent restarts the Session once and says why it failed", async () => {
    let answer!: (r: { ok: boolean; message?: string }) => void;
    vi.mocked(restartSession).mockReturnValueOnce(new Promise((r) => (answer = r)));
    renderSignedOut(signIn());
    fireEvent.click(trigger());
    fireEvent.click(screen.getByRole("button", { name: "Restart Agent" }));
    const busy = screen.getByRole("button", { name: "Restarting…" }) as HTMLButtonElement;
    expect(busy.disabled).toBe(true);
    fireEvent.click(busy);
    expect(restartSession).toHaveBeenCalledTimes(1);
    expect(restartSession).toHaveBeenCalledWith("s1");
    await act(async () => answer({ ok: false, message: "session is busy" }));
    expect(screen.getByRole("status").textContent).toBe("Couldn't restart the Agent: session is busy");
    expect(screen.getByRole("button", { name: "Restart Agent" })).toBeTruthy();
  });
});
