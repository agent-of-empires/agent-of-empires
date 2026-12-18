// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, waitFor } from "@testing-library/react";

import { SwitchAgentModal } from "./SwitchAgentModal";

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

  it.each([
    ["a rejection", () => mockSwitch.mockRejectedValue(new Error("boom")), /boom/],
    // The api helper returns null on 4xx/5xx without throwing.
    ["a null response", () => mockSwitch.mockResolvedValue(null), /server returned no response/i],
  ])("surfaces a switch failure (%s) and keeps the modal open", async (_label, arrange, message) => {
    arrange();
    const { findByText, onPrefill, onClose } = mount();
    fireEvent.click(await findByText(/Continue in Codex/));
    await findByText(message);
    expect(mockPrimer).not.toHaveBeenCalled();
    expect(onPrefill).not.toHaveBeenCalled();
    expect(onClose).not.toHaveBeenCalled();
  });
});
