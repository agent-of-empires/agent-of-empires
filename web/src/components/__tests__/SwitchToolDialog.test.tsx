// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";

import { SwitchToolDialog } from "../sidebar/SwitchToolDialog";
import { toastBus } from "../../lib/toastBus";
import { jsonResponse, makeSession, makeWorkspace, openRowMenu } from "./fixtures";

const agent = (name: string, installed: boolean) => ({
  name,
  display_name: name.toUpperCase(),
  kind: "builtin",
  binary: name,
  host_only: false,
  installed,
  install_hint: "",
});

function stubApi(restart: Response) {
  const spy = vi.fn<typeof fetch>(async (url) =>
    String(url).startsWith("/api/agents")
      ? jsonResponse([agent("claude", true), agent("codex", true), agent("gemini", false)])
      : restart,
  );
  vi.stubGlobal("fetch", spy);
  return spy;
}

const restartCalls = (spy: ReturnType<typeof stubApi>) =>
  spy.mock.calls.filter(([url]) => String(url).endsWith("/restart"));

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  toastBus.handler = null;
});

describe("SwitchToolDialog", () => {
  it("lists installed tools, locks the current one, and restarts with only the chosen tool", async () => {
    const spy = stubApi(jsonResponse({}, 200));
    const info = vi.fn();
    toastBus.handler = { error: vi.fn(), info, push: vi.fn(), openLink: vi.fn() };
    const onClose = vi.fn();
    render(
      <SwitchToolDialog
        sessionId="s1"
        sessionTitle="work"
        currentTool="claude"
        isSandboxed={false}
        profile="work-profile"
        onClose={onClose}
      />,
    );

    expect(await screen.findByTestId("switch-tool-option-codex")).toBeTruthy();
    expect(screen.queryByTestId("switch-tool-option-gemini")).toBeNull();
    expect((screen.getByTestId("switch-tool-option-claude") as HTMLInputElement).disabled).toBe(true);
    expect((screen.getByTestId("switch-tool-confirm") as HTMLButtonElement).disabled).toBe(true);
    expect(screen.getByRole("dialog").textContent).toContain(
      "It resumes that agent's earlier conversation when the agent supports it and AoE saved its context, and starts fresh otherwise.",
    );
    expect(screen.getByRole("dialog").textContent).toContain(
      "Switching to another account of the same agent carries this conversation over when it can.",
    );
    expect(screen.getByRole("dialog").textContent).toContain(
      "AoE keeps the current agent's saved conversation when it can, so switching back resumes it if that agent supports it.",
    );

    fireEvent.click(screen.getByTestId("switch-tool-option-codex"));
    fireEvent.click(screen.getByTestId("switch-tool-confirm"));
    await vi.waitFor(() => expect(onClose).toHaveBeenCalledOnce());
    const [[url, init]] = restartCalls(spy);
    expect(url).toBe("/api/sessions/s1/restart");
    expect(init?.method).toBe("POST");
    expect(JSON.parse(init!.body as string)).toEqual({ tool: "codex" });
    expect(info).toHaveBeenCalled();
  });

  it("stays open and shows the server message on a refusal", async () => {
    const spy = stubApi(jsonResponse({ error: "start_failed", message: "codex is not installed" }, 500));
    const onClose = vi.fn();
    render(
      <SwitchToolDialog
        sessionId="s1"
        sessionTitle="work"
        currentTool="claude"
        isSandboxed={false}
        profile="work-profile"
        onClose={onClose}
      />,
    );

    fireEvent.click(await screen.findByTestId("switch-tool-option-codex"));
    fireEvent.click(screen.getByTestId("switch-tool-confirm"));
    expect((await screen.findByRole("alert")).textContent).toBe(
      "Couldn't switch the agent: codex is not installed. The switch may already have applied.",
    );
    expect(restartCalls(spy)).toHaveLength(1);
    expect(onClose).not.toHaveBeenCalled();
    // The tool may already have changed, so the original is no longer locked or marked current.
    const original = screen.getByTestId("switch-tool-option-claude") as HTMLInputElement;
    expect(original.disabled).toBe(false);
    expect(screen.getByRole("dialog").textContent).not.toContain("(current)");
  });

  it("lists the agents of the session's profile", async () => {
    const spy = stubApi(jsonResponse({}, 200));
    render(
      <SwitchToolDialog
        sessionId="s1"
        sessionTitle="work"
        currentTool="claude"
        isSandboxed={false}
        profile="work-profile"
        onClose={vi.fn()}
      />,
    );
    await screen.findByTestId("switch-tool-option-codex");
    const [[url]] = spy.mock.calls.filter(([u]) => String(u).startsWith("/api/agents"));
    expect(new URL(String(url), "http://x").searchParams.get("profile")).toBe("work-profile");
  });

  it("warns about container loss only for a sandboxed session", async () => {
    stubApi(jsonResponse({}, 200));
    const props = {
      sessionId: "s1",
      sessionTitle: "work",
      currentTool: "claude",
      profile: "default",
      onClose: vi.fn(),
    };
    const { rerender } = render(<SwitchToolDialog {...props} isSandboxed={false} />);
    await screen.findByTestId("switch-tool-option-codex");
    expect(screen.queryByTestId("switch-tool-container-warning")).toBeNull();
    rerender(<SwitchToolDialog {...props} isSandboxed />);
    expect(screen.getByTestId("switch-tool-container-warning").textContent).toContain("anything installed");
  });

  it("reports a refusal by toast when closed before the restart settles", async () => {
    let settle!: (r: Response) => void;
    const pending = new Promise<Response>((r) => (settle = r));
    const spy = vi.fn<typeof fetch>(async (url) =>
      String(url).startsWith("/api/agents") ? jsonResponse([agent("claude", true), agent("codex", true)]) : pending,
    );
    vi.stubGlobal("fetch", spy);
    const error = vi.fn();
    toastBus.handler = { error, info: vi.fn(), push: vi.fn(), openLink: vi.fn() };
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => {});
    const onClose = vi.fn();
    const { unmount } = render(
      <SwitchToolDialog
        sessionId="s1"
        sessionTitle="work"
        currentTool="claude"
        isSandboxed={false}
        profile="p"
        onClose={onClose}
      />,
    );

    fireEvent.click(await screen.findByTestId("switch-tool-option-codex"));
    fireEvent.click(screen.getByTestId("switch-tool-confirm"));
    await vi.waitFor(() => expect(restartCalls(spy)).toHaveLength(1));
    fireEvent.click(screen.getByText("Cancel"));
    expect(onClose).toHaveBeenCalledOnce();
    unmount();
    settle(jsonResponse({ error: "start_failed", message: "codex is not installed" }, 500));
    await vi.waitFor(() =>
      expect(error).toHaveBeenCalledWith(
        expect.stringContaining("codex is not installed. The switch may already have applied."),
      ),
    );
    expect(consoleError).not.toHaveBeenCalled();
    consoleError.mockRestore();
  });

  it("hides host-only agents from the row menu of an unmanaged worktree session", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn<typeof fetch>(async () =>
        jsonResponse([agent("claude", true), agent("codex", true), { ...agent("hostx", true), host_only: true }]),
      ),
    );
    openRowMenu(makeWorkspace("w", [makeSession({ id: "s1", view: "terminal", tool: "claude", has_worktree: true })]));
    fireEvent.click(screen.getByTestId("sidebar-context-menu-switch-agent"));
    expect(await screen.findByTestId("switch-tool-option-codex")).toBeTruthy();
    expect(screen.queryByTestId("switch-tool-option-hostx")).toBeNull();
  });

  it("hides host-only agents for a sandboxed session and lists them otherwise", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn<typeof fetch>(async () =>
        jsonResponse([agent("claude", true), agent("codex", true), { ...agent("hostx", true), host_only: true }]),
      ),
    );
    for (const [isSandboxed, listed] of [
      [true, false],
      [false, true],
    ] as const) {
      render(
        <SwitchToolDialog
          sessionId="s1"
          sessionTitle="work"
          currentTool="claude"
          isSandboxed={isSandboxed}
          hasWorktree={false}
          profile="work-profile"
          onClose={vi.fn()}
        />,
      );
      expect(await screen.findByTestId("switch-tool-option-codex")).toBeTruthy();
      expect(!!screen.queryByTestId("switch-tool-option-hostx")).toBe(listed);
      cleanup();
    }
  });
});
