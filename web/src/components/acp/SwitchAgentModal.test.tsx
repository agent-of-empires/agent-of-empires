// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";

import { SwitchAgentModal } from "./SwitchAgentModal";
import { reportError } from "../../lib/toastBus";
import { SessionAgentNameContext } from "../../lib/sessionAgentName";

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
    { name: "codex", description: "OpenAI Codex", command: "codex-acp", switch_ready: true },
    { name: "opencode", description: "OpenCode", command: "opencode-acp", switch_ready: true },
    {
      name: "gemini",
      description: "Gemini CLI",
      command: "gemini",
      switch_ready: true,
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
      sessionTitle="Login test"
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
    expect(prefilled).toContain("claude was rate-limited; continuing with codex.");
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

  it("names a plugin agent by its declared name and tells shared names apart by id", async () => {
    mockFetchAgents.mockResolvedValue([
      { name: "claude", display_name: "Claude Code", description: "", command: "a" },
      { name: "claude-code", display_name: "Claude Code", description: "", command: "a" },
      { name: "zeta-acp", aliases: ["zeta"], display_name: "Zeta Agent", description: "", command: "z" },
      { name: "copy", display_name: "Claude Code (claude)", description: "", command: "c" },
      { name: "copy2", display_name: "Claude Code (claude) (copy)", description: "", command: "c" },
    ]);
    const { findByText, getByText, getByDisplayValue } = render(
      <SessionAgentNameContext.Provider value={{ agent: "zeta", worker: "zeta", name: "Zeta Agent" }}>
        <SwitchAgentModal open sessionId="s-1" currentAgent="zeta" onClose={vi.fn()} onPrefill={vi.fn()} />
      </SessionAgentNameContext.Provider>,
    );
    await findByText("Claude Code (claude-code)");
    getByText(/Hand this session off from Zeta Agent to/);
    expect((getByDisplayValue("zeta-acp") as HTMLInputElement).disabled).toBe(true);
    getByText("Switch to Claude Code (claude)");
    getByText("Claude Code (claude) (copy)");
    getByText("Claude Code (claude) (copy) (copy2)");
  });

  it("trusts the Daemon over aliases for what a live worker runs", async () => {
    mockFetchAgents.mockResolvedValue([
      { name: "zeta-acp", aliases: ["zeta"], current: false, display_name: "Zeta", description: "", command: "z" },
      { name: "codex", current: true, display_name: "Codex", description: "", command: "c" },
    ]);
    const onPrefill = vi.fn();
    const { findByDisplayValue, getByText } = render(
      <SessionAgentNameContext.Provider value={{ agent: "zeta", worker: "codex", name: "Codex" }}>
        <SwitchAgentModal open sessionId="s-1" currentAgent="zeta" onClose={vi.fn()} onPrefill={onPrefill} />
      </SessionAgentNameContext.Provider>,
    );
    expect(((await findByDisplayValue("zeta-acp")) as HTMLInputElement).disabled).toBe(false);
    getByText(/Hand this session off from Codex to/);
    fireEvent.click(getByText("Switch to Zeta"));
    await waitFor(() => expect(onPrefill).toHaveBeenCalledOnce());
    expect(onPrefill.mock.calls[0]?.[0]).toContain("codex");
  });

  it.each([
    ["a custom Agent with no registry row", "my-b", "My launched B", []],
    [
      "a canonical alias with renamed B",
      "zeta",
      "Launched Zeta",
      [{ name: "zeta-acp", aliases: ["zeta"], current: true, display_name: "New Zeta", description: "", command: "z" }],
    ],
    [
      "an Agent renamed while it runs",
      "zeta-acp",
      "Zeta",
      [{ name: "zeta-acp", current: true, display_name: "New Zeta", description: "", command: "z" }],
    ],
    [
      "an implicit wrapper with no separate worker field",
      "wrapped",
      "Wrapped B",
      [
        {
          name: "zeta-acp",
          aliases: ["wrapped"],
          current: true,
          display_name: "New Zeta",
          description: "",
          command: "z",
        },
      ],
    ],
  ])("names what the worker runs, not the recorded Agent: %s", async (_case, worker, name, running) => {
    mockFetchAgents.mockResolvedValue([
      { name: "codex", current: false, display_name: "Codex", description: "", command: "c" },
      { name: "claude", current: false, display_name: "Claude Code", description: "", command: "a" },
      ...running,
    ]);
    const onPrefill = vi.fn();
    const utils = render(
      <SessionAgentNameContext.Provider
        value={{
          agent: worker === "wrapped" ? worker : "claude",
          worker: worker === "wrapped" ? undefined : worker,
          name,
        }}
      >
        <SwitchAgentModal
          open
          sessionId="s-1"
          currentAgent={worker === "zeta" || worker === "wrapped" ? "zeta-acp" : "claude"}
          onClose={vi.fn()}
          onPrefill={onPrefill}
        />
      </SessionAgentNameContext.Provider>,
    );
    fireEvent.click(await utils.findByText("Switch to Codex"));
    utils.getByText(new RegExp(`Hand this session off from ${name} to`));
    expect(utils.queryByText(/Hand this session off from New Zeta to/)).toBeNull();
    await waitFor(() => expect(onPrefill).toHaveBeenCalledOnce());
    expect(onPrefill.mock.calls[0]?.[0]).toContain(`[CONTEXT HANDOFF: switched from ${worker} to codex.]`);
    expect(onPrefill.mock.calls[0]?.[0]).not.toContain("claude");
  });

  it("asks for the Session's own list and offers the agent behind an eligible tool", async () => {
    mockFetchAgents.mockResolvedValue([
      { name: "claude", description: "", command: "a" },
      {
        name: "zeta-acp",
        aliases: ["zeta"],
        display_name: "Zeta Agent",
        description: "",
        command: "z",
        switch_ready: true,
      },
    ]);
    const { findByText } = mount({ eligible: ["zeta"] });
    await findByText("Continue in Zeta Agent");
    expect(mockFetchAgents).toHaveBeenCalledWith("s-1");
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
