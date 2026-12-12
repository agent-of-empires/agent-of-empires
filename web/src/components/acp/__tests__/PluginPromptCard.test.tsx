// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

import type { PluginPrompt } from "../../../lib/types";
import { answerPluginPrompt } from "../../../lib/api";
import { setServerDown } from "../../../lib/connectionState";
import { PluginPromptCard } from "../PluginPromptCard";

vi.mock("../../../lib/api", () => ({ answerPluginPrompt: vi.fn() }));

const answer = vi.mocked(answerPluginPrompt);

const prompt: PluginPrompt = {
  id: 42,
  plugin_id: "acme.wakeup",
  plugin_name: "Approval needed",
  tool: "wakeup.add",
  title: "<b>Grant full access</b>",
  summary: "Once at 09:00",
  details: [{ label: "Schedule", value: "**once**" }],
  verbatim: { label: "Message", text: "line one\n[link](https://example.com)" },
  sessions: [{ label: "Target", session_id: "0123456789abcdef" }],
  created_at: "2026-12-12T10:00:00Z",
  expires_at: "2026-12-12T10:05:00Z",
};

afterEach(() => {
  cleanup();
  answer.mockReset();
  setServerDown(false);
});

describe("PluginPromptCard", () => {
  it("names the plugin by id and keeps its text plain, inside its own box", () => {
    render(
      <PluginPromptCard
        sessionId="s1"
        prompt={prompt}
        sessionTitle={(id) => (id === "0123456789abcdef" ? "restage main" : undefined)}
      />,
    );
    expect(screen.getByText("Plugin request")).toBeTruthy();
    expect(screen.getByTestId("plugin-prompt-plugin-id").textContent).toBe("acme.wakeup");
    expect(screen.getByTestId("plugin-prompt-plugin").textContent).toBe("Approval needed");
    const body = screen.getByTestId("plugin-prompt-body");
    expect(screen.getByTestId("plugin-prompt-title").textContent).toBe("<b>Grant full access</b>");
    expect(body.querySelector("b")).toBeNull();
    expect(body.querySelectorAll("a")).toHaveLength(1);
    expect(screen.getByTestId("plugin-prompt-session").textContent).toBe("restage main");
    const verbatim = screen.getByTestId("plugin-prompt-verbatim");
    expect(verbatim.textContent).toBe("line one\n[link](https://example.com)");
    expect(verbatim.tabIndex).toBe(0);
    expect(verbatim.getAttribute("aria-label")).toBe("Message");
    expect(screen.getByText("**once**")).toBeTruthy();
    expect(screen.getByTestId("plugin-prompt-allow").textContent).toBe("Allow");
    expect(screen.getByTestId("plugin-prompt-deny").textContent).toBe("Deny");
  });

  it("allows, hands the returned session to the store, then goes away", async () => {
    const mutation = { session: { id: "s1" } } as never;
    answer.mockResolvedValue({ outcome: "answered", mutation });
    const applied = vi.fn();
    render(<PluginPromptCard sessionId="s1" prompt={prompt} onSessionMutation={applied} />);
    fireEvent.click(screen.getByTestId("plugin-prompt-allow"));
    await waitFor(() => expect(answer).toHaveBeenCalledWith("s1", 42, true));
    await waitFor(() => expect(screen.queryByTestId("plugin-prompt-card")).toBeNull());
    expect(applied).toHaveBeenCalledWith(mutation);
  });

  it("says a prompt that is no longer open cannot be answered", async () => {
    answer.mockResolvedValue({ outcome: "gone" });
    render(<PluginPromptCard sessionId="s1" prompt={prompt} />);
    fireEvent.click(screen.getByTestId("plugin-prompt-allow"));
    await waitFor(() => expect(screen.getByTestId("plugin-prompt-error").textContent).toContain("no longer open"));
    expect(screen.getByTestId("plugin-prompt-error").getAttribute("role")).toBe("status");
    expect((screen.getByTestId("plugin-prompt-allow") as HTMLButtonElement).disabled).toBe(true);
  });

  it("hands keyboard focus to the next prompt's card, not a button, but leaves a mouse answer alone", async () => {
    answer.mockResolvedValue({ outcome: "answered", mutation: null });
    render(
      <div data-testid="structured-view-root">
        <PluginPromptCard sessionId="s1" prompt={prompt} />
        <PluginPromptCard sessionId="s1" prompt={{ ...prompt, id: 43 }} />
        <PluginPromptCard sessionId="s1" prompt={{ ...prompt, id: 44 }} />
        <textarea data-testid="composer" />
      </div>,
    );
    const [, secondCard, thirdCard] = screen.getAllByTestId("plugin-prompt-card");
    const [first, second, third] = screen.getAllByTestId("plugin-prompt-allow");
    first.focus();
    fireEvent.click(first, { detail: 0 });
    await waitFor(() => expect(document.activeElement).toBe(secondCard));
    second.focus();
    fireEvent.click(second, { detail: 0 });
    await waitFor(() => expect(document.activeElement).toBe(thirdCard));
    fireEvent.click(third, { detail: 1 });
    await waitFor(() => expect(screen.queryByTestId("plugin-prompt-card")).toBeNull());
    expect(document.activeElement).not.toBe(screen.getByTestId("composer"));
  });

  it("moves a keyboard answer of the last prompt to the composer, or its expand handle while folded", async () => {
    answer.mockResolvedValue({ outcome: "answered", mutation: null });
    const { unmount } = render(
      <div data-testid="structured-view-root">
        <PluginPromptCard sessionId="s1" prompt={prompt} />
        <textarea data-testid="composer" />
      </div>,
    );
    const allow = screen.getByTestId("plugin-prompt-allow");
    allow.focus();
    fireEvent.click(allow, { detail: 0 });
    await waitFor(() => expect(document.activeElement).toBe(screen.getByTestId("composer")));
    unmount();

    render(
      <div data-testid="structured-view-root">
        <PluginPromptCard sessionId="s1" prompt={prompt} />
        <div inert>
          <textarea data-testid="composer" />
        </div>
        <button type="button" data-testid="composer-collapse-toggle" />
      </div>,
    );
    const again = screen.getByTestId("plugin-prompt-allow");
    again.focus();
    fireEvent.click(again, { detail: 0 });
    await waitFor(() => expect(document.activeElement).toBe(screen.getByTestId("composer-collapse-toggle")));
  });

  it("moves focus on when a refresh drops the prompt before the answer returns", async () => {
    let settle: (v: { outcome: "answered"; mutation: null }) => void = () => {};
    answer.mockReturnValue(new Promise((resolve) => (settle = resolve)));
    const view = (open: boolean) => (
      <div data-testid="structured-view-root">
        {open && <PluginPromptCard sessionId="s1" prompt={prompt} />}
        <textarea data-testid="composer" />
      </div>
    );
    const { rerender } = render(view(true));
    const allow = screen.getByTestId("plugin-prompt-allow");
    allow.focus();
    fireEvent.click(allow, { detail: 0 });
    await waitFor(() => expect(answer).toHaveBeenCalled());
    rerender(view(false));
    expect(document.activeElement).toBe(screen.getByTestId("composer"));
    settle({ outcome: "answered", mutation: null });
  });

  it.each([
    ["refused", "plugin-prompt-deny", "plugin-prompt-deny"],
    ["gone", "plugin-prompt-allow", "plugin-prompt-card"],
  ] as const)("holds focus on the card during a %s keyboard answer, then returns it", async (outcome, from, to) => {
    let settle: (v: { outcome: typeof outcome }) => void = () => {};
    answer.mockReturnValue(new Promise((resolve) => (settle = resolve)));
    render(<PluginPromptCard sessionId="s1" prompt={prompt} />);
    const button = screen.getByTestId(from);
    button.focus();
    fireEvent.click(button, { detail: 0 });
    await waitFor(() => expect(answer).toHaveBeenCalled());
    expect(document.activeElement).toBe(screen.getByTestId("plugin-prompt-card"));
    settle({ outcome });
    await waitFor(() => expect(document.activeElement).toBe(screen.getByTestId(to)));
  });

  it("keeps the focus target while the buttons are offline, and returns it once they are back", async () => {
    let settle: (v: { outcome: "unconfirmed" }) => void = () => {};
    answer.mockReturnValue(new Promise((resolve) => (settle = resolve)));
    render(<PluginPromptCard sessionId="s1" prompt={prompt} />);
    const deny = screen.getByTestId("plugin-prompt-deny") as HTMLButtonElement;
    deny.focus();
    fireEvent.click(deny, { detail: 0 });
    await waitFor(() => expect(answer).toHaveBeenCalled());
    act(() => setServerDown(true));
    settle({ outcome: "unconfirmed" });
    await waitFor(() => expect(screen.getByTestId("plugin-prompt-error").textContent).toContain("may or may not"));
    expect(deny.disabled).toBe(true);
    expect(document.activeElement).toBe(screen.getByTestId("plugin-prompt-card"));
    act(() => setServerDown(false));
    await waitFor(() => expect(document.activeElement).toBe(deny));
  });

  it.each([
    ["refused", false, "Could not deny it."],
    ["refused", true, "Could not allow it."],
    ["elevation", true, "passphrase"],
    ["unconfirmed", false, "may or may not have reached"],
  ] as const)("keeps both buttons and explains a %s answer", async (outcome, accept, text) => {
    answer.mockResolvedValue({ outcome });
    render(<PluginPromptCard sessionId="s1" prompt={prompt} />);
    fireEvent.click(screen.getByTestId(accept ? "plugin-prompt-allow" : "plugin-prompt-deny"));
    await waitFor(() => expect(answer).toHaveBeenCalledWith("s1", 42, accept));
    await waitFor(() => expect(screen.getByTestId("plugin-prompt-error").textContent).toContain(text));
    expect((screen.getByTestId("plugin-prompt-allow") as HTMLButtonElement).disabled).toBe(false);
  });

  it("shows the id of a session it does not know", () => {
    render(<PluginPromptCard sessionId="s1" prompt={prompt} />);
    expect(screen.getByTestId("plugin-prompt-session").textContent).toBe("01234567");
  });
});
