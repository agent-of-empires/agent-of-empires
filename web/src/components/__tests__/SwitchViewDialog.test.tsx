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

function setupStructured() {
  const onConfirm = vi.fn().mockResolvedValue(undefined);
  const onCancel = vi.fn();
  const utils = render(
    <SwitchViewDialog sessionTitle="my-session" toStructured keepsContext onConfirm={onConfirm} onCancel={onCancel} />,
  );
  return { ...utils, onConfirm, onCancel, confirm: screen.getByTestId("switch-view-confirm") as HTMLButtonElement };
}

async function setupTerminal(checkResponse: Response | Promise<Response> = json(check())) {
  fetchSpy.mockResolvedValueOnce(checkResponse);
  const onCancel = vi.fn();
  const onSwitched = vi.fn();
  const onConfirm = vi.fn();
  const refreshSession = vi.fn<(id: string) => Promise<boolean>>().mockResolvedValue(true);
  const dialog = (building = false) => (
    <SwitchViewDialog
      sessionTitle="my-session"
      toStructured={false}
      sessionId="s-1"
      isSandboxed
      building={building}
      refreshSession={refreshSession}
      onConfirm={onConfirm}
      onSwitched={onSwitched}
      onCancel={onCancel}
    />
  );
  const { rerender } = render(dialog());
  const confirm = screen.getByTestId("switch-view-confirm") as HTMLButtonElement;
  return { onCancel, onConfirm, onSwitched, refreshSession, confirm, showBuild: () => rerender(dialog(true)) };
}

const disableCall = () => fetchSpy.mock.calls.find(([url]) => String(url).endsWith("/acp/disable"));

describe("SwitchViewDialog to structured", () => {
  it("is a focused modal; Enter confirms and Escape cancels", () => {
    const { confirm, onConfirm, onCancel } = setupStructured();
    expect(screen.getByRole("dialog", { name: /Switch to structured view/ }).getAttribute("aria-modal")).toBe("true");
    expect(document.activeElement).toBe(confirm);
    fireEvent.keyDown(document, { key: "Enter" });
    expect(onConfirm).toHaveBeenCalledTimes(1);
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onCancel).toHaveBeenCalledTimes(1);
  });
});

describe("SwitchViewDialog to terminal", () => {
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

  it("asks again with the new plan when the daemon refuses the confirmed one as changed", async () => {
    const { confirm, onSwitched, refreshSession } = await setupTerminal(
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
    expect(refreshSession).not.toHaveBeenCalled();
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

  it.each(["previous_probe_failed", "previous_probe_failed_in_sandbox_transcript"])(
    "offers explicit Fresh after %s without dropping the confirmed plan guard",
    async (cause) => {
      const data = check({ reason: "earlier_conversation" });
      const { confirm, onSwitched } = await setupTerminal(json(data));
      await waitFor(() => expect(confirm.disabled).toBe(false));
      fetchSpy.mockResolvedValueOnce(
        new Response("The previous Terminal resume probe failed. Choose Fresh explicitly.", {
          status: 409,
          headers: { "AoE-Error-Code": "managed_resume_refused", "AoE-Managed-Resume-Cause": cause },
        }),
      );
      fireEvent.click(confirm);

      const fresh = await screen.findByRole("button", { name: "Fresh" });
      expect(screen.getByRole("alert").textContent).toContain("Choose Fresh explicitly.");
      expect(document.activeElement).toBe(screen.getByRole("button", { name: "Cancel" }));
      fireEvent.keyDown(document, { key: "Enter" });
      expect(fetchSpy).toHaveBeenCalledTimes(2);
      expect(onSwitched).not.toHaveBeenCalled();

      fetchSpy.mockResolvedValueOnce(json({ session_id: "s-1", view: "terminal" }));
      fireEvent.click(fresh);
      await waitFor(() => expect(onSwitched).toHaveBeenCalledTimes(1));
      const disables = fetchSpy.mock.calls.filter(([url]) => String(url).endsWith("/acp/disable"));
      expect(disables.map(([, init]) => JSON.parse(init.body))).toEqual([
        { conversation: "continue", expected: { context: data.context, reason: data.reason } },
        {
          conversation: "fresh",
          expected: { context: data.context, reason: data.reason },
          preserve_native_history: true,
        },
      ]);
    },
  );

  it("still dismisses a switch that starts fresh when its sandbox image begins building", async () => {
    const { confirm, onCancel, showBuild } = await setupTerminal(
      json(check({ context: "starts_fresh", reason: "no_conversation_yet" })),
    );
    await waitFor(() => expect(confirm.disabled).toBe(false));
    fetchSpy.mockReturnValueOnce(new Promise<Response>(() => {}));
    fireEvent.click(confirm);
    await waitFor(() => expect(disableCall()).toBeDefined());
    expect(onCancel).not.toHaveBeenCalled();
    showBuild();
    expect(onCancel).toHaveBeenCalledTimes(1);
  });

  it.each(["lost reply", "HTTP 504"])("refreshes before showing an unknown outcome after %s", async (fault) => {
    const { confirm, onConfirm, onSwitched, onCancel, refreshSession } = await setupTerminal();
    await waitFor(() => expect(confirm.disabled).toBe(false));
    const readback = Promise.withResolvers<boolean>();
    refreshSession.mockReturnValueOnce(readback.promise);
    const proxyReply =
      fault === "HTTP 504"
        ? new Response("<h1>Gateway Timeout</h1>", { status: 504, headers: { "Content-Type": "text/html" } })
        : null;
    if (proxyReply) fetchSpy.mockResolvedValueOnce(proxyReply);
    else fetchSpy.mockRejectedValueOnce(new TypeError("connection closed"));

    fireEvent.click(confirm);
    await waitFor(() => expect(screen.getByRole("status").textContent?.trim()).toBe("Refreshing Session..."));
    expect(refreshSession).toHaveBeenCalledExactlyOnceWith("s-1");
    expect(screen.queryByRole("alert")).toBeNull();
    expect(confirm.disabled).toBe(true);
    fireEvent.click(confirm);
    fireEvent.keyDown(document, { key: "Enter" });
    expect(onConfirm).toHaveBeenCalledTimes(1);

    readback.resolve(true);
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("The switch outcome is unknown");
    expect(alert.textContent).toContain("Check the refreshed Session.");
    expect(confirm.disabled).toBe(true);
    fireEvent.click(confirm);
    fireEvent.keyDown(document, { key: "Enter" });
    const posts = fetchSpy.mock.calls.filter(([, init]) => init?.method === "POST");
    expect(posts.map(([url]) => url)).toEqual(["/api/sessions/s-1/acp/disable"]);
    expect(refreshSession).toHaveBeenCalledTimes(1);
    expect(onConfirm).toHaveBeenCalledTimes(1);
    expect(onSwitched).not.toHaveBeenCalled();
    expect(onCancel).not.toHaveBeenCalled();
    if (proxyReply) expect(proxyReply.bodyUsed).toBe(false);
  });

  it("stays open and shows the server message when the switch fails, then allows a retry", async () => {
    const { confirm, onSwitched, onCancel } = await setupTerminal();
    await waitFor(() => expect(confirm.disabled).toBe(false));
    fetchSpy.mockResolvedValueOnce(new Response("Run set-session-id first", { status: 409 }));
    fireEvent.click(confirm);
    expect((await screen.findByRole("alert")).textContent).toBe("Run set-session-id first");
    expect(screen.queryByRole("button", { name: "Fresh" })).toBeNull();
    expect(confirm.disabled).toBe(false);
    expect(onSwitched).not.toHaveBeenCalled();
    expect(onCancel).not.toHaveBeenCalled();

    fetchSpy.mockResolvedValueOnce(new Response("", { status: 500 }));
    fireEvent.click(confirm);
    await waitFor(() => expect(screen.getByRole("alert").textContent).toBe("Failed to switch to terminal"));
  });
});
