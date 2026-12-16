// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, waitFor, within } from "@testing-library/react";

import type { AgentInstallInfo } from "../../../lib/api";
import type { AcpWorkerState } from "../../../lib/types";
import { StartupErrorBanner } from "../StartupErrorBanner";

const writeClipboard = vi.fn();
vi.mock("../../../lib/clipboard", () => ({
  writeClipboard: (text: string) => writeClipboard(text),
}));

const NATIVE_BINARY_MSG =
  'agent spawn failed: ACP connection failed: Internal error: { "details": "Claude Code native binary at /usr/lib/node_modules/.../claude exists but failed to launch." }';
const SPAWN_MSG =
  'Failed to start structured view agent "claude": acp client error: agent spawn failed: runner closed before Hello';
const CLAUDE_NPM = "npm install -g @agentclientprotocol/claude-agent-acp@latest";

const claude = (over: Partial<AgentInstallInfo> = {}): AgentInstallInfo => ({
  agent: "claude",
  display_name: "Claude",
  install_command: CLAUDE_NPM,
  npm_installable: true,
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
}: {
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
    <StartupErrorBanner
      sessionId="s-1"
      message={message}
      acpWorkerState={acpWorkerState}
      retriedError={retriedError}
      restartFailed={restartFailed}
      restartEpoch={restartEpoch}
      onRetryStarted={onRetryStarted}
      onRetryFailed={onRetryFailed}
      onSwitchToTerminal={switchable ? onSwitchToTerminal : undefined}
    />,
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
      texts: ["connects AoE to Claude", "Run this where the Daemon runs, then Retry."],
      absent: ["inside the container"],
      actions: ["Retry", "Use Terminal view"],
    },
    {
      label: "the missing-binary error names its cause",
      info: claude(),
      message: `Failed to start structured view agent "claude": acp client error: agent spawn failed: entity not found (binary \`claude-agent-acp\` not found on the daemon's PATH or in any known node-manager bin dir)`,
      headline: "Claude couldn't start in Structured view",
      command: CLAUDE_NPM,
      texts: ["Claude's ACP adapter isn't installed where the Daemon runs."],
      absent: ["usually missing or out of date"],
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
      absent: ["usually missing or out of date", CLAUDE_NPM],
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
      label: "no install info: the Agent from the message and doctor --fix",
      info: null,
      message: SPAWN_MSG.replace('"claude"', '"codex"'),
      headline: "codex couldn't start in Structured view",
      command: null,
      texts: ["aoe acp doctor --fix"],
      absent: [],
      actions: ["Retry", "Use Terminal view"],
    },
    {
      label: "a specific remediation keeps its text and offers no install",
      info: claude({ install_allowed: true }),
      message: NATIVE_BINARY_MSG,
      headline: "Claude couldn't start in Structured view",
      command: null,
      texts: ["Architecture mismatch", "dynamic loader", "bind-mounted into a container"],
      absent: ["aoe acp doctor --fix", "connects AoE to"],
      actions: ["Retry", "Use Terminal view"],
    },
    {
      label: "the short native-binary form gets the same remediation",
      info: claude({ install_allowed: true }),
      message: "ACP connection failed: native binary failed to launch",
      headline: "Claude couldn't start in Structured view",
      command: null,
      texts: ["Architecture mismatch"],
      absent: ["aoe acp doctor --fix", "connects AoE to"],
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
  ])("$label", async ({ info, message, switchable = true, headline, command, texts, absent, actions }) => {
    const spy = stubApi({ info: info ? json(info) : json("boom", 500) });
    const { container, findByText, queryByTestId, getByRole } = renderBanner({ message, switchable });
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

describe("StartupErrorBanner auth remediation", () => {
  it.each<{ agent: string; info: AgentInstallInfo; present: string[]; absent: string[] }>([
    {
      agent: "claude",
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
      info: claude({ agent: "codex", display_name: "Codex" }),
      present: ["codex login", "OPENAI_API_KEY"],
      absent: ["claude auth login", "ANTHROPIC_API_KEY", "--device-auth"],
    },
    {
      agent: "codex",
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
      info: opencode,
      present: ["OpenCode isn't signed in", "Sign in to OpenCode"],
      absent: ["claude auth login", "codex login"],
    },
  ])("names the $agent login step, not another agent's", async ({ agent, info, present, absent }) => {
    stubApi({ info: json(info) });
    const message = `Failed to start structured view agent "${agent}": authentication required`;
    const { findByTestId } = renderBanner({ message });
    const banner = await findByTestId("startup-error-banner");
    await waitFor(() => {
      for (const text of present) expect(banner.textContent).toContain(text);
    });
    expect(banner.textContent).not.toContain("usually missing");
    for (const text of absent) expect(banner.textContent).not.toContain(text);
  });
});

describe("StartupErrorBanner install", () => {
  it.each([
    ["npm_missing", "npm isn't on the Daemon's PATH"],
    ["not_npm_installable", "The Daemon can't install this ACP adapter with npm"],
    ["container_not_running", "The Session's sandbox container isn't running"],
    [
      "install_disabled",
      'Turn on "Let the Web dashboard install Agents" in the aoe TUI settings (Global, Acp tab, Advanced)',
    ],
    ["install_timeout", "`npm install -g` did not finish within 180s."],
  ])("a %s refusal shows its own message and doesn't respawn", async (code, text) => {
    const spy = stubApi({
      info: json(claude({ install_allowed: true })),
      install: json({ error: code, message: "`npm install -g` did not finish within 180s." }, 400),
    });
    const { findByTestId } = renderBanner();
    fireEvent.click(await findByTestId("startup-error-banner-install"));
    expect((await findByTestId("adapter-install-error")).textContent).toContain(text);
    expect(calls(spy, "/acp/spawn")).toBe(0);
  });

  it("shows npm's output when the install exits non-zero", async () => {
    stubApi({
      info: json(claude({ install_allowed: true })),
      install: json({ success: false, exit_code: 243, stdout: "", stderr: "npm ERR! EACCES", recovered_sessions: 0 }),
    });
    const { findByTestId, findByText } = renderBanner();
    fireEvent.click(await findByTestId("startup-error-banner-install"));
    const error = await findByTestId("adapter-install-error");
    expect(error.textContent).toContain("Install exited with code 243");
    // The token resolved.rs lifts to AA on the banner's tint, not the raw error hue.
    expect(error.classList).toContain("text-status-error-text");
    await findByText("npm ERR! EACCES");
  });

  it("respawns once the install succeeds", async () => {
    const spy = stubApi({
      info: json(claude({ install_allowed: true })),
      install: json({ success: true, exit_code: 0, stdout: "added 1 package", stderr: "", recovered_sessions: 0 }),
      spawn: json({}),
    });
    const { findByTestId } = renderBanner();
    fireEvent.click(await findByTestId("startup-error-banner-install"));
    await waitFor(() => expect(calls(spy, "/acp/spawn")).toBe(1));
  });
});

describe("StartupErrorBanner Retry", () => {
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

describe("StartupErrorBanner sandbox login", () => {
  const LOGIN_MESSAGE = "sandbox login required for claude: run `aoe sandbox login --tool claude`";
  const LOGIN_BODY = { login_id: "login-1", url: "https://login.example.test/authorize?code=true" };
  /** Answers the login endpoints, and 404s the rest the banner asks on mount. */
  const isStart = (url: string, init?: RequestInit) =>
    url.split("?")[0] === "/api/sandbox/login" && init?.method === "POST";
  function stubLogin() {
    const spy = vi.fn(async (url: string, init?: RequestInit) =>
      isStart(url, init)
        ? new Response(JSON.stringify(LOGIN_BODY), { status: 200 })
        : new Response("not found", { status: 404 }),
    );
    vi.stubGlobal("fetch", spy);
    return spy;
  }
  const loginCall = (spy: ReturnType<typeof stubLogin>) =>
    spy.mock.calls.find(([url, init]) => isStart(String(url), init));

  it("offers Log in only for the login-required cause", () => {
    stubApi({});
    const withCause = render(
      <StartupErrorBanner
        sessionId="s-1"
        acpWorkerState="absent"
        message={LOGIN_MESSAGE}
        cause={{ kind: "sandbox_login_required" }}
      />,
    );
    expect(withCause.queryByRole("button", { name: "Log in" })).not.toBeNull();
    withCause.unmount();

    const otherCause = render(
      <StartupErrorBanner
        sessionId="s-1"
        acpWorkerState="absent"
        message={LOGIN_MESSAGE}
        cause={{ kind: "container_missing" }}
      />,
    );
    expect(otherCause.queryByRole("button", { name: "Log in" })).toBeNull();
    otherCause.unmount();

    const noCause = renderBanner({ message: LOGIN_MESSAGE });
    expect(noCause.queryByRole("button", { name: "Log in" })).toBeNull();
  });

  it("shows the server's message and logs in the command and profile it named", async () => {
    const message =
      "sandbox login required for personal: run `aoe sandbox login -p work --tool personal --command claude`";
    const spy = stubLogin();
    const { container, getByRole, findByRole } = render(
      <StartupErrorBanner
        sessionId="s-1"
        acpWorkerState="absent"
        tool="personal"
        message={message}
        cause={{ kind: "sandbox_login_required", command: "claude", profile: "work" }}
      />,
    );
    // The recovery command is the server's text, not one built here.
    expect(container.textContent).toContain(message);
    fireEvent.click(getByRole("button", { name: "Log in" }));
    await findByRole("dialog");
    await waitFor(() => expect(loginCall(spy)).toBeDefined());
    expect(loginCall(spy)?.[1]).toEqual(
      expect.objectContaining({
        method: "POST",
        body: expect.stringMatching(
          /^\{"force":false,"tool":"personal","command":"claude","profile":"work","lease":"[0-9a-f]{32}"\}$/,
        ),
      }),
    );
  });

  it("offers no Log in for a runtime that cannot run the login, and shows its refusal as is", () => {
    stubApi({});
    const refusal =
      "sandbox.shared_credential is separate_login, which is not supported with Apple Container; use host_seed or Docker/Podman";
    const { container, queryByRole } = render(
      <StartupErrorBanner
        sessionId="s-1"
        acpWorkerState="absent"
        message={refusal}
        cause={{ kind: "sandbox_login_unsupported" }}
      />,
    );
    expect(queryByRole("button", { name: "Log in" })).toBeNull();
    expect(container.textContent).toContain("Sandbox login not supported");
    expect(container.textContent).toContain(refusal);
    // The refusal is the guidance: the adapter and credentials remediation does not apply.
    expect(container.textContent).not.toContain("claude /login");
    expect(container.textContent).not.toContain("aoe acp doctor");
  });
});
