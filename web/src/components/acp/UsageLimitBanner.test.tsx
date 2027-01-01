// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";

import type { AgentInfo } from "../../lib/types";
import { setAgentNames } from "../../lib/agentDisplayName";
import { SessionAgentNameContext } from "../../lib/sessionAgentName";
import { clearPendingSwitchAccount, requestSwitchAccount } from "../../lib/switchAccountTrigger";
import { AgentProfileProvider } from "../../lib/agentProfileContext";
import { CLAUDE_PROFILE, CODEX_PROFILE } from "../../lib/__tests__/agentProfileFixtures";
import { UsageLimitBanner, UsageLimitSection } from "./UsageLimitBanner";

vi.mock("../../lib/api", () => ({
  fetchAgents: vi.fn(),
  fetchAccountTargets: vi.fn(),
  fetchAcpAgents: vi.fn(),
  switchAcpAgent: vi.fn(),
  fetchContextPrimer: vi.fn(),
  switchSessionAccount: vi.fn(),
}));
vi.mock("../../lib/toastBus", () => ({ reportError: vi.fn() }));

import {
  fetchAccountTargets,
  fetchAgents,
  fetchAcpAgents,
  fetchContextPrimer,
  switchAcpAgent,
  switchSessionAccount,
} from "../../lib/api";
import { reportError } from "../../lib/toastBus";

const NOW = new Date("2026-10-22T10:00:00Z");
const IN_2H = "2026-10-22T12:00:00Z";
const AGO = "2026-10-22T09:00:00Z";
const PARIS = "Internal error: You've hit your weekly limit · resets 4am (Europe/Paris)";
const at = (iso: string) => new Date(iso).toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });

afterEach(() => {
  clearPendingSwitchAccount();
  cleanup();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

// The copy's display names are the server's.
beforeEach(() => {
  setAgentNames([agent("claude"), agent("codex")]);
  vi.mocked(fetchAgents).mockResolvedValue([agent("claude"), agent("codex")]);
  vi.mocked(fetchAcpAgents).mockResolvedValue([
    {
      name: "claude",
      current: true,
      switch_ready: true,
      display_name: "Claude Code",
      description: "",
      command: "claude",
    },
    { name: "codex", current: false, switch_ready: true, display_name: "Codex", description: "", command: "codex" },
  ]);
  vi.mocked(fetchAccountTargets).mockResolvedValue([]);
});

type BannerProps = React.ComponentProps<typeof UsageLimitBanner>;

function mountBanner(overrides: Partial<BannerProps> = {}, profile = CLAUDE_PROFILE) {
  const props: BannerProps = {
    agent: "claude",
    rateLimit: { status: "limited", resets_at: IN_2H, kind: "usage" },
    autoResume: true,
    retriesExhausted: false,
    resumeState: "idle",
    resumeError: null,
    onResume: vi.fn(),
    settingsHref: "/settings/defaults?profile=work",
    ...overrides,
  };
  render(
    <MemoryRouter>
      <AgentProfileProvider profile={profile}>
        <UsageLimitBanner {...props} />
      </AgentProfileProvider>
    </MemoryRouter>,
  );
  return { props, text: screen.getByTestId("usage-limit-banner").textContent ?? "" };
}

describe("UsageLimitBanner", () => {
  beforeEach(() => {
    vi.useFakeTimers({ toFake: ["Date"] });
    vi.setSystemTime(NOW);
  });

  it.each<[string, Partial<BannerProps>, (string | RegExp)[], (string | RegExp)[], string]>([
    [
      "an upcoming reset with auto-resume on",
      {},
      [
        "Claude Code usage limit reached",
        `Resets ${at(IN_2H)} · in about 2h`,
        "Picks up automatically",
        `Otherwise the limit lifts at ${at(IN_2H)}.`,
      ],
      [/Auto-resume is off/],
      "Try again",
    ],
    ["auto-resume unknown", { autoResume: undefined }, ["usage limit reached"], [/Auto-resume|Picks up/], "Try again"],
    [
      "a lifted limit with auto-resume off",
      { autoResume: false, rateLimit: { status: "limited", resets_at: AGO, kind: "usage" } },
      ["Claude Code usage limit lifted", `The limit reset at ${at(AGO)}.`, "Auto-resume is off."],
      [/Added more usage/],
      "Resume now",
    ],
    [
      "a lifted limit with auto-resume on",
      { rateLimit: { status: "limited", resets_at: AGO, kind: "usage" } },
      ["usage limit lifted", "Added more usage? Try again now."],
      [/Otherwise the limit lifts/],
      "Try again",
    ],
    [
      "no reported reset",
      { rateLimit: { status: PARIS, resets_at: null, kind: "usage" } },
      ["No reset time was reported."],
      [/weekly limit|Otherwise/],
      "Try again",
    ],
    [
      "a non-Claude Agent's own wording",
      {
        agent: "codex",
        rateLimit: {
          status: `Agent connection failed: ${PARIS}: {\n  "errorKind":"rate_limit"\n}`,
          resets_at: "not-a-timestamp",
          kind: "usage",
        },
      },
      ["Codex usage limit reached", "Codex said: You've hit your weekly limit · resets 4am (Europe/Paris)"],
      [/Invalid Date|errorKind|connection failed|Internal error/],
      "Try again",
    ],
    [
      "an unknown Agent",
      { agent: null, rateLimit: { status: PARIS, resets_at: null, kind: "usage" } },
      ["Agent usage limit reached", "The Agent said: You've hit your weekly limit"],
      [/the Agent usage/],
      "Try again",
    ],
    [
      "a non-Claude Agent reporting only a fingerprint",
      { agent: "codex", rateLimit: { status: '{"errorKind":"rate_limit"}', resets_at: null, kind: "usage" } },
      ["No reset time was reported."],
      [/errorKind/],
      "Try again",
    ],
    [
      "exhausted retries",
      { retriesExhausted: true },
      ["Auto-resume stopped: the same prompt was re-sent too many times"],
      [/Picks up/],
      "Try again",
    ],
  ])("%s", (_label, overrides, present, absent, button) => {
    // Claude's profile withholds the Agent's own wording; any other agent quotes it.
    const { text } = mountBanner(
      overrides,
      "agent" in overrides && overrides.agent !== "claude" ? CODEX_PROFILE : CLAUDE_PROFILE,
    );
    for (const p of present) expect(text).toMatch(p);
    for (const a of absent) expect(text).not.toMatch(a);
    expect(screen.getByTestId("usage-limit-resume").textContent).toBe(button);
  });
});

const agent = (name: string, overrides: Partial<AgentInfo> = {}): AgentInfo => ({
  name,
  kind: "builtin",
  binary: name,
  host_only: false,
  installed: true,
  install_hint: "",
  acp_capable: true,
  acp_installed: true,
  display_name: { claude: "Claude Code", codex: "Codex" }[name] ?? name,
  ...overrides,
});

it("names the Session's agent as the session row does, over the /api/agents name", () => {
  render(
    <MemoryRouter>
      <SessionAgentNameContext.Provider value={{ agent: "claude", name: "My Claude" }}>
        <UsageLimitBanner
          agent="claude"
          rateLimit={{ status: "limited", resets_at: null, kind: "usage" }}
          autoResume
          retriesExhausted={false}
          resumeState="idle"
          resumeError={null}
          onResume={vi.fn()}
          settingsHref={null}
        />
      </SessionAgentNameContext.Provider>
    </MemoryRouter>,
  );
  expect(screen.getByTestId("usage-limit-banner").textContent).toContain("My Claude usage limit reached");
});

describe("UsageLimitSection", () => {
  const LIMITED = { status: "limited", resets_at: null, kind: "usage" };
  function mountSection(onPrefill = vi.fn(), failoverTo?: string) {
    const section = (agent: string, rateLimit: typeof LIMITED | null, target: string | null = failoverTo ?? null) => (
      <MemoryRouter>
        <UsageLimitSection
          sessionId="s-1"
          currentTool="claude"
          authStatus={null}
          agent={agent}
          rateLimit={rateLimit}
          autoResume
          failoverTo={target ?? undefined}
          retriesExhausted={false}
          settingsHref={null}
          onPrefill={onPrefill}
        />
      </MemoryRouter>
    );
    const view = render(section("claude", LIMITED));
    // What the switch itself does: a new Agent, and a Stopped that clears the limit.
    const switched = () => view.rerender(section("codex", null));
    const limit = (rateLimit: typeof LIMITED | null) => view.rerender(section("claude", rateLimit));
    const failover = (target: string | null) => view.rerender(section("claude", LIMITED, target));
    return { onPrefill, switched, limit, failover };
  }

  it.each([
    ["custom B without a row", "my-b", [], "Claude Code"],
    ["sole same-ID replacement", "claude", [], "Replacement Claude"],
    [
      "canonical alias with renamed B",
      "zeta",
      [
        {
          name: "zeta-acp",
          aliases: ["zeta"],
          current: true,
          display_name: "Renamed B",
          description: "",
          command: "z",
        },
      ],
      "Claude Code",
    ],
  ])("offers stored A as the only alternate while %s runs", async (_case, worker, rows, targetName) => {
    vi.mocked(fetchAgents).mockResolvedValue([agent("claude")]);
    vi.mocked(fetchAcpAgents).mockResolvedValue([
      { name: "claude", current: false, switch_ready: true, display_name: targetName, description: "", command: "a" },
      ...rows,
    ]);
    vi.mocked(switchAcpAgent).mockResolvedValue({
      session_id: "s-1",
      agent: "claude",
      before_seq: 1,
      switch_seq: 2,
      status: "switched",
    });
    vi.mocked(fetchContextPrimer).mockResolvedValue(null);
    const onPrefill = vi.fn();
    render(
      <MemoryRouter>
        <SessionAgentNameContext.Provider
          value={{ agent: "claude", worker: worker === "claude" ? undefined : worker, name: "Launched B" }}
        >
          <UsageLimitSection
            sessionId="s-1"
            currentTool="claude"
            authStatus={null}
            agent="claude"
            rateLimit={LIMITED}
            autoResume
            retriesExhausted={false}
            settingsHref={null}
            onPrefill={onPrefill}
          />
        </SessionAgentNameContext.Provider>
      </MemoryRouter>,
    );
    expect(screen.getByTestId("usage-limit-banner").textContent).toContain("Launched B usage limit reached");
    fireEvent.click(await screen.findByRole("button", { name: "Switch Agent" }));
    const confirm = await screen.findByRole("button", { name: `Continue in ${targetName}` });
    expect(screen.getByText(/Launched B reached its usage limit/)).toBeTruthy();
    expect((screen.getByDisplayValue("claude") as HTMLInputElement).disabled).toBe(false);
    if (rows.length) expect((screen.getByDisplayValue("zeta-acp") as HTMLInputElement).disabled).toBe(true);
    fireEvent.click(confirm);
    await waitFor(() => expect(onPrefill).toHaveBeenCalledOnce());
    expect(onPrefill.mock.calls[0]?.[0]).toContain(
      `[CONTEXT HANDOFF: ${worker} was rate-limited; continuing with claude.]`,
    );
  });

  it("offers Try again for a later limit after an earlier retry succeeded", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue({ ok: true, text: async () => "" }));
    const { limit } = mountSection();
    const resume = () => screen.getByTestId("usage-limit-resume") as HTMLButtonElement;
    fireEvent.click(resume());
    await waitFor(() => expect(resume().textContent).toBe("Resume requested"));
    limit(null);
    // Another park with no reported reset is a new incident.
    limit(LIMITED);
    expect(resume().textContent).toBe("Try again");
    expect(resume().disabled).toBe(false);
  });

  it.each([
    ["limited", LIMITED, "usage-limit-failover"],
    ["not limited", null, "switch-account-status"],
  ])("switches in the background with an inline status when %s, and toasts a refusal", async (_l, limit, statusId) => {
    vi.mocked(fetchAccountTargets).mockResolvedValue(["claude-b"]);
    let settle!: (result: { ok: boolean; message?: string }) => void;
    vi.mocked(switchSessionAccount).mockReturnValue(new Promise((resolve) => (settle = resolve)));
    const { limit: setLimit } = mountSection();
    setLimit(limit);
    if (limit) fireEvent.click(await screen.findByTestId("usage-limit-switch-account"));
    else act(() => requestSwitchAccount("s-1"));
    // Confirm stays disabled until the names load.
    await screen.findByLabelText("claude-b");
    fireEvent.click(screen.getByTestId("switch-account-confirm"));

    // The dialog is gone while the restart runs; only the inline status remains.
    expect(screen.queryByTestId("switch-account-modal")).toBeNull();
    expect(screen.getByTestId(statusId).textContent).toContain("Switching to claude-b…");
    expect(switchSessionAccount).toHaveBeenCalledWith("s-1", "claude-b");

    await act(async () => settle({ ok: false, message: "Nothing changed." }));
    expect(screen.queryByTestId(statusId)).toBeNull();
    expect(reportError).toHaveBeenCalledWith("Nothing changed.");
  });

  const nextFreeAt = new Date(IN_2H).toLocaleString([], {
    month: "short",
    day: "numeric",
    hour: "numeric",
    minute: "2-digit",
  });
  it.each([
    {
      poolExhausted: { next_free: { account: "claude-b", free_at: IN_2H } },
      targets: ["claude-b"],
      copy: `No other failover account is free right now. Next known to free up: claude-b, ${nextFreeAt}.`,
      warning: " Switching to one of them will most likely hit a limit again.",
    },
    {
      poolExhausted: { no_other_account: true as const },
      targets: [],
      copy: "No other account is configured for failover.",
      warning: "",
    },
  ])("explains failover availability: $copy", async ({ poolExhausted, targets, copy, warning }) => {
    vi.mocked(fetchAccountTargets).mockResolvedValue(targets);
    render(
      <MemoryRouter>
        <UsageLimitSection
          sessionId="s-1"
          currentTool="claude"
          authStatus={null}
          agent="claude"
          rateLimit={LIMITED}
          autoResume
          poolExhausted={poolExhausted}
          retriesExhausted={false}
          settingsHref={null}
          onPrefill={vi.fn()}
        />
      </MemoryRouter>,
    );
    expect(screen.getByTestId("usage-limit-none-free").textContent).toBe(copy);
    act(() => requestSwitchAccount("s-1"));
    expect((await screen.findByTestId("switch-account-none-free")).textContent).toBe(copy + warning);
  });

  it("keeps the switch status across an unmount, and blocks a second switch, until the restart settles", async () => {
    vi.mocked(fetchAccountTargets).mockResolvedValue(["claude-b"]);
    let settle!: (result: { ok: boolean }) => void;
    vi.mocked(switchSessionAccount).mockReturnValue(new Promise((resolve) => (settle = resolve)));
    mountSection();
    fireEvent.click(await screen.findByTestId("usage-limit-switch-account"));
    await screen.findByLabelText("claude-b");
    fireEvent.click(screen.getByTestId("switch-account-confirm"));
    cleanup();

    // The user came back to the Session before the restart settled.
    mountSection();
    expect(screen.getByTestId("usage-limit-failover").textContent).toContain("Switching to claude-b…");
    expect(screen.queryByTestId("usage-limit-switch-account")).toBeNull();

    await act(async () => settle({ ok: true }));
    expect(screen.queryByTestId("usage-limit-failover")).toBeNull();
  });
});
