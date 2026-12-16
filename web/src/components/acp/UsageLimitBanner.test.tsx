// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";

import type { AgentInfo } from "../../lib/types";
import { setAgentNames } from "../../lib/agentDisplayName";
import { clearPendingSwitchAccount, requestSwitchAccount } from "../../lib/switchAccountTrigger";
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

import { fetchAccountTargets, fetchAcpAgents, fetchAgents, switchSessionAccount } from "../../lib/api";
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

// The copy's display names are the server's; a case overrides the list to change the switch targets.
beforeEach(() => {
  setAgentNames([agent("claude"), agent("codex")]);
  vi.mocked(fetchAgents).mockResolvedValue([agent("claude"), agent("codex")]);
  vi.mocked(fetchAccountTargets).mockResolvedValue([]);
});

type BannerProps = React.ComponentProps<typeof UsageLimitBanner>;

function mountBanner(overrides: Partial<BannerProps> = {}) {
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
      <UsageLimitBanner {...props} />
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
          status: `ACP connection failed: ${PARIS}: {\n  "errorKind":"rate_limit"\n}`,
          resets_at: "not-a-timestamp",
          kind: "usage",
        },
      },
      ["Codex usage limit reached", "Codex said: You've hit your weekly limit · resets 4am (Europe/Paris)"],
      [/Invalid Date|errorKind|ACP connection failed|Internal error/],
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
    const { text } = mountBanner(overrides);
    for (const p of present) expect(text).toMatch(p);
    for (const a of absent) expect(text).not.toMatch(a);
    expect(screen.getByTestId("usage-limit-resume").textContent).toBe(button);
  });

  it("says where the daemon is switching to instead of offering a manual switch", () => {
    mountBanner({ failoverTo: "claude-b", onSwitchAgent: vi.fn(), onSwitchAccount: vi.fn() });
    expect(screen.getByTestId("usage-limit-failover").textContent).toBe("Switching to claude-b…");
    expect(screen.queryByTestId("usage-limit-switch-account")).toBeNull();
    expect(screen.queryByRole("button", { name: "Switch Agent" })).toBeNull();
    expect(screen.queryByText(/Added more usage\?/)).toBeNull();
    // A restart now would race the failover and be refused.
    expect(screen.queryByTestId("usage-limit-resume")).toBeNull();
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

  it("offers Switch account only when another account can take the conversation", async () => {
    mountSection();
    await act(async () => {});
    expect(screen.queryByTestId("usage-limit-switch-account")).toBeNull();
    cleanup();

    vi.mocked(fetchAccountTargets).mockResolvedValue(["claude-b"]);
    mountSection();
    fireEvent.click(await screen.findByTestId("usage-limit-switch-account"));
    expect(await screen.findByLabelText("claude-b")).toBeTruthy();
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

  it("offers only installed, allowed Agents other than the limited one", async () => {
    vi.mocked(fetchAgents).mockResolvedValue([
      agent("claude"),
      agent("codex"),
      agent("gemini", { acp_installed: false }),
      agent("opencode", { acp_allowed: false }),
    ]);
    vi.mocked(fetchAcpAgents).mockResolvedValue(
      ["claude", "codex", "gemini", "opencode"].map((name) => ({ name, description: name, command: name })),
    );
    mountSection();
    fireEvent.click(await screen.findByRole("button", { name: "Switch Agent" }));
    await screen.findByText("Continue in Codex");
    const offered = Array.from(document.querySelectorAll<HTMLInputElement>("input[name=acp-agent-target]"));
    expect(offered.map((r) => [r.value, r.checked, r.disabled])).toEqual([
      ["claude", false, true],
      ["codex", true, false],
    ]);
    expect(screen.getByText("current · limit reached")).not.toBeNull();
  });
});
