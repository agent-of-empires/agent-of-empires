// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";

vi.mock("../../../lib/api", () => ({ restartSession: vi.fn() }));

import { AuthStatusHint } from "../ComposerControls";
import type { SignInContext } from "../SignInPopover";
import { unansweredPromptId } from "../signInSteps";
import { emptyAcpState, type AcpState, type ActivityRow, type QueuedPrompt } from "../../../lib/acpTypes";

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

  it("opens by itself once for each message left unanswered, without taking the focus", () => {
    const hint = (id: string | null, reported = true) => (
      <AuthStatusHint
        authStatus={reported ? { kind: "none", label: "Not logged in" } : null}
        signIn={signIn({ unansweredPromptId: id })}
      />
    );
    const view = render(hint(null));
    expect(dialog()).toBeNull();
    view.rerender(hint("p-1"));
    expect(dialog()).not.toBeNull();
    expect(screen.getByRole("alert").textContent).toContain("Claude Code isn't signed in, so it didn't answer.");
    expect(document.activeElement).toBe(document.body);
    fireEvent.mouseDown(document.body);
    view.rerender(hint("p-1"));
    expect(dialog()).toBeNull();
    // A restarted Agent reports its sign-in again.
    view.rerender(hint("p-1", false));
    view.rerender(hint("p-1"));
    expect(trigger()).toBeTruthy();
    expect(dialog()).toBeNull();
    view.rerender(hint(null));
    view.rerender(hint("p-2"));
    expect(dialog()).not.toBeNull();
    fireEvent.keyDown(document.body, { key: "Escape" });
    expect(dialog()).toBeNull();
    // Opened by the user before the message turned out unanswered.
    view.rerender(hint(null));
    fireEvent.click(trigger());
    view.rerender(hint("p-3"));
    fireEvent.mouseDown(document.body);
    expect(dialog()).toBeNull();
    // Opened by the user, the steps take the focus.
    fireEvent.click(trigger());
    expect(document.activeElement).toBe(dialog());
    expect(screen.queryByRole("alert")).toBeNull();
  });
});

describe("unansweredPromptId", () => {
  const row = (kind: ActivityRow["kind"], over: Partial<ActivityRow> = {}): ActivityRow => ({
    id: `${kind}-1`,
    kind,
    text: "t",
    at: "t",
    ...over,
  });
  const prompt = row("user_prompt", { id: "p-1" });

  it.each<[string, Partial<AcpState>, string | null]>([
    ["nothing sent yet", {}, null],
    ["the last message has no answer", { activity: [row("message"), prompt] }, "p-1"],
    ["a notice follows it", { activity: [prompt, row("notice")] }, "p-1"],
    ["the Agent answered", { activity: [prompt, row("message")] }, null],
    ["the Daemon refused it", { activity: [prompt], optimisticRows: [{ ...prompt, notSent: true }] }, null],
    ["the Daemon labelled it Not sent", { activity: [{ ...prompt, notSent: true }] }, null],
    ["its turn still runs", { activity: [prompt], turnActive: true }, null],
    ["the startup error banner shows its own steps", { activity: [prompt], startupError: "refused" }, null],
    ["another message waits to be sent", { activity: [prompt], queuedPrompts: [{} as QueuedPrompt] }, null],
  ])("%s", (_label, state, id) => {
    expect(unansweredPromptId({ ...emptyAcpState(), ...state })).toBe(id);
  });
});
