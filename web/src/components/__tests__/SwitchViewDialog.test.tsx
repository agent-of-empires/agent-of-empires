// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

import { SwitchViewDialog } from "../SwitchViewDialog";
import type { TerminalCheck } from "../../lib/api";

const fetchSpy = vi.fn();

const json = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } });
const check = (over: Partial<TerminalCheck> = {}): TerminalCheck => ({
  context: "continues",
  reason: null,
  agent: "claude",
  container: null,
  ...over,
});

beforeEach(() => vi.stubGlobal("fetch", fetchSpy));
afterEach(() => {
  cleanup();
  fetchSpy.mockReset();
  vi.unstubAllGlobals();
});

function setupStructured({ keepsContext = true, onConfirm = vi.fn().mockResolvedValue(undefined) } = {}) {
  const onCancel = vi.fn();
  const utils = render(
    <SwitchViewDialog
      sessionTitle="my-session"
      toStructured
      keepsContext={keepsContext}
      onConfirm={onConfirm}
      onCancel={onCancel}
    />,
  );
  return { ...utils, onConfirm, onCancel, confirm: screen.getByTestId("switch-view-confirm") as HTMLButtonElement };
}

async function setupTerminal(checkResponse: Response | Promise<Response> = json(check())) {
  fetchSpy.mockResolvedValueOnce(checkResponse);
  const onCancel = vi.fn();
  const onSwitched = vi.fn();
  const utils = render(
    <SwitchViewDialog
      sessionTitle="my-session"
      toStructured={false}
      sessionId="s-1"
      onSwitched={onSwitched}
      onCancel={onCancel}
    />,
  );
  const confirm = screen.getByTestId("switch-view-confirm") as HTMLButtonElement;
  return { ...utils, onCancel, onSwitched, confirm };
}

const disableCall = () => fetchSpy.mock.calls.find(([url]) => String(url).endsWith("/acp/disable"));

describe("SwitchViewDialog to structured", () => {
  it.each([
    [
      true,
      /Switch to structured view[\s\S]*continues in structured view when it has a saved transcript, otherwise it starts fresh/,
    ],
    [false, /fresh conversation/],
  ])("keepsContext=%s copy", (keepsContext, copy) => {
    expect(setupStructured({ keepsContext }).container.textContent).toMatch(copy);
  });

  it("is a focused modal; Enter confirms and Escape cancels", () => {
    const { confirm, onConfirm, onCancel } = setupStructured();
    expect(screen.getByRole("dialog", { name: /Switch to structured view/ }).getAttribute("aria-modal")).toBe("true");
    expect(document.activeElement).toBe(confirm);
    fireEvent.keyDown(document, { key: "Enter" });
    expect(onConfirm).toHaveBeenCalledTimes(1);
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onCancel).toHaveBeenCalledTimes(1);
  });

  it("cancels on an overlay click but not a panel click", () => {
    const { onCancel } = setupStructured();
    const dialog = screen.getByTestId("switch-view-dialog");
    fireEvent.click(dialog.firstElementChild!);
    expect(onCancel).not.toHaveBeenCalled();
    fireEvent.click(dialog);
    expect(onCancel).toHaveBeenCalledTimes(1);
  });

  it("re-enables confirm when onConfirm rejects", async () => {
    const { confirm, onConfirm } = setupStructured({ onConfirm: vi.fn().mockRejectedValue(new Error("boom")) });
    fireEvent.click(confirm);
    expect(onConfirm).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(confirm.disabled).toBe(false));
  });
});

describe("SwitchViewDialog to terminal", () => {
  it("disables confirm and focuses Cancel while the check loads; Enter is ignored and Escape works", async () => {
    const { confirm, onCancel } = await setupTerminal(new Promise<Response>(() => {}));
    expect(confirm.disabled).toBe(true);
    expect(document.activeElement).toBe(screen.getByRole("button", { name: "Cancel" }));
    expect(screen.getByRole("dialog").textContent).toMatch(/Checking/);
    expect(String(fetchSpy.mock.calls[0]![0])).toBe("/api/sessions/s-1/acp/terminal-check");
    fireEvent.keyDown(document.body, { key: "Enter" });
    expect(disableCall()).toBeUndefined();
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onCancel).toHaveBeenCalledTimes(1);
  });

  it("Enter confirms once the check has resolved", async () => {
    const { confirm, onSwitched } = await setupTerminal();
    await waitFor(() => expect(confirm.disabled).toBe(false));
    fetchSpy.mockResolvedValueOnce(json({ session_id: "s-1", view: "terminal" }));
    fireEvent.keyDown(document.body, { key: "Enter" });
    await waitFor(() => expect(onSwitched).toHaveBeenCalledTimes(1));
    const [url, init] = disableCall()!;
    expect(String(url)).toBe("/api/sessions/s-1/acp/disable");
    expect(init.method).toBe("POST");
    expect(JSON.parse(init.body)).toEqual({
      conversation: "continue",
      expected: { context: "continues", reason: null },
    });
  });

  it("moves focus to confirm when the check lands, so Enter confirms without user focus movement", async () => {
    const { confirm, onSwitched, onCancel } = await setupTerminal();
    await waitFor(() => expect(confirm.disabled).toBe(false));
    expect(document.activeElement).toBe(confirm);
    fetchSpy.mockResolvedValueOnce(json({ session_id: "s-1", view: "terminal" }));
    // A browser turns Enter on the focused button into a click.
    fireEvent.click(document.activeElement!);
    expect(onCancel).not.toHaveBeenCalled();
    await waitFor(() => expect(onSwitched).toHaveBeenCalledTimes(1));
    expect(disableCall()).toBeDefined();
  });

  it("keeps an explicit focus choice when the check lands", async () => {
    let resolve!: (r: Response) => void;
    const { confirm } = await setupTerminal(new Promise<Response>((r) => (resolve = r)));
    const cancel = screen.getByRole("button", { name: "Cancel" });
    cancel.blur();
    cancel.focus();
    resolve(json(check()));
    await waitFor(() => expect(confirm.disabled).toBe(false));
    expect(document.activeElement).toBe(cancel);
  });

  it.each([
    [
      "continues",
      check(),
      /conversation continues in the terminal/,
      { conversation: "continue", expected: { context: "continues", reason: null } },
    ],
    [
      "starts_fresh",
      check({ context: "starts_fresh", reason: "agent_not_resumable" }),
      /new conversation starts/,
      { conversation: "fresh", expected: { context: "starts_fresh", reason: "agent_not_resumable" } },
    ],
    [
      "command_decides",
      check({ context: "command_decides", reason: "command_selects_conversation" }),
      /own command picks/,
      { expected: { context: "command_decides", reason: "command_selects_conversation" } },
    ],
  ])("%s shows its copy and sends the matching request", async (_name, response, copy, body) => {
    const { confirm, onSwitched } = await setupTerminal(json(response));
    await waitFor(() => expect(confirm.disabled).toBe(false));
    expect(screen.getByRole("dialog").textContent).toMatch(copy);
    fetchSpy.mockResolvedValueOnce(json({ session_id: "s-1", view: "terminal" }));
    fireEvent.click(confirm);
    await waitFor(() => expect(onSwitched).toHaveBeenCalledTimes(1));
    const [url, init] = disableCall()!;
    expect(String(url)).toBe("/api/sessions/s-1/acp/disable");
    expect(init.method).toBe("POST");
    expect(JSON.parse(init.body)).toEqual(body);
  });

  it("blocked explains why and cannot be confirmed", async () => {
    const { confirm } = await setupTerminal(json(check({ context: "blocked", reason: "handoff_pending" })));
    await waitFor(() => expect(screen.getByRole("dialog").textContent).toMatch(/still finishing/));
    expect(confirm.disabled).toBe(true);
    expect(document.activeElement).toBe(screen.getByRole("button", { name: "Cancel" }));
    fireEvent.keyDown(document, { key: "Enter" });
    expect(disableCall()).toBeUndefined();
  });

  it("shows the check failure and keeps confirm disabled", async () => {
    const { confirm } = await setupTerminal(new Response("This Session isn't in Structured view", { status: 409 }));
    expect((await screen.findByRole("alert")).textContent).toMatch(/isn't in Structured view/);
    expect(confirm.disabled).toBe(true);
  });

  it("asks again with the new plan when the daemon refuses the confirmed one as changed", async () => {
    const { confirm, onSwitched } = await setupTerminal(
      json(check({ context: "starts_fresh", reason: "no_conversation_yet" })),
    );
    await waitFor(() => expect(confirm.disabled).toBe(false));
    expect(screen.getByRole("dialog").textContent).toMatch(/new conversation starts/);
    fetchSpy.mockResolvedValueOnce(
      new Response("What this switch does changed", { status: 409, headers: { "AoE-Error-Code": "plan_changed" } }),
    );
    fetchSpy.mockResolvedValueOnce(json(check()));
    fireEvent.click(confirm);
    await waitFor(() =>
      expect(screen.getByRole("dialog").textContent).toMatch(/conversation continues in the terminal/),
    );
    expect(JSON.parse(disableCall()![1].body)).toEqual({
      conversation: "fresh",
      expected: { context: "starts_fresh", reason: "no_conversation_yet" },
    });
    expect(screen.getByRole("alert").textContent).toBe("What this switch does changed");
    expect(onSwitched).not.toHaveBeenCalled();
    expect(confirm.disabled).toBe(false);

    fetchSpy.mockResolvedValueOnce(json({ session_id: "s-1", view: "terminal" }));
    fireEvent.click(confirm);
    await waitFor(() => expect(onSwitched).toHaveBeenCalledTimes(1));
    expect(screen.queryByRole("alert")).toBeNull();
    const disables = fetchSpy.mock.calls.filter(([url]) => String(url).endsWith("/acp/disable"));
    expect(JSON.parse(disables[1]![1].body)).toEqual({
      conversation: "continue",
      expected: { context: "continues", reason: null },
    });
  });

  it("asks again with the new plan when a command-decides switch is refused as changed", async () => {
    const { confirm, onSwitched } = await setupTerminal(
      json(check({ context: "command_decides", reason: "command_selects_conversation" })),
    );
    await waitFor(() => expect(confirm.disabled).toBe(false));
    fetchSpy.mockResolvedValueOnce(
      new Response("What this switch does changed", { status: 409, headers: { "AoE-Error-Code": "plan_changed" } }),
    );
    fetchSpy.mockResolvedValueOnce(json(check({ context: "starts_fresh", reason: "agent_not_resumable" })));
    fireEvent.click(confirm);
    await waitFor(() => expect(screen.getByRole("dialog").textContent).toMatch(/new conversation starts/));
    expect(JSON.parse(disableCall()![1].body)).toEqual({
      expected: { context: "command_decides", reason: "command_selects_conversation" },
    });
    expect(fetchSpy.mock.calls.filter(([url]) => String(url).endsWith("/acp/disable"))).toHaveLength(1);
    expect(screen.getByRole("alert").textContent).toBe("What this switch does changed");
    expect(onSwitched).not.toHaveBeenCalled();
  });

  it("shows the check failure in the dialog when the plan changed and the new check fails", async () => {
    const { confirm, onSwitched } = await setupTerminal();
    await waitFor(() => expect(confirm.disabled).toBe(false));
    fetchSpy.mockResolvedValueOnce(new Response("", { status: 409, headers: { "AoE-Error-Code": "plan_changed" } }));
    fetchSpy.mockResolvedValueOnce(new Response("Session is gone", { status: 409 }));
    fireEvent.click(confirm);
    expect((await screen.findByRole("alert")).textContent).toContain("Session is gone");
    expect(screen.getAllByRole("alert")).toHaveLength(1);
    expect(confirm.disabled).toBe(true);
    expect(onSwitched).not.toHaveBeenCalled();
  });

  it("ignores Escape and overlay clicks while the switch is pending, not after it fails", async () => {
    const { confirm, onCancel } = await setupTerminal();
    await waitFor(() => expect(confirm.disabled).toBe(false));
    let resolveDisable!: (r: Response) => void;
    fetchSpy.mockReturnValueOnce(new Promise<Response>((r) => (resolveDisable = r)));
    fireEvent.click(confirm);
    await waitFor(() => expect(disableCall()).toBeDefined());
    fireEvent.keyDown(document, { key: "Escape" });
    fireEvent.click(screen.getByTestId("switch-view-dialog"));
    expect(onCancel).not.toHaveBeenCalled();

    resolveDisable(new Response("nope", { status: 409 }));
    await waitFor(() => expect(screen.getByRole("alert").textContent).toBe("nope"));
    await waitFor(() => expect(confirm.disabled).toBe(false));
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onCancel).toHaveBeenCalledTimes(1);
  });

  it("stays open and shows the server message when the switch fails, then allows a retry", async () => {
    const { confirm, onSwitched, onCancel } = await setupTerminal();
    await waitFor(() => expect(confirm.disabled).toBe(false));
    fetchSpy.mockResolvedValueOnce(new Response("Run set-session-id first", { status: 409 }));
    fireEvent.click(confirm);
    expect((await screen.findByRole("alert")).textContent).toBe("Run set-session-id first");
    expect(confirm.disabled).toBe(false);
    expect(onSwitched).not.toHaveBeenCalled();
    expect(onCancel).not.toHaveBeenCalled();

    fetchSpy.mockResolvedValueOnce(new Response("", { status: 500 }));
    fireEvent.click(confirm);
    await waitFor(() => expect(screen.getByRole("alert").textContent).toBe("Failed to switch to terminal"));
  });
});
