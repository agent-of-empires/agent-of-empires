// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";

import { RefreshSessionContext, SandboxImageBuildingContext, SessionTitleContext } from "../dialogHooks";
import { SwitchAgentModal } from "./SwitchAgentModal";
import { reportError } from "../../lib/toastBus";

vi.mock("../../lib/toastBus", () => ({ reportError: vi.fn() }));

vi.mock("../../lib/api", () => ({
  // The server's display names, which the modal's copy uses.
  fetchAgents: vi.fn(() =>
    Promise.resolve(
      [
        ["claude", "Claude Code"],
        ["codex", "Codex"],
        ["opencode", "OpenCode"],
        ["gemini", "Gemini CLI"],
      ].map(([name, display_name]) => ({ name, display_name })),
    ),
  ),
  fetchAcpAgents: vi.fn(),
  switchAcpAgent: vi.fn(),
  fetchContextPrimer: vi.fn(),
}));

import { fetchAcpAgents, fetchContextPrimer, switchAcpAgent } from "../../lib/api";

const mockFetchAgents = vi.mocked(fetchAcpAgents);
const mockSwitch = vi.mocked(switchAcpAgent);
const mockPrimer = vi.mocked(fetchContextPrimer);

type SwitchFailure = { ok: false; outcomeUnknown?: true };

beforeEach(() => {
  vi.clearAllMocks();
  mockFetchAgents.mockResolvedValue([
    {
      name: "claude",
      description: "Claude (Sonnet)",
      command: "claude-agent-acp",
    },
    { name: "codex", description: "OpenAI Codex", command: "codex-acp" },
    { name: "opencode", description: "OpenCode", command: "opencode-acp" },
    {
      name: "gemini",
      description: "Gemini CLI",
      command: "gemini",
      lifecycle: { state: "deprecated", since: "2026-06-18", note: "consumer accounts cut off", replacement: null },
    },
    {
      name: "legacy",
      description: "Legacy backend",
      command: "legacy-acp",
      lifecycle: { state: "deprecated", since: "2026-01-01", note: "upstream shut down", replacement: null },
    },
  ]);
  mockSwitch.mockResolvedValue({
    ok: true,
    data: {
      session_id: "s-1",
      agent: "codex",
      before_seq: 41,
      switch_seq: 42,
      status: "switched",
    },
  });
  mockPrimer.mockResolvedValue({
    primer: "user: hi\nagent: hello",
    included_event_count: 2,
    included_turn_count: 1,
    truncated: false,
    max_chars: 4_000,
    unprocessed_prompt: "deploy the thing",
  });
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

function mount(
  props?: Partial<React.ComponentProps<typeof SwitchAgentModal>>,
  refreshSession: React.ContextType<typeof RefreshSessionContext> = null,
) {
  const onClose = vi.fn();
  const onPrefill = vi.fn();
  const utils = render(
    <RefreshSessionContext.Provider value={refreshSession}>
      <SwitchAgentModal
        open
        sessionId="s-1"
        sessionTitle="Login test"
        currentAgent="claude"
        onClose={onClose}
        onPrefill={onPrefill}
        trigger="rate_limit"
        {...props}
      />
    </RefreshSessionContext.Provider>,
  );
  return { onClose, onPrefill, ...utils };
}

describe("SwitchAgentModal (rate_limit)", () => {
  it("hands off via switchAcpAgent + fetchContextPrimer and prefills", async () => {
    const { findByText, onPrefill, onClose } = mount();
    const confirm = await findByText(/Continue in Codex/);
    fireEvent.click(confirm);
    await waitFor(() => expect(mockSwitch).toHaveBeenCalledTimes(1));
    // reason "rate_limited" so the transcript divider reads correctly.
    expect(mockSwitch).toHaveBeenCalledWith("s-1", "codex", null, "rate_limited");
    await waitFor(() => expect(mockPrimer).toHaveBeenCalledTimes(1));
    // Primer must be invoked with before_seq from the switch response
    // (41), not switch_seq, so the recap excludes the AgentSwitched
    // event itself.
    expect(mockPrimer.mock.calls[0]?.[1]).toBe(41);

    await waitFor(() => expect(onPrefill).toHaveBeenCalledTimes(1));
    const prefilled = onPrefill.mock.calls[0]?.[0] as string;
    expect(prefilled).toContain("CONTEXT HANDOFF");
    expect(prefilled).toContain("rate-limited");
    expect(prefilled).toContain("claude");
    expect(prefilled).toContain("codex");
    expect(prefilled).toContain("user: hi");
    expect(prefilled).toContain("deploy the thing");
    expect(prefilled.indexOf("user: hi")).toBeLessThan(prefilled.indexOf("deploy the thing"));
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("keeps a handoff exclusive across remounts but not across Sessions", async () => {
    const held = Promise.withResolvers<NonNullable<Awaited<ReturnType<typeof fetchContextPrimer>>>>();
    mockPrimer.mockReturnValueOnce(held.promise);
    const original = mount({ trigger: "manual" });
    fireEvent.click(await original.findByRole("button", { name: "Switch to Codex" }));
    await waitFor(() => expect(mockPrimer).toHaveBeenCalledOnce());
    original.unmount();

    const replacement = mount({ trigger: "manual", currentAgent: "codex" });
    try {
      const confirm = (await replacement.findByRole("button", {
        name: /Loading recap\.\.\.|Switch to Claude Code/,
      })) as HTMLButtonElement;
      fireEvent.click(confirm);
      expect(confirm.disabled).toBe(true);
      expect(mockSwitch).toHaveBeenCalledOnce();

      // A separate Session remains independent while the first recap is pending.
      replacement.unmount();
      const other = mount({ sessionId: "s-2" });
      fireEvent.click(await other.findByRole("button", { name: "Continue in Codex" }));
      await waitFor(() => expect(other.onPrefill).toHaveBeenCalledOnce());
      expect(mockSwitch).toHaveBeenCalledTimes(2);
      other.unmount();
    } finally {
      held.resolve({
        primer: "first recap",
        included_event_count: 1,
        included_turn_count: 1,
        max_chars: 4000,
        truncated: false,
        unprocessed_prompt: null,
      });
      await waitFor(() => expect(original.onPrefill).toHaveBeenCalledOnce());
    }

    // Once the first handoff settles a deliberate second switch can be confirmed.
    const next = mount({ trigger: "manual", currentAgent: "codex" });
    fireEvent.click(await next.findByRole("button", { name: "Switch to Claude Code" }));
    await waitFor(() => expect(next.onPrefill).toHaveBeenCalledOnce());
    expect(mockSwitch).toHaveBeenCalledTimes(3);
  });

  it("closes after switching and releases the handoff after a stalled primer", async () => {
    const held = Promise.withResolvers<Awaited<ReturnType<typeof fetchContextPrimer>>>();
    const started = Promise.withResolvers<AbortSignal>();
    mockPrimer.mockImplementationOnce((_session, _seq, signal) => {
      started.resolve(signal!);
      signal!.addEventListener("abort", () => held.resolve(null), { once: true });
      return held.promise;
    });
    const original = mount({ trigger: "manual" });
    const confirm = await original.findByRole("button", { name: "Switch to Codex" });
    vi.useFakeTimers();
    await act(async () => fireEvent.click(confirm));
    const signal = await started.promise;
    expect(original.onClose).toHaveBeenCalledOnce();
    original.unmount();
    const replacement = mount({ trigger: "manual", currentAgent: "codex", sessionTitle: "Renamed" });
    try {
      expect((replacement.getByRole("button", { name: "Loading recap..." }) as HTMLButtonElement).disabled).toBe(true);
      await act(async () => vi.advanceTimersByTimeAsync(15_000));
      expect(signal.aborted).toBe(true);
      expect(reportError).toHaveBeenCalledWith(
        "Login test now runs Codex, but its recap didn’t load. Its handoff note is missing the recap. Add what the Agent needs to the message box before you send.",
      );
      expect(original.onClose).toHaveBeenCalledOnce();
      expect(original.onPrefill).toHaveBeenCalledOnce();
      expect(replacement.onClose).not.toHaveBeenCalled();
      expect(original.onPrefill.mock.calls[0]?.[0]).toContain("CONTEXT HANDOFF");
      expect(mockSwitch).toHaveBeenCalledOnce();
      expect((replacement.getByRole("button", { name: "Switch to Claude Code" }) as HTMLButtonElement).disabled).toBe(
        false,
      );
    } finally {
      await act(async () => held.resolve(null));
    }
  });

  it("keeps the existing retryable failure for a definite switch error", async () => {
    mockSwitch.mockResolvedValue({ ok: false });
    const refresh = vi.fn();
    const { findByText, findByRole, onPrefill, onClose } = mount(undefined, refresh);
    fireEvent.click(await findByText(/Continue in Codex/));
    await findByText(/The switch failed, and the Agent may have stopped/);
    expect(((await findByRole("button", { name: "Continue in Codex" })) as HTMLButtonElement).disabled).toBe(false);
    expect(refresh).not.toHaveBeenCalled();
    expect(mockPrimer).not.toHaveBeenCalled();
    expect(onPrefill).not.toHaveBeenCalled();
    expect(onClose).not.toHaveBeenCalled();
  });

  it("waits for the Session refresh, then shows an unknown outcome without offering a retry", async () => {
    mockSwitch.mockResolvedValueOnce({ ok: false, outcomeUnknown: true });
    const read = Promise.withResolvers<boolean>();
    const refresh = vi.fn(() => read.promise);
    const view = mount({ sessionId: "unknown-visible" }, refresh);
    const confirm = await view.findByRole("button", { name: "Continue in Codex" });
    fireEvent.click(confirm);

    expect((await view.findByRole("status")).textContent).toBe("Refreshing Session...");
    expect(refresh).toHaveBeenCalledExactlyOnceWith("unknown-visible");
    expect(view.queryByRole("alert")).toBeNull();
    const close = view.getByRole("button", { name: "Close" }) as HTMLButtonElement;
    expect(close.disabled).toBe(true);
    fireEvent.keyDown(document, { key: "Escape" });
    expect(view.onClose).not.toHaveBeenCalled();

    await act(async () => read.resolve(true));
    expect(view.getByRole("alert").textContent).toMatch(
      /couldn’t confirm.*check which Agent is running in the refreshed Session/,
    );
    expect(view.getAllByRole("button")).toEqual([close]);
    expect(document.activeElement).toBe(close);
    expect(mockSwitch).toHaveBeenCalledTimes(1);
    expect(mockPrimer).not.toHaveBeenCalled();
    expect(view.onPrefill).not.toHaveBeenCalled();
    fireEvent.click(close);
    expect(view.onClose).toHaveBeenCalledOnce();
    expect(reportError).not.toHaveBeenCalled();
  });

  it("closes once for an image build, stays open when reopened, and names the Session in a later failure", async () => {
    const held = Promise.withResolvers<SwitchFailure>();
    mockSwitch.mockReturnValue(held.promise);
    const onClose = vi.fn();
    const modal = (open: boolean, building: boolean) => (
      <SandboxImageBuildingContext.Provider value={building}>
        <SessionTitleContext.Provider value="Groceries">
          <SwitchAgentModal open={open} sessionId="s-1" currentAgent="claude" onClose={onClose} onPrefill={vi.fn()} />
        </SessionTitleContext.Provider>
      </SandboxImageBuildingContext.Provider>
    );
    const { rerender, findByText } = render(modal(true, false));
    fireEvent.click(await findByText(/Switch to Codex/));
    rerender(modal(true, true));
    rerender(modal(false, true));
    rerender(modal(true, true));
    await findByText("Switching...");
    expect(onClose).toHaveBeenCalledTimes(1);

    rerender(modal(false, true));
    held.resolve({ ok: false });
    await waitFor(() =>
      expect(reportError).toHaveBeenCalledWith(
        "Couldn't switch Groceries to Codex. Its Agent may have stopped. Open the Session to start it, or try the switch again.",
      ),
    );
  });

  it("names the Session in a failure after the user left it with the dialog open", async () => {
    const held = Promise.withResolvers<SwitchFailure>();
    mockSwitch.mockReturnValue(held.promise);
    const view = mount({ trigger: "manual", sessionTitle: "Left behind" });
    fireEvent.click(await view.findByRole("button", { name: "Switch to Codex" }));
    view.unmount();
    await act(async () => held.resolve({ ok: false }));
    expect(reportError).toHaveBeenCalledWith(
      "Couldn't switch Left behind to Codex. Its Agent may have stopped. Open the Session to start it, or try the switch again.",
    );
  });

  it("keeps the switch exclusive through auto-dismiss and unmount until the refresh settles", async () => {
    const post = Promise.withResolvers<SwitchFailure>();
    const read = Promise.withResolvers<boolean>();
    const refresh = vi.fn(() => read.promise);
    const onPrefill = vi.fn();
    mockSwitch.mockReturnValueOnce(post.promise);
    const modal = (building: boolean, onClose: () => void) => (
      <RefreshSessionContext.Provider value={refresh}>
        <SandboxImageBuildingContext.Provider value={building}>
          <SwitchAgentModal
            open
            sessionId="unknown-build"
            sessionTitle="Groceries"
            currentAgent="claude"
            onClose={onClose}
            onPrefill={onPrefill}
          />
        </SandboxImageBuildingContext.Provider>
      </RefreshSessionContext.Provider>
    );
    const onClose = vi.fn();
    const first = render(modal(false, onClose));
    fireEvent.click(await first.findByRole("button", { name: "Switch to Codex" }));
    first.rerender(modal(true, onClose));
    expect(onClose).toHaveBeenCalledOnce();
    first.unmount();

    const reopenedClose = vi.fn();
    const reopened = render(modal(true, reopenedClose));
    const pending = (await reopened.findByRole("button", { name: "Switching..." })) as HTMLButtonElement;
    expect(pending.disabled).toBe(true);
    expect(reopenedClose).not.toHaveBeenCalled();
    await act(async () => post.resolve({ ok: false, outcomeUnknown: true }));
    expect(refresh).toHaveBeenCalledExactlyOnceWith("unknown-build");
    expect((reopened.getByRole("button", { name: "Close" }) as HTMLButtonElement).disabled).toBe(true);
    expect(reportError).not.toHaveBeenCalled();

    await act(async () => read.resolve(false));
    expect(reopened.getByRole("alert").textContent).toMatch(/couldn’t confirm.*refresh the dashboard/);
    expect(reportError).toHaveBeenCalledWith(
      "We couldn’t confirm whether the Agent switched in Groceries. Refresh the dashboard and open the Session to check which Agent is running.",
    );
    fireEvent.click(reopened.getByRole("button", { name: "Close" }));
    expect(reopenedClose).toHaveBeenCalledOnce();
    expect(mockSwitch).toHaveBeenCalledTimes(1);
    expect(mockPrimer).not.toHaveBeenCalled();
    expect(onPrefill).not.toHaveBeenCalled();
  });
});
