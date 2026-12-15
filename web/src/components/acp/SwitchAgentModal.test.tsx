// @vitest-environment jsdom
//
// Modal-side contract for the agent-switch flow (#1281 / #1282). The
// same dialog drives two triggers: the rate-limit recovery path
// ("rate_limit") and an explicit user-initiated switch ("manual"). The
// component fans out to three API helpers in lib/api; the test mocks
// them so each assertion pins one slice of behaviour:
//   - confirm fires switchAcpAgent then fetchContextPrimer, in
//     that order, then onPrefill with the framed handoff text;
//   - the recorded reason matches the trigger (rate_limited vs manual);
//   - cancel / Escape do NOT touch switchAcpAgent;
//   - the recap and unprocessed_prompt slots show up in the prefill in
//     the expected positions;
//   - the manual trigger swaps the copy.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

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
  it("shows the current agent grayed out and disabled, preselecting a switchable target", async () => {
    const { container, findByText } = mount();
    await findByText(/Continue in Codex/);
    // The current agent stays visible for context, marked and disabled.
    await findByText("current · limit reached");
    const radios = Array.from(container.querySelectorAll<HTMLInputElement>("input[name=acp-agent-target]"));
    const byValue = Object.fromEntries(radios.map((r) => [r.value, r] as const));
    expect(Object.keys(byValue)).toEqual(expect.arrayContaining(["claude", "codex", "opencode"]));
    expect(byValue.claude?.disabled).toBe(true);
    expect(byValue.codex?.disabled).toBe(false);
    expect(byValue.opencode?.disabled).toBe(false);
    // Default selection is a switchable target, never the current agent.
    const checked = radios.find((r) => r.checked);
    expect(checked?.value).toBe("codex");
  });

  it.each([
    ["rate_limit", "Continue in OpenCode"],
    ["manual", "Switch to OpenCode"],
  ] as const)("%s preselects the first listed other agent", async (trigger, label) => {
    mockFetchAgents.mockResolvedValue([
      { name: "claude", description: "Claude", command: "claude-agent-acp" },
      { name: "opencode", description: "OpenCode", command: "opencode-acp" },
      { name: "codex", description: "OpenAI Codex", command: "codex-acp" },
    ]);
    const { findByText } = mount({ trigger });
    await findByText(label);
  });

  it("offers only eligible agents besides the current one", async () => {
    const { container, findByText } = mount({ eligible: ["gemini", "legacy"] });
    await findByText("Continue in Gemini CLI");
    const radios = Array.from(container.querySelectorAll<HTMLInputElement>("input[name=acp-agent-target]"));
    expect(radios.map((r) => r.value)).toEqual(["claude", "gemini", "legacy"]);
  });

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

  it("closes on Cancel or Escape without dispatching a switch", async () => {
    const { findByText, onClose } = mount();
    await findByText(/Continue in Codex/);
    fireEvent.click(await findByText("Cancel"));
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(2);
    expect(mockSwitch).not.toHaveBeenCalled();
    expect(mockPrimer).not.toHaveBeenCalled();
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

  it("ignores Escape while a switch is in flight, and closes as soon as the failure shows", async () => {
    let finish!: (value: null) => void;
    mockSwitch.mockReturnValue(new Promise((resolve) => (finish = resolve)));
    const { findByText, onClose } = mount();
    fireEvent.click(await findByText(/Continue in Codex/));
    await findByText("Switching...");
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onClose).not.toHaveBeenCalled();

    finish(null);
    await waitFor(() => {
      screen.getByRole("alert");
      fireEvent.keyDown(document, { key: "Escape" });
    });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("surfaces fetchAcpAgents rejection in the modal error slot", async () => {
    mockFetchAgents.mockRejectedValue(new Error("agents fetch broke"));
    const { findByText, onPrefill } = mount();
    const alert = await findByText(/agents fetch broke/);
    expect(alert.textContent).toMatch(/agents fetch broke/);
    expect(mockSwitch).not.toHaveBeenCalled();
    expect(onPrefill).not.toHaveBeenCalled();
  });

  it("shows the disabled current agent and an install hint when nothing else is registered", async () => {
    mockFetchAgents.mockResolvedValue([{ name: "claude", description: "claude", command: "claude-agent-acp" }]);
    const { container, findByText } = mount();
    // Current agent still renders (disabled) even with no switch targets.
    await findByText("current · limit reached");
    await findByText(/No other structured view agents are registered/i);
    const claude = container.querySelector<HTMLInputElement>("input[name=acp-agent-target][value=claude]");
    expect(claude?.disabled).toBe(true);
    // Nothing to switch to, so confirm stays disabled.
    const confirm = Array.from(container.querySelectorAll("button")).find((b) =>
      /Continue in/.test(b.textContent ?? ""),
    );
    expect(confirm?.disabled).toBe(true);
  });
  it("marks deprecated registry targets next to their name", async () => {
    // The label comes from the endpoint's lifecycle field, so a rate-limit
    // handoff never silently steers into a deprecated backend.
    const { findByTestId } = mount();
    const geminiBadge = await findByTestId("switch-agent-deprecated-gemini");
    expect(geminiBadge.parentElement?.textContent).toContain("Gemini CLI");
    expect(await findByTestId("switch-agent-deprecated-legacy")).not.toBeNull();
    expect(screen.queryByTestId("switch-agent-deprecated-claude")).toBeNull();
    expect(screen.queryByTestId("switch-agent-deprecated-codex")).toBeNull();
    expect(screen.queryByTestId("switch-agent-deprecated-opencode")).toBeNull();
    // The deprecation label is additive; a description that only repeats the name is dropped.
    for (const text of ["Claude (Sonnet)", "OpenAI Codex", "Legacy backend", "OpenCode"]) {
      expect(screen.getByText(text)).not.toBeNull();
    }
  });
});

describe("SwitchAgentModal (manual)", () => {
  it("uses 'Switch to' copy, records reason 'manual', and frames the recap as a plain switch", async () => {
    const { findByText, queryByText, onPrefill } = mount({ trigger: "manual" });
    const confirm = await findByText(/Switch to Codex/);
    expect(queryByText(/Continue in/)).toBeNull();
    fireEvent.click(confirm);
    await waitFor(() => expect(mockSwitch).toHaveBeenCalledTimes(1));
    expect(mockSwitch).toHaveBeenCalledWith("s-1", "codex", null, "manual");
    await waitFor(() => expect(onPrefill).toHaveBeenCalledTimes(1));
    const prefilled = onPrefill.mock.calls[0]?.[0] as string;
    expect(prefilled).toContain("switched from claude to codex");
    expect(prefilled).not.toContain("rate-limited");
  });
});
