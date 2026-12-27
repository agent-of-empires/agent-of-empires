// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";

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
    session_id: "s-1",
    agent: "codex",
    before_seq: 41,
    switch_seq: 42,
    status: "switched",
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

function mount(props?: Partial<React.ComponentProps<typeof SwitchAgentModal>>) {
  const onClose = vi.fn();
  const onPrefill = vi.fn();
  const utils = render(
    <SwitchAgentModal
      open
      sessionId="s-1"
      currentAgent="claude"
      onClose={onClose}
      onPrefill={onPrefill}
      trigger="rate_limit"
      {...props}
    />,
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
        name: /Switching\.\.\.|Switch to Claude Code/,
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

  it.each([false, true])("releases the handoff after a stalled primer (late response: %s)", async (late) => {
    const held = Promise.withResolvers<Awaited<ReturnType<typeof fetchContextPrimer>>>();
    const started = Promise.withResolvers<AbortSignal>();
    mockPrimer.mockImplementationOnce((_session, _seq, signal) => {
      started.resolve(signal!);
      if (!late) signal!.addEventListener("abort", () => held.resolve(null), { once: true });
      return held.promise;
    });
    const original = mount({ trigger: "manual" });
    const confirm = await original.findByRole("button", { name: "Switch to Codex" });
    vi.useFakeTimers();
    await act(async () => fireEvent.click(confirm));
    const signal = await started.promise;
    original.unmount();
    const replacement = mount({ trigger: "manual", currentAgent: "codex" });
    try {
      expect((replacement.getByRole("button", { name: "Switching..." }) as HTMLButtonElement).disabled).toBe(true);
      await act(async () => vi.advanceTimersByTimeAsync(15_000));
      expect(signal.aborted).toBe(true);
      if (late) {
        expect(original.onPrefill).not.toHaveBeenCalled();
        // Model a response that has already raced the abort and still fulfills.
        await act(async () =>
          held.resolve({
            primer: "Late recap",
            unprocessed_prompt: "Late prompt",
            included_event_count: 1,
            included_turn_count: 1,
            truncated: false,
            max_chars: 4000,
          }),
        );
      }
      expect(reportError).toHaveBeenCalledWith(expect.stringMatching(/switched.*recap.*timed out/i));
      expect(original.onClose).toHaveBeenCalledOnce();
      expect(original.onPrefill).toHaveBeenCalledOnce();
      expect(original.onPrefill.mock.calls[0]?.[0]).toContain("CONTEXT HANDOFF");
      expect(original.onPrefill.mock.calls[0]?.[0]).not.toContain("Late");
      expect(mockSwitch).toHaveBeenCalledOnce();
      expect((replacement.getByRole("button", { name: "Switch to Claude Code" }) as HTMLButtonElement).disabled).toBe(
        false,
      );
    } finally {
      await act(async () => held.resolve(null));
    }
  });

  it.each([true, false])("clears the recap deadline when the GET settles (success: %s)", async (success) => {
    if (!success) mockPrimer.mockResolvedValueOnce(null);
    const { findByRole, onClose, onPrefill } = mount();
    const confirm = await findByRole("button", { name: "Continue in Codex" });
    vi.useFakeTimers();
    await act(async () => fireEvent.click(confirm));
    const signal = mockPrimer.mock.calls[0]?.[2];
    expect(signal).toBeDefined();
    expect(onClose).toHaveBeenCalledOnce();
    expect(onPrefill).toHaveBeenCalledOnce();
    expect(reportError).not.toHaveBeenCalled();
    await act(async () => vi.advanceTimersByTimeAsync(15_000));
    expect(signal?.aborted).toBe(false);
    expect(mockSwitch).toHaveBeenCalledOnce();
    expect(onPrefill).toHaveBeenCalledOnce();
  });

  it.each([
    ["a rejection", () => mockSwitch.mockRejectedValue(new Error("boom")), /boom/],
    // The api helper returns null on 4xx/5xx without throwing.
    ["a null response", () => mockSwitch.mockResolvedValue(null), /server returned no response/i],
  ])("surfaces a switch failure (%s) and keeps the modal open", async (_label, arrange, message) => {
    arrange();
    const { findByText, findByRole, onPrefill, onClose } = mount();
    fireEvent.click(await findByText(/Continue in Codex/));
    await findByText(message);
    expect(((await findByRole("button", { name: "Continue in Codex" })) as HTMLButtonElement).disabled).toBe(false);
    expect(mockPrimer).not.toHaveBeenCalled();
    expect(onPrefill).not.toHaveBeenCalled();
    expect(onClose).not.toHaveBeenCalled();
  });
});
