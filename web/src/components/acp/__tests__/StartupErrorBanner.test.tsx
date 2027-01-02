// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, waitFor, within } from "@testing-library/react";

import type { AgentInstallInfo } from "../../../lib/api";
import type { AcpWorkerState } from "../../../lib/types";
import type { StartupCause } from "../../../lib/acpTypes";
import { AgentProfileProvider } from "../../../lib/agentProfileContext";
import type { AgentProfile } from "../../../lib/agentProfile";
import { CLAUDE_PROFILE, CODEX_PROFILE, makeAgentProfile } from "../../../lib/__tests__/agentProfileFixtures";
import { applyEvent, emptyAcpState } from "../../../lib/acpTypes";
import { SessionBanners } from "../SessionBanners";
import { StartupErrorBanner } from "../StartupErrorBanner";

const writeClipboard = vi.fn();
vi.mock("../../../lib/clipboard", () => ({
  writeClipboard: (text: string) => writeClipboard(text),
}));

const NATIVE_BINARY_MSG =
  'agent spawn failed: Agent connection failed: Internal error: { "details": "Claude Code native binary at /usr/lib/node_modules/.../claude exists but failed to launch." }';
const SPAWN_MSG =
  'Failed to start structured view agent "claude": acp client error: agent spawn failed: runner closed before Hello';
const CLAUDE_NPM = "npm install -g @agentclientprotocol/claude-agent-acp@latest";

const IN_CONTAINER = "podman exec -i aoe-sandbox-s1 sh -c install";

const claude = (over: Partial<AgentInstallInfo> = {}): AgentInstallInfo => ({
  agent: "claude",
  display_name: "Claude",
  install_command: CLAUDE_NPM,
  npm_installable: true,
  install_refused: null,
  install_allowed: false,
  install_blocked: "setting_off",
  sandboxed: false,
  container_install_command: null,
  ...over,
});
const opencode = claude({
  agent: "opencode",
  display_name: "OpenCode",
  install_command: "curl -fsSL https://opencode.ai/install | bash  (then `opencode acp`)",
  npm_installable: false,
  install_allowed: true,
});

type Reply = { status: number; body: unknown };
const json = (body: unknown, status = 200): Reply => ({ status, body });

/** Answers each endpoint the banner calls; unlisted ones 404. */
function stubApi(routes: { info?: Reply; spawn?: Reply; restart?: Reply; install?: Reply; log?: Reply }) {
  const spy = vi.fn(async (url: string, _init?: RequestInit) => {
    const reply =
      (url.includes("/acp/install-info") && routes.info) ||
      (url.includes("/acp/spawn") && routes.spawn) ||
      (url.includes("/acp/restart") && routes.restart) ||
      (url.includes("/acp/install-agent") && routes.install) ||
      (url.includes("/acp/worker-log") && routes.log) ||
      json("not found", 404);
    const text = typeof reply.body === "string" ? reply.body : JSON.stringify(reply.body);
    return new Response(text, { status: reply.status });
  });
  vi.stubGlobal("fetch", spy);
  return spy;
}
const calls = (spy: ReturnType<typeof stubApi>, path: string) =>
  spy.mock.calls.filter(([url]) => String(url).includes(path)).length;

function renderBanner({
  message = SPAWN_MSG,
  onSwitchToTerminal = vi.fn(),
  switchable = true,
  acpWorkerState = "absent",
  retriedError = null,
  restartFailed = false,
  restartEpoch = 0,
  onRetryStarted,
  onRetryFailed,
  profile = CLAUDE_PROFILE,
  cause = null,
}: {
  profile?: AgentProfile;
  cause?: StartupCause | null;
  message?: string;
  onSwitchToTerminal?: () => void;
  switchable?: boolean;
  acpWorkerState?: AcpWorkerState;
  retriedError?: string | null;
  restartFailed?: boolean;
  restartEpoch?: number;
  onRetryStarted?: (epoch: number, message: string) => void;
  onRetryFailed?: (epoch: number, detail: string) => void;
} = {}) {
  return render(
    <AgentProfileProvider profile={profile}>
      <StartupErrorBanner
        sessionId="s-1"
        message={message}
        acpWorkerState={acpWorkerState}
        canRecover
        retriedError={retriedError}
        restartFailed={restartFailed}
        restartEpoch={restartEpoch}
        onRetryStarted={onRetryStarted}
        onRetryFailed={onRetryFailed}
        cause={cause}
        onSwitchToTerminal={switchable ? onSwitchToTerminal : undefined}
      />
    </AgentProfileProvider>,
  );
}
const buttons = (container: HTMLElement) =>
  [...container.querySelectorAll("button")].map((b) => b.textContent).filter((t) => t !== "Copy" && t !== "Details");

beforeEach(() => writeClipboard.mockReset().mockResolvedValue(true));
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("StartupErrorBanner layout", () => {
  it.each<{
    label: string;
    info: AgentInstallInfo | null;
    profile?: AgentProfile;
    message?: string;
    switchable?: boolean;
    headline: string;
    command: string | null;
    texts: string[];
    absent: string[];
    actions: string[];
  }>([
    {
      label: "install off: the Agent's own command, then Retry",
      info: claude(),
      headline: "Claude couldn't start in Structured view",
      command: CLAUDE_NPM,
      texts: [
        "links AoE to Claude, didn't start:runner closed before Hello",
        "Run this where the Daemon runs, then Retry.",
      ],
      absent: ["inside the container"],
      actions: ["Retry", "Use Terminal view"],
    },
    {
      label: "the missing-binary error names its cause",
      info: claude(),
      message: `Failed to start structured view agent "claude": acp client error: agent spawn failed: entity not found (binary \`claude-agent-acp\` not found on the daemon's PATH or in any known node-manager bin dir)`,
      headline: "Claude couldn't start in Structured view",
      command: CLAUDE_NPM,
      texts: ["Claude's connector wasn't found.", "binary `claude-agent-acp` not found"],
      absent: ["links AoE to"],
      actions: ["Retry", "Use Terminal view"],
    },
    {
      label: "a stopped Session says so instead of offering an install",
      info: claude(),
      message:
        "Structured view worker was stopped (aoe acp stop); queued prompts wait until the session is started again.",
      headline: "Claude was stopped",
      command: null,
      texts: ["was stopped", "Retry"],
      absent: ["links AoE to", CLAUDE_NPM],
      actions: ["Retry", "Use Terminal view"],
    },
    {
      label: "install on: Install and retry replaces the command",
      info: claude({ install_allowed: true }),
      headline: "Claude couldn't start in Structured view",
      command: null,
      texts: [],
      absent: ["Run this where the Daemon runs"],
      actions: ["Install and retry", "Retry", "Use Terminal view"],
    },
    {
      label: "not npm-installable: the command without its launch note",
      info: opencode,
      headline: "OpenCode couldn't start in Structured view",
      command: "curl -fsSL https://opencode.ai/install | bash",
      texts: ["then `opencode acp`", "Run this where the Daemon runs, then Retry."],
      absent: [],
      actions: ["Retry", "Use Terminal view"],
    },
    {
      label: "sandboxed with install on: installs in the container",
      info: claude({ sandboxed: true, install_allowed: true }),
      headline: "Claude couldn't start in Structured view",
      command: null,
      texts: [],
      absent: ["where the Daemon runs"],
      actions: ["Install in sandbox and retry", "Retry", "Use Terminal view"],
    },
    {
      label: "sandboxed plugin adapter with install off: the Daemon's command, not an in-container one",
      info: claude({ sandboxed: true, install_command: null, container_install_command: IN_CONTAINER }),
      headline: "Claude couldn't start in Structured view",
      command: IN_CONTAINER,
      texts: ["Run this where the Daemon runs, then Retry"],
      absent: ["inside the container, then", "refresh the Sandbox image"],
      actions: ["Retry", "Use Terminal view"],
    },
    {
      label: "sandboxed plugin adapter with a refused lock: the reason, not a host fix",
      info: claude({
        sandboxed: true,
        install_allowed: true,
        npm_installable: false,
        install_command: null,
        install_refused:
          "Plugin `acme.zeta`'s files are not the ones you approved. Run `aoe plugin update acme.zeta` where the Daemon runs.",
      }),
      headline: "Claude couldn't start in Structured view",
      command: null,
      texts: [
        "Plugin `acme.zeta`'s files are not the ones you approved. Run `aoe plugin update acme.zeta` where the Daemon runs. Then Retry.",
      ],
      absent: ["doctor --fix"],
      actions: ["Retry", "Use Terminal view"],
    },
    {
      label: "sandboxed with install off: no host command, the image refresh hint",
      info: claude({ sandboxed: true }),
      headline: "Claude couldn't start in Structured view",
      command: CLAUDE_NPM,
      texts: [
        "Run this inside the container, then Retry",
        'the dashboard\'s "Sandbox image update available" banner offers Update now to pull it, or shows the command to run.',
      ],
      absent: ["where the Daemon runs", "TUI"],
      actions: ["Retry", "Use Terminal view"],
    },
    {
      label: "no install info: the Agent from the message and no guessed repair",
      info: null,
      message: SPAWN_MSG.replace('"claude"', '"codex"'),
      headline: "codex couldn't start in Structured view",
      command: null,
      texts: ["AoE couldn't check how this connector is installed."],
      absent: ["aoe acp doctor --fix", CLAUDE_NPM],
      actions: ["Retry", "Use Terminal view"],
    },
    {
      label: "a custom agent_acp_cmd with no repair gets neither a plugin refusal nor a generic install",
      info: claude({ sandboxed: true, install_command: null, npm_installable: false, install_allowed: true }),
      message: 'Failed to start structured view agent "claude": binary `custom-login` not found',
      headline: "Claude couldn't start in Structured view",
      command: null,
      texts: ["binary `custom-login` not found"],
      absent: ["doctor --fix", CLAUDE_NPM, "aoe plugin update", "signed in", "refresh the Sandbox image"],
      actions: ["Retry", "Use Terminal view"],
    },
    {
      label: "a specific remediation keeps its text and offers no install",
      info: claude({ install_allowed: true }),
      message: NATIVE_BINARY_MSG,
      headline: "Claude couldn't start in Structured view",
      command: null,
      texts: ["architecture mismatch", "dynamic loader", "bind-mounted into a container", "the troubleshooting guide"],
      absent: ["aoe acp doctor --fix", "links AoE to"],
      actions: ["Retry", "Use Terminal view"],
    },
    {
      label: "the short native-binary form gets the same remediation",
      info: claude({ install_allowed: true }),
      message: "Agent connection failed: native binary failed to launch",
      headline: "Claude couldn't start in Structured view",
      command: null,
      texts: ["architecture mismatch"],
      absent: ["aoe acp doctor --fix", "links AoE to"],
      actions: ["Retry", "Use Terminal view"],
    },
    {
      label: "another agent's own hint matches ignoring case, with no docs link",
      info: opencode,
      profile: makeAgentProfile({
        key: "opencode",
        startup_error_hints: [
          { match: "LICENSE EXPIRED", title: "License expired", body: "Renew it.", docs_url: null },
        ],
      }),
      message: "agent spawn failed: license expired",
      headline: "OpenCode couldn't start in Structured view",
      command: null,
      texts: ["License expired Renew it."],
      absent: ["the troubleshooting guide", "architecture mismatch"],
      actions: ["Retry", "Use Terminal view"],
    },
    {
      label: "no switch handler: no Use Terminal view",
      info: claude(),
      switchable: false,
      headline: "Claude couldn't start in Structured view",
      command: CLAUDE_NPM,
      texts: [],
      absent: [],
      actions: ["Retry"],
    },
  ])("$label", async ({ info, profile, message, switchable = true, headline, command, texts, absent, actions }) => {
    const spy = stubApi({ info: info ? json(info) : json("boom", 500) });
    const { container, findByText, queryByTestId, getByRole } = renderBanner({ message, switchable, profile });
    await waitFor(() => expect(calls(spy, "/acp/install-info")).toBe(1));
    await findByText(headline);
    // Only the headline region announces; the actions and Details stay out of it.
    const alert = getByRole("alert");
    expect(alert.textContent).toContain(headline);
    expect(within(alert).queryAllByRole("button")).toHaveLength(0);
    await waitFor(() => expect(queryByTestId("startup-error-banner-command")?.textContent ?? null).toBe(command));
    for (const t of texts) expect(container.textContent).toContain(t);
    for (const t of absent) expect(container.textContent).not.toContain(t);
    expect(buttons(container)).toEqual(actions);
  });
});

describe("StartupErrorBanner cause", () => {
  it.each([
    { label: "first failure", retriedError: null, shown: "runner closed before Hello" },
    { label: "same failure after a Retry", retriedError: SPAWN_MSG, shown: "runner closed before Hello" },
    { label: "new failure, which the changed line names", retriedError: "spawn failed: other", shown: null },
  ])("shows the Daemon's error once: $label", async ({ retriedError, shown }) => {
    stubApi({ info: json(claude()) });
    const { findByTestId, queryByTestId, container } = renderBanner({ retriedError });
    await findByTestId("startup-error-banner-command");
    expect(queryByTestId("startup-error-banner-cause")?.textContent ?? null).toBe(shown);
    expect(container.textContent!.split("runner closed before Hello")).toHaveLength(2);
  });

  it.each([null, "spawn failed: other"])("gives a refusal that is the error itself once", async (retriedError) => {
    const refused = "Plugin `aoe.login`'s files are not the ones you approved.";
    stubApi({ info: json(claude({ npm_installable: false, install_command: null, install_refused: refused })) });
    const message = `Failed to start structured view agent "claude": binary \`claude-agent-acp\` not found\n${refused}`;
    const { findByTestId, container } = renderBanner({ message, retriedError });
    await findByTestId("startup-error-banner-refused");
    expect(container.textContent!.split(refused)).toHaveLength(2);
    expect(container.textContent!.split("binary `claude-agent-acp` not found")).toHaveLength(2);
    expect(container.textContent).not.toContain("connector wasn't found");
    expect(container.textContent).not.toContain("doctor --fix");
    expect(container.textContent).not.toContain("signed in");
  });

  it.each([
    { label: "unavailable", refused: null, status: 503 },
    { label: "refused", refused: "Plugin `aoe.login`'s files are not the ones you approved.", status: 200 },
    { label: "custom", refused: null, status: 200 },
  ])(
    "keeps a saved missing-binary install hint out of the summary when install-info is $label",
    async ({ refused, status }) => {
      const answer = Promise.withResolvers<Response>();
      vi.stubGlobal("fetch", vi.fn().mockReturnValue(answer.promise));
      const diagnostic =
        "No such file or directory (os error 2) (binary `claude-agent-acp` not found on the daemon's PATH or in any known node-manager bin dir; install it where the daemon can see it, or restart `aoe serve` from a shell where `which claude-agent-acp` resolves)";
      const message = `Failed to start structured view agent "claude": acp client error: agent spawn failed: ${diagnostic}. Install with: ${CLAUDE_NPM}`;
      const { getByTestId, getByRole, queryByTestId, container } = renderBanner({ message, retriedError: SPAWN_MSG });
      expect(getByTestId("startup-error-banner-install-info").textContent).toContain("Checking");
      expect(getByRole("alert").textContent).toContain(diagnostic);
      expect(container.textContent).not.toContain(CLAUDE_NPM);

      const info = claude({ install_refused: refused, install_command: null, npm_installable: false });
      await act(async () => {
        answer.resolve(new Response(JSON.stringify(info), { status }));
      });
      if (status === 503) {
        expect(getByTestId("startup-error-banner-install-info").textContent).toContain("couldn't check");
      } else {
        expect(queryByTestId("startup-error-banner-install-info")).toBeNull();
      }
      expect(getByRole("alert").textContent).toContain(diagnostic);
      if (refused) expect(getByTestId("startup-error-banner-refused").textContent).toContain(refused);
      expect(queryByTestId("startup-error-banner-command")).toBeNull();
      expect(container.textContent).not.toContain(CLAUDE_NPM);
      fireEvent.click(getByRole("button", { name: "Details" }));
      expect(getByTestId("startup-error-banner-details-body").querySelector("pre")?.textContent).toBe(message);
    },
  );

  it("keeps a missing-binary error separate from a custom command refusal", async () => {
    const message = "entity not found (binary `custom-login` not found on the daemon's PATH)";
    const refused =
      "This Session's command override starts `custom-login`, which AoE does not install. Update the program it starts yourself.";
    stubApi({ info: json(claude({ npm_installable: false, install_command: null, install_refused: refused })) });
    const { findByTestId, getByTestId, queryByTestId, container } = renderBanner({ message });
    await findByTestId("startup-error-banner-refused");
    expect(getByTestId("startup-error-banner-cause").textContent).toBe(message);
    expect(container.textContent!.split(refused)).toHaveLength(2);
    expect(queryByTestId("startup-error-banner-command")).toBeNull();
    expect(container.textContent).not.toMatch(/signed in|aoe plugin update|doctor --fix/);
  });

  // A plugin adapter may share a bundled binary's name; only the qualified id selects it.
  const repair = "aoe acp doctor --fix --adapter acme:claude-agent-acp";
  it.each<StartupCause>([
    { kind: "adapter_unavailable", adapter: "claude-agent-acp", reason: "auto_install_off", repair },
    { kind: "adapter_setup_failed", adapter: "claude-agent-acp", repair },
  ])("names the Daemon's repair line: $kind", (cause) => {
    stubApi({ info: json("unavailable", 503) });
    const { container } = renderBanner({ cause });
    expect(container.textContent).toContain(repair);
  });

  it("does not offer a saved adapter repair when install-info says the current target is a custom command", async () => {
    const refused = "This Session's command override starts `my-runner`, which AoE does not install.";
    stubApi({ info: json(claude({ npm_installable: false, install_command: null, install_refused: refused })) });
    const { findByTestId, container } = renderBanner({
      cause: { kind: "adapter_setup_failed", adapter: "claude-agent-acp", repair },
    });
    await findByTestId("startup-error-banner-refused");
    expect(container.textContent).toContain(refused);
    expect(container.textContent).not.toContain(repair);
  });

  it.each([
    {
      label: "with the Daemon's chown line",
      path: "/home/u/.agent-of-empires/sandbox/s-1/.claude/projects",
      repair: "sudo chown -R 1000:1000 /home/u/.agent-of-empires/sandbox/s-1/.claude",
    },
    { label: "without one", path: "/home/u/.claude/skills", repair: undefined },
  ])("names an unreadable sandbox config folder, not the connector: $label", async ({ path, repair }) => {
    stubApi({ info: json(claude({ sandboxed: true, install_allowed: !repair })) });
    const cause = { kind: "sandbox_config_unreadable", path, repair } satisfies StartupCause;
    const { container, queryByTestId, findByText } = renderBanner({ cause });
    await findByText("Claude couldn't start in Structured view");
    expect(container.textContent).toContain(path);
    expect(queryByTestId("startup-error-banner-command")?.textContent ?? null).toBe(repair ?? null);
    expect(container.textContent).not.toMatch(/connector.*didn't start|isn't installed/i);
    expect(queryByTestId("startup-error-banner-install")).toBeNull();
    expect(queryByTestId("startup-error-banner-sandbox-note")).toBeNull();
  });

  it("shows the sign-in steps for a diagnosed missing sign-in whose message says nothing of it", async () => {
    stubApi({ info: json(claude()) });
    const { findByText } = renderBanner({ message: "request refused", cause: { kind: "auth_required" } });
    await findByText("claude auth login");
  });

  it("doesn't read a container failure that mentions a login as a missing sign-in", () => {
    stubApi({ info: json(claude({ sandboxed: true })) });
    const message =
      "sandbox container ensure failed: ensuring sandbox container: Docker permission denied. Add your user to the docker group and re-login";
    const { container } = renderBanner({ message });
    expect(container.textContent).toContain("Docker permission denied");
    expect(container.textContent).not.toContain("signed in");
  });
});

describe("StartupErrorBanner auth remediation", () => {
  it.each<{ agent: string; profile: AgentProfile; info: AgentInstallInfo; present: string[]; absent: string[] }>([
    {
      agent: "claude",
      profile: CLAUDE_PROFILE,
      info: claude(),
      present: [
        "claude auth login",
        "host terminal",
        "Or set ANTHROPIC_API_KEY in the environment that runs aoe serve, restart aoe serve, then click Retry.",
      ],
      absent: ["codex login", "claude /login", "[sandbox] environment"],
    },
    {
      agent: "codex",
      profile: CODEX_PROFILE,
      info: claude({ agent: "codex", display_name: "Codex" }),
      present: ["codex login", "OPENAI_API_KEY"],
      absent: ["claude auth login", "ANTHROPIC_API_KEY", "--device-auth"],
    },
    {
      agent: "codex",
      profile: CODEX_PROFILE,
      info: claude({ agent: "codex", display_name: "Codex", sandboxed: true }),
      present: [
        "codex login --device-auth",
        "Container terminal",
        "Or set OPENAI_API_KEY in the environment that runs aoe serve, restart aoe serve, then click Retry.",
      ],
      absent: ["host terminal", "[sandbox] environment"],
    },
    {
      agent: "opencode",
      profile: makeAgentProfile({ key: "opencode" }),
      info: opencode,
      present: ["OpenCode isn't signed in", "Sign in to OpenCode"],
      absent: ["claude auth login", "codex login"],
    },
  ])("names the $agent login step, not another agent's", async ({ agent, profile, info, present, absent }) => {
    stubApi({ info: json(info) });
    const message = `Failed to start structured view agent "${agent}": acp client error: agent spawn failed: Agent connection failed: Authentication required`;
    const { findByTestId } = renderBanner({ message, profile });
    const banner = await findByTestId("startup-error-banner");
    await waitFor(() => {
      for (const text of present) expect(banner.textContent).toContain(text);
    });
    expect(banner.textContent).not.toContain("links AoE to");
    for (const text of absent) expect(banner.textContent).not.toContain(text);
  });

  it('calls an unnamed Agent "the Agent" mid-sentence and "The Agent" at the start', async () => {
    stubApi({ info: json("not found", 404) });
    const { findByTestId } = renderBanner({
      message: "agent spawn failed: authentication required",
      profile: makeAgentProfile({ key: "opencode" }),
    });
    const banner = await findByTestId("startup-error-banner");
    expect(banner.textContent).toContain("The Agent couldn't start in Structured view");
    expect(banner.textContent).toContain("but the Agent isn't signed in. Sign in to the Agent,");
    expect(banner.textContent).not.toContain("the agent");
  });
});

describe("StartupErrorBanner Retry", () => {
  it.each(["session", "message", "Retry"] as const)(
    "withdraws the previous install command across a new %s read and a failed response",
    async (changed) => {
      const answer = Promise.withResolvers<Response>();
      const fetchMock = vi
        .fn(async (url: string) => {
          if (url.endsWith("/acp/spawn")) return new Response("{}");
          return answer.promise;
        })
        .mockResolvedValueOnce(new Response(JSON.stringify(claude())));
      vi.stubGlobal("fetch", fetchMock);
      const { rerender, findByTestId, getByTestId, queryByTestId, container } = render(
        <StartupErrorBanner sessionId="s1" message={SPAWN_MSG} acpWorkerState="absent" canRecover />,
      );
      expect((await findByTestId("startup-error-banner-command")).textContent).toBe(CLAUDE_NPM);

      if (changed === "Retry") {
        fireEvent.click(getByTestId("startup-error-banner-retry"));
      } else {
        rerender(
          <StartupErrorBanner
            sessionId={changed === "session" ? "s2" : "s1"}
            message={changed === "message" ? "different error" : SPAWN_MSG}
            acpWorkerState="absent"
            canRecover
          />,
        );
      }
      expect(getByTestId("startup-error-banner-install-info").textContent).toContain("Checking");
      expect(queryByTestId("startup-error-banner-command")).toBeNull();
      await act(async () => answer.resolve(new Response(null, { status: 503 })));
      expect(getByTestId("startup-error-banner-install-info").textContent).toContain("couldn't check");
      expect(queryByTestId("startup-error-banner-command")).toBeNull();
      expect(queryByTestId("startup-error-banner-install")).toBeNull();
      expect(container.textContent).not.toContain("doctor --fix");
    },
  );

  it.each([
    ["spawns when no Worker is left", "absent", "/acp/spawn"],
    ["restarts a Worker that hasn't settled, so it can't refuse the Retry", "running", "/acp/restart"],
  ] as const)("%s, handing the error to the startup line first", async (_label, acpWorkerState, path) => {
    const spy = stubApi({ info: json(claude()), spawn: json({}), restart: json({}) });
    const onRetryStarted = vi.fn(() => expect(calls(spy, path)).toBe(0));
    const onRetryFailed = vi.fn();
    const { getByTestId } = renderBanner({ acpWorkerState, restartEpoch: 3, onRetryStarted, onRetryFailed });
    fireEvent.click(getByTestId("startup-error-banner-retry"));
    await waitFor(() => expect(calls(spy, path)).toBe(1));
    expect(calls(spy, path === "/acp/spawn" ? "/acp/restart" : "/acp/spawn")).toBe(0);
    expect(onRetryStarted.mock.calls).toEqual([[3, SPAWN_MSG]]);
    expect(onRetryFailed).not.toHaveBeenCalled();
  });
});

it("offers an ordinary restart for an unreachable retained worker without choosing a new conversation", async () => {
  const spy = stubApi({ restart: json({}) });
  const onRestarted = vi.fn();
  const { getByRole } = render(
    <SessionBanners
      sessionId="s-1"
      state={{
        ...emptyAcpState(),
        connectionUnavailable: { source: "runner_record", cause: "ownership_unconfirmed", phase: "establishing" },
      }}
      startingAgent={null}
      canRestart
      acpWorkerState="absent"
      trashedAt={null}
      archivedAt={null}
      snoozedUntil={null}
      dismissError={vi.fn()}
      onRestarted={onRestarted}
    />,
  );
  expect(calls(spy, "/acp/restart")).toBe(0);
  fireEvent.click(getByRole("button", { name: "Restart session" }));
  await waitFor(() => expect(onRestarted).toHaveBeenCalledOnce());
  expect(spy.mock.calls).toEqual([
    ["/api/sessions/s-1/acp/restart", expect.objectContaining({ method: "POST", body: "{}" })],
  ]);
});

describe("StartupErrorBanner Details", () => {
  it("shows a declared sign-in command without enabling Retry for a replayed error", async () => {
    const spy = stubApi({ info: json(claude({ agent: "zeta-runner", display_name: "Zeta Runner" })) });
    const profile = makeAgentProfile({
      key: "zeta-runner",
      sign_in: { command: "zeta-runner login", api_key_env: "ZETA_RUNNER_KEY" },
    });
    const state = applyEvent(emptyAcpState(), {
      session_id: "s-1",
      seq: 1,
      event: {
        AgentStartupError: { message: 'Failed to start structured view agent "zeta-runner": authentication required' },
      },
    });
    const { findByText, getByTestId } = render(
      <AgentProfileProvider profile={profile}>
        <SessionBanners
          sessionId="s-1"
          state={{
            ...state,
            connectionUnavailable: { source: "runner_record", cause: "ownership_unconfirmed", phase: "establishing" },
          }}
          startingAgent={null}
          canRestart
          acpWorkerState="running"
          trashedAt={null}
          archivedAt={null}
          snoozedUntil={null}
          dismissError={vi.fn()}
        />
      </AgentProfileProvider>,
    );
    expect(await findByText("zeta-runner login")).toBeTruthy();
    expect(await findByText("ZETA_RUNNER_KEY")).toBeTruthy();
    const retry = getByTestId("startup-error-banner-retry");
    expect(retry.hasAttribute("disabled")).toBe(true);
    retry.click();
    expect(calls(spy, "/acp/restart")).toBe(0);
  });

  it("starts closed and keeps opened startup details and logs through an establishing connection loss", async () => {
    const spy = stubApi({
      info: json(claude({ install_allowed: true })),
      log: json({ exists: true, tail: "bootstrap failed before input" }),
    });
    let state = { ...emptyAcpState(), startupError: SPAWN_MSG };
    const props = {
      sessionId: "s-1",
      startingAgent: null,
      canRestart: true,
      acpWorkerState: "absent" as const,
      trashedAt: null,
      archivedAt: null,
      snoozedUntil: null,
      recreateContainer: { block: "not_sandboxed" as const, title: "" },
      dismissError: vi.fn(),
      onSwitchToTerminal: vi.fn(),
    };
    const { getByTestId, queryByTestId, findByTestId, rerender } = render(<SessionBanners {...props} state={state} />);
    const actions = [
      await findByTestId("startup-error-banner-install"),
      getByTestId("startup-error-banner-retry"),
      getByTestId("startup-error-banner-terminal"),
    ];
    for (const action of actions) expect(action.hasAttribute("disabled")).toBe(false);
    const toggle = getByTestId("startup-error-banner-details");
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    expect(queryByTestId("startup-error-banner-details-body")).toBeNull();
    fireEvent.click(toggle);
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
    const body = getByTestId("startup-error-banner-details-body");
    expect(body.textContent).toContain(SPAWN_MSG);
    expect(within(body).getByTestId("acp-agent-log-toggle")).toBeTruthy();
    state = {
      ...state,
      connectionUnavailable: { source: "control", cause: "read_failed", phase: "establishing" },
    };
    rerender(<SessionBanners {...props} state={state} />);
    expect(getByTestId("startup-error-banner-details-body")).toBe(body);
    expect(getByTestId("startup-error-banner-details").getAttribute("aria-expanded")).toBe("true");
    for (const action of actions) {
      expect(action.hasAttribute("disabled")).toBe(true);
      action.click();
    }
    fireEvent.click(within(body).getByTestId("acp-agent-log-toggle"));
    await waitFor(() =>
      expect(within(body).getByTestId("acp-agent-log-pre").textContent).toContain("bootstrap failed before input"),
    );
    state = { ...state, connectionUnavailable: null };
    rerender(<SessionBanners {...props} state={state} />);
    expect(getByTestId("startup-error-banner-details-body")).toBe(body);
    expect(getByTestId("startup-error-banner-details").getAttribute("aria-expanded")).toBe("true");
    expect(within(body).getByTestId("acp-agent-log-pre").textContent).toContain("bootstrap failed before input");
    for (const action of actions) expect(action.hasAttribute("disabled")).toBe(false);
    expect(calls(spy, "/acp/worker-log")).toBe(1);
    expect(calls(spy, "/acp/spawn")).toBe(0);
    expect(calls(spy, "/acp/restart")).toBe(0);
    expect(calls(spy, "/acp/install-agent")).toBe(0);
    expect(props.onSwitchToTerminal).not.toHaveBeenCalled();
  });

  it.each([
    {
      label: "cold retained ownership uncertainty",
      canRestart: true,
      unavailable: { source: "runner_record", cause: "ownership_unconfirmed", phase: "establishing" },
    },
    {
      label: "cold post-establishment connection loss",
      canRestart: true,
      unavailable: { source: "control", cause: "read_failed", phase: "established" },
    },
    { label: "read-only recovery policy", canRestart: false, unavailable: null },
  ] as const)("keeps replayed startup diagnostics read-only during $label", async ({ canRestart, unavailable }) => {
    const spy = stubApi({
      info: json(claude({ install_allowed: true })),
      log: json({ exists: true, tail: "retained startup diagnostic" }),
    });
    const replayed = applyEvent(emptyAcpState(), {
      session_id: "s-1",
      seq: 1,
      event: { AgentStartupError: { message: SPAWN_MSG } },
    });
    const onSwitchToTerminal = vi.fn();
    const { getByTestId, findByTestId } = render(
      <SessionBanners
        sessionId="s-1"
        state={{ ...replayed, connectionUnavailable: unavailable }}
        startingAgent={null}
        canRestart={canRestart}
        acpWorkerState="running"
        trashedAt={null}
        archivedAt={null}
        snoozedUntil={null}
        dismissError={vi.fn()}
        onSwitchToTerminal={onSwitchToTerminal}
      />,
    );
    for (const action of [
      await findByTestId("startup-error-banner-install"),
      getByTestId("startup-error-banner-retry"),
      getByTestId("startup-error-banner-terminal"),
    ]) {
      expect(action.hasAttribute("disabled")).toBe(true);
      action.click();
    }
    fireEvent.click(getByTestId("startup-error-banner-details"));
    const body = getByTestId("startup-error-banner-details-body");
    expect(body.textContent).toContain(SPAWN_MSG);
    fireEvent.click(within(body).getByTestId("acp-agent-log-toggle"));
    await waitFor(() =>
      expect(within(body).getByTestId("acp-agent-log-pre").textContent).toContain("retained startup diagnostic"),
    );
    expect(calls(spy, "/acp/worker-log")).toBe(1);
    expect(calls(spy, "/acp/spawn")).toBe(0);
    expect(calls(spy, "/acp/restart")).toBe(0);
    expect(calls(spy, "/acp/install-agent")).toBe(0);
    expect(onSwitchToTerminal).not.toHaveBeenCalled();
  });
});

describe("AgentLogDisclosure", () => {
  it("fetches the worker log only on first open and renders the tail", async () => {
    const log = json({ exists: true, tail: "ERROR acp.acp: spawn failed\nclaude execve: ENOEXEC" });
    const spy = stubApi({ info: json(claude()), log });
    const { getByTestId } = renderBanner();
    fireEvent.click(getByTestId("startup-error-banner-details"));
    expect(calls(spy, "/acp/worker-log")).toBe(0);
    fireEvent.click(getByTestId("acp-agent-log-toggle"));
    await waitFor(() => expect(getByTestId("acp-agent-log-pre").textContent).toContain("ENOEXEC"));
    expect(spy.mock.calls.find(([url]) => String(url).includes("/worker-log"))?.[0]).toContain(
      "/api/sessions/s-1/acp/worker-log?tail=200",
    );
  });
});
