// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, waitFor, within } from "@testing-library/react";

import type { IncompatibleAgentDetail } from "../../../lib/acpTypes";
import type { AgentInstallInfo } from "../../../lib/api";
import { InstallAgentError } from "../../../lib/api";
import type { RecreateContainer } from "../../sidebar/sessionActionTargets";
import { AdapterCard } from "../AdapterCard";

const fetchAgentInstallInfo = vi.fn();
const installAcpAgent = vi.fn();
const recreateSessionContainer = vi.fn();
const fetchUpdateStatus = vi.fn();
const writeClipboard = vi.fn().mockResolvedValue(true);
vi.mock("../../../lib/clipboard", () => ({
  writeClipboard: (text: string) => writeClipboard(text),
}));
vi.mock("../../../lib/api", async (importOriginal) => ({
  InstallAgentError: (await importOriginal<typeof import("../../../lib/api")>()).InstallAgentError,
  fetchAgentInstallInfo: (...args: unknown[]) => fetchAgentInstallInfo(...args),
  installAcpAgent: (...args: unknown[]) => installAcpAgent(...args),
  recreateSessionContainer: (...args: unknown[]) => recreateSessionContainer(...args),
  fetchUpdateStatus: (...args: unknown[]) => fetchUpdateStatus(...args),
}));

const CLAUDE_NPM = "npm install -g @agentclientprotocol/claude-agent-acp@latest";
const IN_CONTAINER = "podman exec aoe-sandbox-s1 npm install -g @agentclientprotocol/claude-agent-acp@latest";
// The catalogue hint, with the note that isn't part of the command.
const OPENCODE = "curl -fsSL https://opencode.ai/install | bash  (then `opencode acp`)";
const OPENCODE_COMMAND = "curl -fsSL https://opencode.ai/install | bash";

// The Daemon sends protocol versions in Rust's Debug form today; a bare number once it formats them for display.
const protocol = (expected: string, received: string): IncompatibleAgentDetail => ({
  kind: "unsupported_protocol_version",
  expected,
  received,
});
const ADAPTER_NEWER = protocol("ProtocolVersion(1)", "ProtocolVersion(2)");
const ADAPTER_OLDER = protocol("ProtocolVersion(2)", "ProtocolVersion(1)");

const incompatible = (auto_install = true, install_command = CLAUDE_NPM): IncompatibleAgentDetail => ({
  kind: "incompatible_agent_version",
  package_name: "@agentclientprotocol/claude-agent-acp",
  installed: "0.55.0",
  required: "0.82.0",
  install_command,
  auto_install,
});

const info = (over: Partial<AgentInstallInfo> = {}): AgentInstallInfo => ({
  agent: "claude",
  display_name: "Claude",
  install_command: CLAUDE_NPM,
  npm_installable: true,
  install_allowed: false,
  install_blocked: "setting_off",
  sandboxed: false,
  container_install_command: null,
  managed_by: null,
  doctor_command: null,
  ...over,
});
const allowed = { install_allowed: true, install_blocked: null } as const;
const sandbox = { sandboxed: true, container_install_command: IN_CONTAINER } as const;
const opencode = info({
  agent: "opencode",
  display_name: "OpenCode",
  install_command: OPENCODE,
  npm_installable: false,
  ...allowed,
});

const installOk = (recovered_sessions = 0) => ({
  session_id: "s1",
  package: "@agentclientprotocol/claude-agent-acp@latest",
  success: true,
  exit_code: 0,
  stdout: "added 1 package",
  stderr: "",
  recovered_sessions,
});
const spawnCall = () =>
  expect(fetch).toHaveBeenCalledWith("/api/sessions/s1/acp/spawn", expect.objectContaining({ method: "POST" }));

/** Text sits only on colours the theme contrast test holds to AA on this card. */
function expectValidatedText(screen: HTMLElement) {
  expect(screen.querySelectorAll(".text-text-dim, .text-status-error")).toHaveLength(0);
  // Status green is no text colour; it only tints the decorative step indicator.
  expect(screen.querySelectorAll(".text-status-running:not([aria-hidden])")).toHaveLength(0);
}

/** Opens Details, where the steps and every action past the first two live; a no-op once it's open. */
function openDetails(getByTestId: (id: string) => HTMLElement) {
  const toggle = getByTestId("startup-error-details");
  if (toggle.getAttribute("aria-expanded") !== "true") fireEvent.click(toggle);
}

/** Renders once install-info has answered, with Details open unless `closed`, since most rows read the steps. */
async function renderScreen(
  detail: IncompatibleAgentDetail,
  answer: AgentInstallInfo | null = info(),
  props: {
    isSandboxed?: boolean;
    recreateContainer?: RecreateContainer;
    onSwitchToTerminal?: () => void;
    onLeaveWithFocus?: () => void;
  } = {},
  { closed = false }: { closed?: boolean } = {},
) {
  fetchAgentInstallInfo.mockResolvedValue(answer);
  const view = render(<AdapterCard detail={detail} sessionId="s1" {...props} />);
  await waitFor(() => expect(fetchAgentInstallInfo).toHaveBeenCalledWith("s1"));
  if (answer) await waitFor(() => expect(view.getByRole("heading").textContent).toContain(answer.display_name));
  if (!closed) openDetails(view.getByTestId);
  return view;
}

const buttons = (root: HTMLElement) =>
  within(root)
    .queryAllByRole("button")
    .map((b) => b.textContent)
    .filter((t) => t !== "Details" && t !== "Copy");

const stepTitles = (getByTestId: (id: string) => HTMLElement) =>
  [1, 2].map((n) => getByTestId(`startup-error-step-${n}`).querySelector("div > div")?.textContent ?? "");

/** A step names only buttons that render. */
function expectStepsNameRenderedButtons(screen: HTMLElement, titles: string[]) {
  for (const title of titles) {
    const named = /^Click (.+?)(?: to .+)?$/.exec(title)?.[1];
    if (named) expect(buttons(screen), title).toContain(named);
  }
  for (const m of (screen.textContent ?? "").matchAll(/then (Check again|Update[^.:]*)/g)) {
    expect(buttons(screen), m[0]).toContain(m[1]);
  }
}

beforeEach(() => {
  fetchAgentInstallInfo.mockReset();
  installAcpAgent.mockReset();
  recreateSessionContainer.mockReset();
  fetchUpdateStatus.mockReset().mockResolvedValue(null);
  vi.stubGlobal("fetch", vi.fn().mockResolvedValue({ ok: true, text: () => Promise.resolve("") }));
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("AdapterCard", () => {
  it.each<[string, IncompatibleAgentDetail, AgentInstallInfo, string, string]>([
    [
      "out of date",
      incompatible(),
      info(),
      "Claude needs an update",
      "claude-agent-acp 0.55.0 · needs 0.82.0 or newer",
    ],
    [
      "out of date, Sandbox",
      incompatible(),
      info(sandbox),
      "Claude needs an update in this sandbox",
      "claude-agent-acp 0.55.0 · needs 0.82.0 or newer",
    ],
    [
      "OpenCode",
      { ...incompatible(false, OPENCODE), package_name: "opencode-acp" },
      opencode,
      "OpenCode needs an update",
      "opencode-acp 0.55.0 · needs 0.82.0 or newer",
    ],
    [
      "no version",
      { kind: "missing_agent_info", expected_package: "pkg", install_command: CLAUDE_NPM, auto_install: true },
      info(),
      "Claude didn't report its version",
      "pkg · no version reported",
    ],
    [
      "wrong package",
      {
        kind: "mismatched_agent_name",
        expected: "pkg",
        received: "wrapper",
        install_command: CLAUDE_NPM,
        auto_install: true,
      },
      info(),
      "Claude's adapter isn't the package AoE expects",
      "wrapper reported · expected pkg",
    ],
    [
      "bad version",
      {
        kind: "unparseable_agent_version",
        package_name: "pkg",
        raw_version: "not-semver",
        required: "0.82.0",
        install_command: CLAUDE_NPM,
        auto_install: true,
      },
      info(),
      "Claude reported a version AoE can't read",
      'pkg "not-semver" · needs 0.82.0 or newer',
    ],
    [
      "protocol, adapter newer",
      ADAPTER_NEWER,
      info(),
      "Claude's adapter is newer than this version of AoE",
      "protocol 2 · this AoE speaks 1",
    ],
    [
      "protocol, adapter newer, bare numbers",
      protocol("1", "2"),
      info(),
      "Claude's adapter is newer than this version of AoE",
      "protocol 2 · this AoE speaks 1",
    ],
    [
      "protocol, adapter older",
      ADAPTER_OLDER,
      info(),
      "Claude's adapter is too old for this version of AoE",
      "protocol 1 · this AoE speaks 2",
    ],
    [
      "protocol, adapter older, bare numbers",
      protocol("2", "1"),
      info(),
      "Claude's adapter is too old for this version of AoE",
      "protocol 1 · this AoE speaks 2",
    ],
    [
      "protocol, versions it can't read",
      protocol("one", "two"),
      info(),
      "Claude uses a protocol this AoE doesn't support",
      "protocol two · this AoE speaks one",
    ],
    [
      "proxy hello",
      { kind: "invalid_proxy_hello", reason: "unsupported proxy protocol_version 9" },
      info(),
      "Claude's plugin isn't compatible with this AoE",
      "unsupported proxy protocol_version 9",
    ],
  ])("%s: names the Agent and what is wrong", async (_label, detail, answer, headline, version) => {
    const { getByRole, getByTestId } = await renderScreen(detail, answer);
    expect(getByRole("heading").textContent).toBe(headline);
    expect(getByTestId("startup-error-version").textContent).toBe(version);
    expect(getByTestId("startup-error-screen").getAttribute("role")).toBe("alert");
  });

  const CODEX_DOCTOR = "aoe acp doctor --fix --adapter codex-acp";
  const codexOff = {
    agent: "codex",
    display_name: "Codex",
    install_blocked: "auto_install_off",
    managed_by: "auto_install_off",
    doctor_command: CODEX_DOCTOR,
  };
  const ours = { install_blocked: "managed", managed_by: "managed" } as const;
  const prebuilt = { install_blocked: "prebuilt", managed_by: "prebuilt" } as const;
  const readOnly = { install_blocked: "read_only", managed_by: "managed" } as const;
  const olderWithNpm: IncompatibleAgentDetail = { ...ADAPTER_OLDER, install_command: CLAUDE_NPM };
  const check = ["Check again"];
  it.each([
    ["managed", incompatible(true), ours, "AoE installs its own copy", null, check],
    [
      "auto-install off, Codex",
      incompatible(true),
      codexOff,
      "acp.auto_install_adapters is off",
      CODEX_DOCTOR,
      ["Check again", "Copy update command"],
    ],
    ["prebuilt", incompatible(true), prebuilt, "Replace it there, or unset the variable", null, check],
    ["managed, older protocol", olderWithNpm, ours, "AoE installs its own copy", null, check],
    ["read-only, older protocol", olderWithNpm, readOnly, "AoE installs its own copy", null, []],
  ] as const)(
    "a saved failure for an adapter AoE runs itself (%s) drops the npm command, and copies doctor's where it's needed",
    async (_label, detail, over, step, doctor, offered) => {
      const managed = info({ install_command: null, npm_installable: false, ...over });
      const { getByTestId, queryByTestId, container } = await renderScreen(detail, managed);
      expect(getByTestId("startup-error-managed").textContent).toContain(step);
      expect(queryByTestId("startup-error-doctor-command")?.textContent ?? null).toEqual(
        doctor && expect.stringContaining(doctor),
      );
      expect(queryByTestId("startup-error-doctor-command")?.closest("p") ?? null).toBeNull();
      expect(container.textContent).not.toContain(CLAUDE_NPM);
      expect(queryByTestId("startup-error-install-command")).toBeNull();
      expect(
        buttons(getByTestId("startup-error-screen")).filter((b) => b !== "Use Terminal view" && b !== "Copy"),
      ).toEqual(offered);
    },
  );

  it("copies only the command from a catalogue hint and shows its note beside it", async () => {
    const { getByTestId, getByRole } = await renderScreen(incompatible(false, OPENCODE), opencode);
    const block = getByTestId("startup-error-install-command").parentElement!.parentElement!;
    expect(block.textContent).toContain("then `opencode acp`");
    fireEvent.click(getByRole("button", { name: "Copy" }));
    await waitFor(() => expect(writeClipboard).toHaveBeenCalledWith(OPENCODE_COMMAND));
  });

  it("explains a rejected proxy hello without blaming the version", async () => {
    const detail: IncompatibleAgentDetail = {
      kind: "invalid_proxy_hello",
      reason: "proxy hello has an empty plugin_id",
    };
    const { getByTestId } = await renderScreen(detail);
    openDetails(getByTestId);
    const body = getByTestId("startup-error-details-body").textContent;
    expect(body).toContain("The plugin's proxy hello was rejected");
    expect(body).not.toContain("contract version");
    // The composer's line repeats this fix.
    expect(stepTitles(getByTestId)[0]).toBe("Update the agent plugin or aoe");
  });

  it.each([
    [false, "The Agent needs an update"],
    [true, "The Agent needs an update in this sandbox"],
  ])("names no Agent until install-info answers (sandboxed=%s)", (isSandboxed, headline) => {
    fetchAgentInstallInfo.mockReturnValue(new Promise(() => {}));
    const { getByRole } = render(<AdapterCard detail={incompatible()} sessionId="s1" isSandboxed={isSandboxed} />);
    expect(getByRole("heading").textContent).toBe(headline);
  });

  it.each([
    ["saved npm failure", incompatible(true)],
    ["older protocol", { ...ADAPTER_OLDER, install_command: CLAUDE_NPM }],
  ] as const)("a host Session's %s offers no recovery while install-info is held", async (_label, detail) => {
    let answer: (next: AgentInstallInfo | null) => void = () => {};
    fetchAgentInstallInfo.mockReturnValue(new Promise((resolve) => (answer = resolve)));
    const { getByTestId, queryByTestId, container } = render(<AdapterCard detail={detail} sessionId="s1" />);
    await waitFor(() => expect(fetchAgentInstallInfo).toHaveBeenCalledWith("s1"));
    expect(getByTestId("startup-error-policy").textContent).toContain("Checking how");
    expect(container.textContent).not.toContain(CLAUDE_NPM);
    expect(buttons(getByTestId("startup-error-screen"))).toEqual([]);
    openDetails(getByTestId);
    expect(queryByTestId("startup-error-steps")).toBeNull();
    act(() =>
      answer(
        info({ install_command: null, npm_installable: false, install_blocked: "managed", managed_by: "managed" }),
      ),
    );
    await waitFor(() => expect(queryByTestId("startup-error-policy")).toBeNull());
    expect(getByTestId("startup-error-managed").textContent).toContain("AoE installs its own copy");
    expect(container.textContent).not.toContain(CLAUDE_NPM);
  });

  it("a failed install-info read offers only Try again, which reads it again", async () => {
    fetchAgentInstallInfo.mockResolvedValue(null);
    const { getByTestId, getByRole, queryByTestId, container } = render(
      <AdapterCard detail={incompatible(true)} sessionId="s1" />,
    );
    await waitFor(() => expect(getByTestId("startup-error-policy").textContent).toContain("couldn't check"));
    expect(container.textContent).not.toContain(CLAUDE_NPM);
    expect(buttons(getByTestId("startup-error-screen"))).toEqual(["Try again"]);
    fetchAgentInstallInfo.mockResolvedValue(
      info({ install_command: null, npm_installable: false, install_blocked: "managed", managed_by: "managed" }),
    );
    fireEvent.click(getByRole("button", { name: "Try again" }));
    await waitFor(() => expect(queryByTestId("startup-error-policy")).toBeNull());
    openDetails(getByTestId);
    expect(getByTestId("startup-error-managed")).toBeTruthy();
    expect(fetchAgentInstallInfo).toHaveBeenCalledTimes(2);
    expect(buttons(getByTestId("startup-error-screen"))).toEqual(["Check again"]);
  });

  it.each<{
    label: string;
    detail: IncompatibleAgentDetail;
    answer: AgentInstallInfo;
    eyebrow: string;
    steps: string[];
    stepOneDone?: boolean;
    buttons: string[];
    /** The primary button is disabled and described by the line saying to allow installs. */
    locked?: boolean;
    command: string | null;
    text?: string;
  }>([
    {
      label: "host, installs off",
      detail: incompatible(),
      answer: info(),
      eyebrow: "Adapter out of date",
      steps: ["Allow installs from the Web dashboard", "Update Claude"],
      stepOneDone: false,
      buttons: ["Update & restart", "Copy update command", "Check again"],
      locked: true,
      command: CLAUDE_NPM,
      text: "AoE installs it where the Daemon runs, then restarts the Agent.",
    },
    {
      label: "host, installs allowed",
      detail: incompatible(),
      answer: info(allowed),
      eyebrow: "Adapter out of date",
      steps: ["Installs from the Web dashboard are allowed", "Update Claude"],
      stepOneDone: true,
      buttons: ["Update & restart", "Copy update command", "Check again"],
      command: CLAUDE_NPM,
      text: "AoE installs it where the Daemon runs, then restarts the Agent.",
    },
    {
      label: "Sandbox, installs off",
      detail: incompatible(),
      answer: info(sandbox),
      eyebrow: "Adapter out of date",
      steps: ["Allow installs from the Web dashboard", "Update Claude in this sandbox"],
      stepOneDone: false,
      buttons: ["Update & restart", "Copy update command", "Check again"],
      locked: true,
      command: IN_CONTAINER,
      text: "AoE installs it in this Session's container, then restarts the Agent.",
    },
    {
      label: "Sandbox, installs allowed",
      detail: incompatible(),
      answer: info({ ...sandbox, ...allowed }),
      eyebrow: "Adapter out of date",
      steps: ["Installs from the Web dashboard are allowed", "Update Claude in this sandbox"],
      stepOneDone: true,
      buttons: ["Update & restart", "Copy update command", "Check again"],
      command: IN_CONTAINER,
      text: "AoE installs it in this Session's container, then restarts the Agent.",
    },
    {
      label: "host, adapter npm can't install",
      detail: incompatible(false, OPENCODE),
      answer: opencode,
      eyebrow: "Adapter out of date",
      steps: ["Run this where the Daemon runs", "Click Check again"],
      buttons: ["Check again", "Copy update command"],
      command: OPENCODE_COMMAND,
    },
    {
      label: "Sandbox, adapter npm can't install",
      detail: incompatible(false, OPENCODE),
      answer: { ...opencode, sandboxed: true },
      eyebrow: "Adapter out of date",
      steps: ["Run this inside this Session's container", "Click Check again"],
      buttons: ["Check again", "Copy update command"],
      command: OPENCODE_COMMAND,
    },
    {
      label: "read-only",
      detail: incompatible(),
      answer: info({ install_blocked: "read_only" }),
      eyebrow: "Adapter out of date",
      steps: ["Run this where the Daemon runs", "Restart the agent from the TUI"],
      buttons: [],
      command: CLAUDE_NPM,
      text: "This dashboard is read-only",
    },
    {
      label: "CityHall, Sandbox",
      detail: incompatible(),
      answer: info({ ...sandbox, install_blocked: "cityhall" }),
      eyebrow: "Adapter out of date",
      steps: ["Run this where the Daemon runs", "Restart the agent from the TUI"],
      buttons: [],
      command: IN_CONTAINER,
      text: "A CityHall dashboard can't restart the agent.",
    },
    {
      label: "protocol, adapter older",
      detail: ADAPTER_OLDER,
      answer: info(allowed),
      eyebrow: "Adapter not supported",
      steps: ["Update the adapter on the Daemon's machine", "Click Check again"],
      buttons: ["Check again"],
      command: null,
      text: "Install a version that speaks ACP protocol 2; this one speaks 1.",
    },
    {
      // Check again would restart it against the same AoE.
      label: "protocol, adapter newer",
      detail: ADAPTER_NEWER,
      answer: info(allowed),
      eyebrow: "Adapter not supported",
      steps: ["Update AoE on the Daemon's machine", "Then restart the Daemon"],
      buttons: ["Copy update command"],
      command: null,
      text: "This AoE speaks ACP protocol 1, and the adapter speaks 2.",
    },
  ])("$label: the steps and buttons follow the state", async (c) => {
    const { getByTestId, queryByTestId, getByText } = await renderScreen(c.detail, c.answer);
    const screen = getByTestId("startup-error-screen");
    getByText(c.eyebrow);
    const titles = stepTitles(getByTestId);
    expect(titles).toEqual(c.steps);
    expectStepsNameRenderedButtons(screen, titles);
    expect(buttons(screen)).toEqual(c.buttons);
    if (c.stepOneDone !== undefined) {
      const stepOne = getByTestId("startup-error-step-1");
      expect(stepOne.hasAttribute("data-done")).toBe(c.stepOneDone);
      // Done, it is its title alone: no settings path, no note about the Daemon's user.
      if (c.stepOneDone) expect(stepOne.textContent).toBe("✓Installs from the Web dashboard are allowed");
    }
    const update = queryByTestId("startup-error-update-restart") as HTMLButtonElement | null;
    if (update) {
      expect(update.disabled).toBe(!!c.locked);
      const describedBy = update.getAttribute("aria-describedby");
      expect(describedBy ? document.getElementById(describedBy) : null).toBe(
        c.locked ? getByTestId("startup-error-allow-hint") : null,
      );
    }
    expect(queryByTestId("startup-error-install-command")?.textContent ?? null).toBe(c.command);
    if (c.locked) {
      expect(getByTestId("startup-error-step-1").textContent).toContain(
        'Turn on TUI › Settings › Global › Acp › Advanced › "Let the Web dashboard install Agents". The install runs npm install as the Daemon\'s user.',
      );
    }
    if (c.text) expect(screen.textContent).toContain(c.text);
    for (const banned of ["Docker", "terminal app", "helper", "paused", "from the browser"]) {
      expect(screen.textContent).not.toContain(banned);
    }
  });

  it.each([
    ["focus", () => window.dispatchEvent(new Event("focus"))],
    [
      "visibilitychange",
      () => {
        Object.defineProperty(document, "visibilityState", { configurable: true, value: "visible" });
        document.dispatchEvent(new Event("visibilitychange"));
      },
    ],
  ])("re-reads install-info on %s, so a setting turned on in the TUI unlocks Update", async (_label, fire) => {
    const { getByTestId } = await renderScreen(incompatible(), info());
    expect((getByTestId("startup-error-update-restart") as HTMLButtonElement).disabled).toBe(true);
    fetchAgentInstallInfo.mockResolvedValue(info(allowed));
    act(fire);
    await waitFor(() =>
      expect((getByTestId("startup-error-update-restart") as HTMLButtonElement).disabled).toBe(false),
    );
    expect(getByTestId("startup-error-step-1").hasAttribute("data-done")).toBe(true);
    expect(fetchAgentInstallInfo).toHaveBeenCalledTimes(2);
  });

  it("an older install-info read that lands last does not overwrite the newer one", async () => {
    const { getByTestId } = await renderScreen(incompatible(), info());
    let resolveOlder: (v: AgentInstallInfo) => void = () => {};
    let resolveNewer: (v: AgentInstallInfo) => void = () => {};
    fetchAgentInstallInfo
      .mockReturnValueOnce(new Promise((r) => (resolveOlder = r)))
      .mockReturnValueOnce(new Promise((r) => (resolveNewer = r)));
    act(() => {
      window.dispatchEvent(new Event("focus"));
      window.dispatchEvent(new Event("focus"));
    });
    expect(fetchAgentInstallInfo).toHaveBeenCalledTimes(3);
    const update = getByTestId("startup-error-update-restart") as HTMLButtonElement;
    await act(async () => resolveNewer(info(allowed)));
    expect(update.disabled).toBe(false);
    await act(async () => resolveOlder(info()));
    expect(update.disabled).toBe(false);
  });

  it.each([
    ["ok", { ok: true, status: 200, json: () => Promise.resolve({}) }, "Checking again."],
    ["failed", { ok: false, status: 500, text: () => Promise.resolve("boom") }, "Check again failed"],
  ])("Check again POSTs to /acp/spawn and reports the outcome: %s", async (_label, response, line) => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(response));
    const { getByTestId } = await renderScreen(incompatible());
    fireEvent.click(getByTestId("startup-error-restart"));
    spawnCall();
    const screen = getByTestId("startup-error-screen");
    await waitFor(() => expect(screen.textContent).toContain(line));
    expectValidatedText(screen);
  });

  it.each([
    ["Sandbox", info({ ...sandbox, ...allowed }), "Updating inside the container"],
    ["host", info(allowed), "Updating Claude"],
  ])("installing, %s: only the update shows and every action waits", async (_label, answer, title) => {
    installAcpAgent.mockReturnValue(new Promise(() => {}));
    const { getByTestId, queryByTestId } = await renderScreen(incompatible(), answer, {
      recreateContainer: { block: null, title: "api-server" },
    });
    expect(queryByTestId("startup-error-fallback")).not.toBeNull();
    fireEvent.click(getByTestId("startup-error-update-restart"));
    await waitFor(() => expect(getByTestId("startup-error-update-restart").textContent).toBe("Updating…"));
    expect(stepTitles(getByTestId)).toEqual(["Installs from the Web dashboard are allowed", title]);
    expect(getByTestId("startup-error-step-2").textContent).toBe(`2${title}Claude restarts when it's done.`);
    expect(queryByTestId("startup-error-fallback")).toBeNull();
    expect(queryByTestId("startup-error-install-command")).toBeNull();
    const ids = ["startup-error-update-restart", "startup-error-restart"];
    if (answer.sandboxed) ids.push("startup-error-recreate-container");
    for (const id of ids) expect((getByTestId(id) as HTMLButtonElement).disabled, id).toBe(true);
  });

  it("a successful install respawns and reports Sessions queued for recovery", async () => {
    installAcpAgent.mockResolvedValue(installOk(3));
    const { getByTestId, container } = await renderScreen(incompatible(), info(allowed));
    fireEvent.click(getByTestId("startup-error-update-restart"));
    expect(installAcpAgent).toHaveBeenCalledWith("s1");
    await waitFor(spawnCall);
    await waitFor(() => expect(container.textContent).toContain("3 other Sessions"));
  });

  it.each<[string, AgentInstallInfo, () => void, string, string, string | null]>([
    [
      "npm exits non-zero in a Sandbox",
      info({ ...sandbox, ...allowed }),
      () =>
        installAcpAgent.mockResolvedValue({
          ...installOk(),
          success: false,
          exit_code: 243,
          stderr: "npm ERR! EACCES",
        }),
      "Claude couldn't be updated in this sandbox",
      "npm exited with code 243",
      "added 1 package\nnpm ERR! EACCES",
    ],
    [
      "npm exits non-zero on the host",
      info(allowed),
      () => installAcpAgent.mockResolvedValue({ ...installOk(), success: false, exit_code: 1, stdout: "npm ERR! 404" }),
      "Claude couldn't be updated",
      "npm exited with code 1",
      "npm ERR! 404",
    ],
    [
      "npm is killed, so there's no code",
      info(allowed),
      () => installAcpAgent.mockResolvedValue({ ...installOk(), success: false, exit_code: null, stdout: "" }),
      "Claude couldn't be updated",
      "npm stopped before it exited",
      null,
    ],
    [
      "the Daemon refuses the request",
      info({ ...sandbox, ...allowed }),
      () => installAcpAgent.mockRejectedValue(new InstallAgentError("npm is not on PATH", "npm_missing")),
      "Claude couldn't be updated in this sandbox",
      "npm isn't on the Daemon's PATH. Restart aoe serve from a shell where `which npm` works, or run the install command yourself.",
      null,
    ],
    [
      "npm fails to start",
      info(allowed),
      () => installAcpAgent.mockRejectedValue(new InstallAgentError("failed to run npm: EACCES", "npm_start_failed")),
      "Claude couldn't be updated",
      "failed to run npm: EACCES",
      null,
    ],
  ])(
    "update failed, %s: its own card, with Try again and the command",
    async (_l, answer, fail, headline, line, output) => {
      fail();
      const { getByTestId, getByRole, getByText, queryByTestId, queryByText } = await renderScreen(
        incompatible(),
        answer,
      );
      fireEvent.click(getByTestId("startup-error-update-restart"));
      await waitFor(() => expect(getByRole("heading").textContent).toBe(headline));
      const screen = getByTestId("startup-error-screen");
      getByText("Update failed");
      expect(queryByTestId("startup-error-steps")).toBeNull();
      expect(getByTestId("startup-error-version").textContent).toBe(line);
      expect(queryByTestId("adapter-install-error")).toBeNull();
      expect(buttons(screen)).toEqual(["Try again", "Copy update command", "Check again"]);
      expectStepsNameRenderedButtons(screen, []);
      expect(getByTestId("startup-error-fallback").textContent).toContain(
        "Try again, or run this where the Daemon runs, then Check again:",
      );
      expect(getByTestId("startup-error-install-command").textContent).toBe(
        answer.sandboxed ? IN_CONTAINER : CLAUDE_NPM,
      );

      // npm's output is under Details, not under the buttons.
      expect(queryByTestId("startup-error-install-output")?.textContent ?? null).toBe(output);
      if (output) expect(getByTestId("startup-error-details-body").textContent).toContain(output);
      expectValidatedText(screen);
      expect(fetch).not.toHaveBeenCalled();

      // Try again runs the install again, and the card gives way to the update while it does.
      installAcpAgent.mockReset().mockReturnValue(new Promise(() => {}));
      fireEvent.click(getByTestId("startup-error-update-restart"));
      expect(installAcpAgent).toHaveBeenCalledTimes(1);
      await waitFor(() => expect(getByTestId("startup-error-update-restart").textContent).toBe("Updating…"));
      expect(queryByText("Update failed")).toBeNull();
    },
  );

  /** Fails the install with npm's exit code 1, then lets install-info answer `next` on the next focus. */
  async function failThenRefresh(answer: AgentInstallInfo, next: AgentInstallInfo) {
    installAcpAgent.mockResolvedValue({ ...installOk(), success: false, exit_code: 1, stdout: "npm ERR! 404" });
    const view = await renderScreen(incompatible(), answer);
    fireEvent.click(view.getByTestId("startup-error-update-restart"));
    await waitFor(() => view.getByText("Update failed"));
    fetchAgentInstallInfo.mockResolvedValue(next);
    act(() => {
      window.dispatchEvent(new Event("focus"));
    });
    return view;
  }

  it("an npm failure, then install-info reports the container stopped: the stopped-container steps replace the card", async () => {
    const view = await failThenRefresh(
      info({ ...sandbox, ...allowed }),
      info({ ...sandbox, install_allowed: false, install_blocked: "container_not_running" }),
    );
    const { getByTestId, findByTestId, queryByTestId, queryByText, getByRole } = view;
    await findByTestId("startup-error-container-down");
    const screen = getByTestId("startup-error-screen");
    expect(queryByText("Update failed")).toBeNull();
    expect(getByRole("heading").textContent).toBe("Claude needs an update in this sandbox");
    expect(buttons(screen)).toEqual(["Start the container", "Copy update command"]);
    expect(stepTitles(getByTestId)).toEqual(["Click Start the container", "Then update the adapter"]);
    expectStepsNameRenderedButtons(screen, stepTitles(getByTestId));
    // The earlier npm failure doesn't sit under Start the container.
    expect(queryByTestId("adapter-install-error")).toBeNull();
    expect(screen.textContent).not.toContain("npm ERR! 404");
    expect(screen.textContent).not.toContain("Try again");
  });

  it("an npm failure, then installs turned off: Try again is disabled and described by the line saying to allow installs", async () => {
    const view = await failThenRefresh(info(allowed), info());
    const { getByTestId, getByText, queryByTestId } = view;
    const update = getByTestId("startup-error-update-restart") as HTMLButtonElement;
    await waitFor(() => expect(update.disabled).toBe(true));
    const screen = getByTestId("startup-error-screen");
    getByText("Update failed");
    expect(update.textContent).toBe("Try again");
    expect(buttons(screen)).toEqual(["Try again", "Copy update command", "Check again"]);
    const stepOne = getByTestId("startup-error-step-1");
    expect(stepOne.textContent).toContain(
      'Allow installs from the Web dashboardTurn on TUI › Settings › Global › Acp › Advanced › "Let the Web dashboard install Agents".',
    );
    const describedBy = update.getAttribute("aria-describedby");
    expect(describedBy ? document.getElementById(describedBy) : null).toBe(getByTestId("startup-error-allow-hint"));
    // npm's failure stays on the version line and its output under Details, apart from the action's description.
    expect(getByTestId("startup-error-version").textContent).toBe("npm exited with code 1");
    expect(stepOne.textContent).not.toContain("exited");
    expect(getByTestId("startup-error-install-command").textContent).toBe(CLAUDE_NPM);
    openDetails(getByTestId);
    expect(queryByTestId("startup-error-install-output")?.textContent).toBe("npm ERR! 404");
    expectValidatedText(screen);
  });

  it("container not running: its own steps, then Update returns once the container runs", async () => {
    installAcpAgent.mockRejectedValue(new InstallAgentError("container is not running", "container_not_running"));
    const view = await renderScreen(incompatible(), info({ ...sandbox, ...allowed }));
    const { getByTestId, findByTestId, queryByTestId } = view;
    fireEvent.click(getByTestId("startup-error-update-restart"));
    expect((await findByTestId("startup-error-container-down")).textContent).toContain(
      "This Session's container isn't running",
    );
    const screen = getByTestId("startup-error-screen");
    expect(buttons(screen)).toEqual(["Start the container", "Copy update command"]);
    expect(stepTitles(getByTestId)).toEqual(["Click Start the container", "Then update the adapter"]);
    expectStepsNameRenderedButtons(screen, stepTitles(getByTestId));
    expect(queryByTestId("adapter-install-error")).toBeNull();

    fireEvent.click(getByTestId("startup-error-start-container"));
    spawnCall();
    // The started container runs the adapter, which fails the version check again.
    view.rerender(<AdapterCard detail={incompatible()} sessionId="s1" />);
    await waitFor(() => expect(buttons(screen)).toEqual(["Update & restart", "Copy update command", "Check again"]));
    expect(queryByTestId("startup-error-container-down")).toBeNull();
    expect(queryByTestId("startup-error-fails-again")).toBeNull();
    expect(queryByTestId("adapter-install-error")).toBeNull();
  });

  // install-info names the stopped container before the install setting, so installs off still start it first.
  it.each([
    ["installs allowed", info({ ...sandbox, ...allowed }), "true"],
    ["installs off", info({ ...sandbox }), null],
  ])(
    "a stopped container reported by install-info gets its steps before any click, %s",
    async (_label, started, done) => {
      const stopped = info({ ...sandbox, install_allowed: false, install_blocked: "container_not_running" });
      const view = await renderScreen(incompatible(), stopped);
      const { getByTestId, queryByTestId } = view;
      const screen = getByTestId("startup-error-screen");
      expect(getByTestId("startup-error-container-down").textContent).toContain(
        "This Session's container isn't running",
      );
      expect(buttons(screen)).toEqual(["Start the container", "Copy update command"]);
      expect(stepTitles(getByTestId)).toEqual(["Click Start the container", "Then update the adapter"]);

      fireEvent.click(getByTestId("startup-error-start-container"));
      spawnCall();
      fetchAgentInstallInfo.mockResolvedValue(started);
      view.rerender(<AdapterCard detail={incompatible()} sessionId="s1" />);
      await waitFor(() => expect(buttons(screen)).toEqual(["Update & restart", "Copy update command", "Check again"]));
      expect(queryByTestId("startup-error-container-down")).toBeNull();
      expect(getByTestId("startup-error-step-1").getAttribute("data-done")).toBe(done);
    },
  );

  it("a stopped container: Check again starts it before a manual step or an older adapter's update", async () => {
    const stopped = { ...sandbox, install_allowed: false, install_blocked: "container_not_running" } as const;
    const cases: [string, IncompatibleAgentDetail, AgentInstallInfo, string[], string[]][] = [
      [
        // Its command runs inside the container, so Check again starts that first.
        "manual-only",
        incompatible(false, OPENCODE),
        { ...opencode, ...stopped, container_install_command: null },
        ["Click Check again to start the container", "Run this inside this Session's container"],
        ["Check again", "Copy update command"],
      ],
      [
        "older adapter",
        ADAPTER_OLDER,
        info(stopped),
        ["Click Check again to start the container", "Update the adapter inside this Session's container"],
        ["Check again"],
      ],
    ];
    for (const [label, detail, answer, steps, shown] of cases) {
      const { getByTestId, queryByTestId } = await renderScreen(detail, answer);
      const screen = getByTestId("startup-error-screen");
      expect(queryByTestId("startup-error-container-down"), label).toBeNull();
      expect(buttons(screen), label).toEqual(shown);
      const titles = stepTitles(getByTestId);
      expect(titles, label).toEqual(steps);
      expectStepsNameRenderedButtons(screen, titles);
      if (label === "manual-only") {
        expect(getByTestId("startup-error-install-command").textContent).toContain(OPENCODE_COMMAND);
      } else {
        expect(getByTestId("startup-error-step-2").textContent).toContain("Once it's running, install a version");
        expect(getByTestId("startup-error-step-3").textContent).toContain("Click Check again");
      }
      cleanup();
    }
  });

  it("offers Recreate container in every state of a sandboxed Session the dashboard may recreate", async () => {
    const title = { recreateContainer: { block: null, title: "api-server" } };
    const stopped = { ...sandbox, install_allowed: false, install_blocked: "container_not_running" } as const;
    const proxy: IncompatibleAgentDetail = { kind: "invalid_proxy_hello", reason: "bad hello" };
    const cases: [string, IncompatibleAgentDetail, AgentInstallInfo | null, typeof title | object, string[]][] = [
      [
        "web install",
        incompatible(),
        info({ ...sandbox, ...allowed }),
        title,
        ["Update & restart", "Copy update command", "Check again", "Recreate container"],
      ],
      [
        "installs off",
        incompatible(),
        info(sandbox),
        title,
        ["Update & restart", "Copy update command", "Check again", "Recreate container"],
      ],
      [
        "stopped container",
        incompatible(),
        info(stopped),
        title,
        ["Start the container", "Copy update command", "Recreate container"],
      ],
      [
        "manual only",
        incompatible(false, OPENCODE),
        { ...opencode, ...sandbox, container_install_command: null },
        title,
        ["Check again", "Copy update command", "Recreate container"],
      ],
      ["protocol", ADAPTER_OLDER, info(sandbox), title, ["Check again", "Recreate container"]],
      ["proxy hello", proxy, info(sandbox), title, ["Check again", "Recreate container"]],
      // install-info outranks the Session list's flag.
      [
        "install-info says sandboxed",
        ADAPTER_OLDER,
        info(sandbox),
        { ...title, isSandboxed: false },
        ["Check again", "Recreate container"],
      ],
      ["install-info says host", ADAPTER_OLDER, info(), { ...title, isSandboxed: true }, ["Check again"]],
      ["not eligible", ADAPTER_OLDER, info(sandbox), {}, ["Check again"]],
      [
        "blocked",
        ADAPTER_OLDER,
        info(sandbox),
        { recreateContainer: { block: "trashed", title: "api-server" } },
        ["Check again"],
      ],
      ["before install-info answers", ADAPTER_OLDER, null, { ...title, isSandboxed: true }, ["Check again"]],
      ["read-only", ADAPTER_OLDER, info({ ...sandbox, install_blocked: "read_only" }), title, []],
      ["CityHall", ADAPTER_OLDER, info({ ...sandbox, install_blocked: "cityhall" }), title, []],
    ];
    for (const [label, detail, answer, props, expected] of cases) {
      const { getByTestId } = await renderScreen(detail, answer, props);
      expect(buttons(getByTestId("startup-error-screen")), label).toEqual(expected);
      cleanup();
    }
  });

  it.each([
    ["offered", info(sandbox), { recreateContainer: { block: null, title: "api-server" } }, true],
    ["not eligible", info(sandbox), {}, false],
    ["blocked", info(sandbox), { recreateContainer: { block: "trashed", title: "api-server" } }, false],
    [
      "read-only",
      info({ ...sandbox, install_blocked: "read_only" }),
      { recreateContainer: { block: null, title: "api-server" } },
      false,
    ],
  ] as const)(
    "Details describes Recreate container only where it's offered: %s",
    async (_label, answer, props, shown) => {
      const { getByTestId } = await renderScreen(incompatible(), answer, props);
      openDetails(getByTestId);
      const text = getByTestId("startup-error-details-body").textContent ?? "";
      expect(text).toContain("keeps the image it started with");
      expect(text.includes("Recreate container restarts this Session on the current image")).toBe(shown);
    },
  );

  it("Recreate container opens the Session menu's confirmation, and Cancel sends nothing", async () => {
    const { getByTestId, findByRole, queryByRole } = await renderScreen(incompatible(), info(sandbox), {
      recreateContainer: { block: null, title: "api-server" },
    });
    fireEvent.click(getByTestId("startup-error-recreate-container"));
    const dialog = await findByRole("dialog", { name: "Recreate container" });
    expect(dialog.textContent).toContain("api-server");
    fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(queryByRole("dialog")).toBeNull());
    expect(recreateSessionContainer).not.toHaveBeenCalled();
  });

  it("fails again: a version failure after the install says it changed nothing", async () => {
    installAcpAgent.mockResolvedValue(installOk());
    const view = await renderScreen(incompatible(), info({ ...sandbox, ...allowed }));
    fireEvent.click(view.getByTestId("startup-error-update-restart"));
    await waitFor(spawnCall);
    expect(view.queryByTestId("startup-error-fails-again")).toBeNull();
    view.rerender(<AdapterCard detail={incompatible()} sessionId="s1" />);
    expect(view.getByTestId("startup-error-fails-again").textContent).toContain(
      "the install didn't change the version it reports",
    );
    expect(view.getByTestId("startup-error-install-command").textContent).toBe(IN_CONTAINER);
  });

  it("fails again as a newer adapter: the banner sends the update to AoE", async () => {
    installAcpAgent.mockResolvedValue(installOk());
    const view = await renderScreen(incompatible(), info({ ...sandbox, ...allowed }));
    fireEvent.click(view.getByTestId("startup-error-update-restart"));
    await waitFor(spawnCall);
    view.rerender(<AdapterCard detail={ADAPTER_NEWER} sessionId="s1" />);
    const banner = view.getByTestId("startup-error-fails-again").textContent;
    expect(banner).toContain("newer than this AoE, so AoE needs updating");
    expect(banner).not.toContain("Check again");
    expect(stepTitles(view.getByTestId)[0]).toBe("Update AoE on the Daemon's machine");
  });

  it.each([
    [false, "Host, where the Daemon runs"],
    [true, "This Session's container"],
  ])("Details (sandboxed=%s) starts closed, then holds the rationale and the Where row", async (sandboxed, where) => {
    const { getByTestId, queryByTestId } = await renderScreen(
      incompatible(),
      info(sandboxed ? sandbox : {}),
      {},
      { closed: true },
    );
    const toggle = getByTestId("startup-error-details");
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    // Neutral: the card's red border already marks the error.
    expect(toggle.parentElement!.className).toContain("border-surface-700");
    expect(toggle.parentElement!.className).not.toContain("status-error");
    expect(queryByTestId("startup-error-details-body")).toBeNull();
    fireEvent.click(toggle);
    const body = getByTestId("startup-error-details-body").textContent ?? "";
    expect(body).toContain("memory_recall");
    expect(body).toContain(`Where${where}`);
    expect(body).toContain("initialize handshake");
    expect(body.includes("fixes new Sessions only")).toBe(sandboxed);
    // The dashboard can pull the image, so the TUI isn't needed. Step 1 names the TUI setting, so leave the steps out.
    const rationale = getByTestId("startup-error-details-body").cloneNode(true) as HTMLElement;
    rationale.querySelector('[data-testid="startup-error-steps"]')?.remove();
    expect(
      body.includes(
        'the dashboard\'s "Sandbox image update available" banner offers Update now to pull it, or shows the command to run.',
      ),
    ).toBe(sandboxed);
    expect(rationale.textContent).not.toContain("TUI");
  });

  it.each<[string, IncompatibleAgentDetail, AgentInstallInfo]>([
    ["install off", incompatible(), info()],
    ["installs allowed", incompatible(), info(allowed)],
    ["sandboxed", incompatible(), info({ ...sandbox, ...allowed })],
    ["not npm-installable", { ...incompatible(false, OPENCODE), package_name: "opencode-acp" }, opencode],
    ["protocol, adapter older", ADAPTER_OLDER, info()],
    ["protocol, adapter newer", ADAPTER_NEWER, info()],
    ["proxy hello", { kind: "invalid_proxy_hello", reason: "bad version" }, info()],
  ])("keeps every line on a validated text colour: %s", async (_label, detail, answer) => {
    const { getByTestId } = await renderScreen(detail, answer);
    openDetails(getByTestId);
    const screen = getByTestId("startup-error-screen");
    expectValidatedText(screen);
    expect(screen.querySelectorAll(".text-text-secondary").length).toBeGreaterThan(0);
  });
});

describe("which side a protocol mismatch updates", () => {
  it.each<[string, unknown, string]>([
    ["the Daemon's command for its install", { update_command: "brew upgrade aoe" }, "brew upgrade aoe"],
    ["aoe update when it names none", {}, "aoe update"],
    ["aoe update when the Daemon doesn't answer", null, "aoe update"],
  ])("a newer adapter shows how to update AoE: %s", async (_label, status, command) => {
    fetchUpdateStatus.mockResolvedValue(status);
    const { findByTestId, getByTestId } = await renderScreen(ADAPTER_NEWER);
    expect((await findByTestId("startup-error-aoe-update-command")).textContent).toBe(command);
    expect(getByTestId("startup-error-restart-command").textContent).toBe("aoe serve --restart");
    expect(buttons(getByTestId("startup-error-screen"))).not.toContain("Check again");
  });

  // The Daemon's whole answer while update checks are off: no detected install, and `aoe update`, which then
  // finds nothing to do.
  const checksOff = (current_version: string) => ({
    update_check_mode: "off",
    current_version,
    latest_version: null,
    update_available: false,
    release_url: null,
    error: null,
    dismissed_version: null,
    install_method: "unknown",
    update_command: "aoe update",
  });
  it.each<[string, string, string]>([
    ["checks off, stable", "1.26.0", "aoe update --channel stable"],
    ["checks off, nightly", "1.27.0-nightly.20261201", "aoe update --channel nightly"],
  ])("a newer adapter lists each install's own update: %s", async (label, version, script) => {
    fetchUpdateStatus.mockResolvedValue(checksOff(version));
    const { findByTestId, getByTestId, queryByTestId } = await renderScreen(ADAPTER_NEWER);
    const manual = await findByTestId("startup-error-aoe-update-manual");
    expect(
      ["release", "homebrew", "cargo", "nix"].map((m) => getByTestId(`startup-error-aoe-update-${m}`).textContent),
      label,
    ).toEqual([
      script,
      "brew upgrade aoe",
      "cargo install --git https://github.com/agent-of-empires/agent-of-empires aoe",
      "nix profile upgrade agent-of-empires",
    ]);
    expect(queryByTestId("startup-error-aoe-update-command"), label).toBeNull();
    expect(manual.textContent, label).toContain("Update checks are off");
    expect(getByTestId("startup-error-restart-command").textContent, label).toBe("aoe serve --restart");
  });

  it.each<[string, IncompatibleAgentDetail, string, string]>([
    ["a newer adapter's needs the Daemon restarted", ADAPTER_NEWER, "Daemon restarts", "doesn't need a restart"],
    ["an older adapter's needs none", ADAPTER_OLDER, "doesn't need a restart", "Daemon restarts"],
  ])("Details agree with the steps: %s", async (_label, detail, says, never) => {
    const { getByTestId } = await renderScreen(detail);
    openDetails(getByTestId);
    const recheck = getByTestId("startup-error-recheck").textContent;
    expect(recheck).toContain(says);
    expect(recheck).not.toContain(never);
  });

  it("an older adapter asks for no AoE update", async () => {
    const { queryByTestId } = await renderScreen(ADAPTER_OLDER);
    expect(fetchUpdateStatus).not.toHaveBeenCalled();
    expect(queryByTestId("startup-error-aoe-update-command")).toBeNull();
    expect(queryByTestId("startup-error-restart-command")).toBeNull();
  });
});

describe("Use Terminal view", () => {
  const mismatched: IncompatibleAgentDetail = {
    kind: "mismatched_agent_name",
    expected: "@agentclientprotocol/claude-agent-acp",
    received: "claude-wrapper",
    install_command: CLAUDE_NPM,
    auto_install: true,
  };
  it.each<[string, IncompatibleAgentDetail, AgentInstallInfo, string[]]>([
    ["a newer adapter: the only way on", ADAPTER_NEWER, info(), ["Use Terminal view", "Copy update command"]],
    ["an older adapter", ADAPTER_OLDER, info(), ["Use Terminal view", "Check again"]],
    // The dashboard may install it, so Update & restart leads and Terminal view waits behind Details.
    [
      "the wrong package",
      mismatched,
      info(allowed),
      ["Update & restart", "Copy update command", "Use Terminal view", "Check again"],
    ],
    [
      "an adapter AoE can't install",
      incompatible(false, OPENCODE),
      opencode,
      ["Use Terminal view", "Copy update command", "Check again"],
    ],
    // A sandboxed Session gets it too, as the startup error banner does (#5673 is the switch's own bug).
    ["sandboxed", ADAPTER_OLDER, info(sandbox), ["Use Terminal view", "Check again"]],
    ["an npm update", incompatible(), info(allowed), ["Update & restart", "Copy update command", "Check again"]],
    ["a read-only dashboard", ADAPTER_OLDER, info({ install_blocked: "read_only" }), []],
  ])("%s", async (_label, detail, answer, expected) => {
    const onSwitchToTerminal = vi.fn();
    const { getByTestId, queryByTestId } = await renderScreen(detail, answer, { onSwitchToTerminal });
    expect(buttons(getByTestId("startup-error-screen"))).toEqual(expected);
    const terminal = queryByTestId("startup-error-terminal");
    if (terminal) {
      fireEvent.click(terminal);
      expect(onSwitchToTerminal).toHaveBeenCalledTimes(1);
    }
  });

  it("isn't offered where the dashboard can't switch", async () => {
    const { getByTestId } = await renderScreen(ADAPTER_NEWER);
    expect(buttons(getByTestId("startup-error-screen"))).toEqual(["Copy update command"]);
  });
});

describe("an adapter AoE can't install", () => {
  it.each<[string, IncompatibleAgentDetail, AgentInstallInfo, string | null]>([
    [
      "says why there's no Update button",
      incompatible(false, OPENCODE),
      opencode,
      "AoE can't update this adapter for you. Run this on the Daemon's machine, then Check again.",
    ],
    [
      "inside a container",
      incompatible(false, OPENCODE),
      { ...opencode, ...sandbox, container_install_command: null },
      "AoE can't update this adapter for you. Run this inside this Session's container, then Check again.",
    ],
    ["not for an adapter AoE can install", incompatible(), info(allowed), null],
    ["not for an observer", incompatible(false, OPENCODE), { ...opencode, install_blocked: "read_only" }, null],
  ])("%s", async (_label, detail, answer, line) => {
    const { queryByTestId } = await renderScreen(detail, answer);
    expect(queryByTestId("startup-error-manual-why")?.textContent ?? null).toBe(line);
  });
});

describe("a protocol mismatch's install command", () => {
  const older = (install_command?: string): IncompatibleAgentDetail => ({
    kind: "unsupported_protocol_version",
    expected: "2",
    received: "1",
    ...(install_command === undefined ? {} : { install_command }),
  });
  it.each<[string, IncompatibleAgentDetail, AgentInstallInfo, string | null]>([
    ["the Daemon's, for an older adapter", older(CLAUDE_NPM), info(), CLAUDE_NPM],
    ["the container's, in a sandbox", older(CLAUDE_NPM), info(sandbox), IN_CONTAINER],
    ["none from a Daemon that sends none", older(), info(sandbox), null],
  ])("%s", async (_label, detail, answer, command) => {
    const { queryByTestId } = await renderScreen(detail, answer);
    expect(queryByTestId("startup-error-install-command")?.textContent ?? null).toBe(command);
  });
  const HOST = "Run this where the Daemon runs:";
  const CONTAINER = "Run this inside this Session's container:";
  const bare = { sandboxed: true, container_install_command: null } as const;
  // `answer` "loading" never resolves: the screen renders before install-info answers.
  it.each<[string, AgentInstallInfo | null | "loading", boolean, string, string]>([
    ["on the host", info(), false, HOST, CLAUDE_NPM],
    ["the container's exec command, run by the Daemon", info(sandbox), true, HOST, IN_CONTAINER],
    ["sandboxed without a container command", info(bare), true, CONTAINER, CLAUDE_NPM],
    ["sandboxed while install-info is loading", "loading", true, CONTAINER, CLAUDE_NPM],
    ["sandboxed when install-info doesn't answer", null, true, CONTAINER, CLAUDE_NPM],
  ])("says where it runs: %s", async (_label, answer, isSandboxed, where, command) => {
    const loading = async () => {
      fetchAgentInstallInfo.mockReturnValue(new Promise(() => {}));
      const rendered = render(<AdapterCard detail={older(CLAUDE_NPM)} sessionId="s1" isSandboxed={isSandboxed} />);
      await waitFor(() => expect(fetchAgentInstallInfo).toHaveBeenCalledWith("s1"));
      openDetails(rendered.getByTestId);
      return rendered;
    };
    const view =
      answer === "loading" ? await loading() : await renderScreen(older(CLAUDE_NPM), answer, { isSandboxed });
    expect(view.getByTestId("startup-error-install-where").textContent).toBe(where);
    expect(view.getByTestId("startup-error-install-command").textContent).toBe(command);
  });

  it("starts a stopped container before its command", async () => {
    const stopped = info({ ...sandbox, install_allowed: false, install_blocked: "container_not_running" });
    const { getByTestId } = await renderScreen(older(CLAUDE_NPM), stopped);
    expect(stepTitles(getByTestId)[0]).toBe("Click Check again to start the container");
    expect(getByTestId("startup-error-install-where").textContent).toBe(
      "Once it's running, run this where the Daemon runs:",
    );
    expect(getByTestId("startup-error-step-3").textContent).toContain("Click Check again");
  });
});

describe("on arrival", () => {
  const row = (getByTestId: (id: string) => HTMLElement) =>
    buttons(getByTestId("startup-error-screen")).filter((t) => t !== "Copy");

  it.each<[string, IncompatibleAgentDetail, () => AgentInstallInfo, string[], string]>([
    [
      "an adapter the web dashboard may update",
      incompatible(),
      () => info(allowed),
      ["Update & restart", "Copy update command"],
      CLAUDE_NPM,
    ],
    [
      "an adapter AoE can't update",
      incompatible(false, OPENCODE),
      () => opencode,
      ["Use Terminal view", "Copy update command"],
      OPENCODE_COMMAND,
    ],
    [
      "an adapter too old for this AoE's protocol",
      { ...ADAPTER_OLDER, install_command: CLAUDE_NPM },
      () => info(),
      ["Use Terminal view", "Copy update command"],
      CLAUDE_NPM,
    ],
  ])("shows two actions for %s, and the steps only behind Details", async (_label, detail, answer, shown, command) => {
    const view = await renderScreen(detail, answer(), { onSwitchToTerminal: vi.fn() }, { closed: true });
    expect(row(view.getByTestId)).toEqual(shown);
    expect(view.queryByTestId("startup-error-steps")).toBeNull();
    fireEvent.click(view.getByTestId("startup-error-copy-command"));
    await waitFor(() => expect(writeClipboard).toHaveBeenCalledWith(command));
    expect(view.getByTestId("startup-error-copy-command").textContent).toBe("Copied");
    openDetails(view.getByTestId);
    expect(view.getByTestId("startup-error-steps")).toBeTruthy();
  });

  it("copies the AoE update for an adapter newer than this AoE", async () => {
    fetchUpdateStatus.mockResolvedValue({ update_command: "brew upgrade aoe" });
    const view = await renderScreen(ADAPTER_NEWER, info(), { onSwitchToTerminal: vi.fn() }, { closed: true });
    await waitFor(() => expect(row(view.getByTestId)).toEqual(["Use Terminal view", "Copy update command"]));
    fireEvent.click(view.getByTestId("startup-error-copy-command"));
    await waitFor(() => expect(writeClipboard).toHaveBeenCalledWith("brew upgrade aoe"));
  });

  it("keeps Check again behind Details when the row is full, and says beside a disabled update why", async () => {
    const view = await renderScreen(incompatible(), info(), {}, { closed: true });
    const update = view.getByTestId("startup-error-update-restart") as HTMLButtonElement;
    expect(update.disabled).toBe(true);
    const hint = view.getByTestId("startup-error-allow-hint");
    expect(update.getAttribute("aria-describedby")).toBe(hint.id);
    expect(view.queryByTestId("startup-error-restart")).toBeNull();
    openDetails(view.getByTestId);
    expect(within(view.getByTestId("startup-error-more-actions")).getByText("Check again")).toBeTruthy();
  });
});

describe("AdapterCard across late answers and its own departure", () => {
  const copyButton = (view: ReturnType<typeof render>) => {
    if (!view.queryByTestId("startup-error-copy-command")) openDetails(view.getByTestId);
    return view.getByTestId("startup-error-copy-command");
  };

  it("keeps Copied with the command it copied when install-info then changes the command", async () => {
    let answerInfo: (answer: AgentInstallInfo) => void = () => {};
    fetchAgentInstallInfo.mockReturnValue(new Promise((resolve) => (answerInfo = resolve)));
    let finishWrite: (ok: boolean) => void = () => {};
    writeClipboard.mockImplementationOnce(() => new Promise((resolve) => (finishWrite = resolve)));
    const view = render(<AdapterCard detail={incompatible()} sessionId="s1" isSandboxed />);
    // Until install-info answers, a sandboxed Session's command is the hint run inside the container.
    fireEvent.click(copyButton(view));
    expect(writeClipboard).toHaveBeenLastCalledWith(CLAUDE_NPM);
    await act(async () => answerInfo(info(sandbox)));
    await waitFor(() => expect(view.getByRole("heading").textContent).toContain("Claude"));
    await act(async () => finishWrite(true));
    expect(copyButton(view).textContent, "the clipboard holds the earlier command").toBe("Copy update command");
    fireEvent.click(copyButton(view));
    expect(writeClipboard).toHaveBeenLastCalledWith(IN_CONTAINER);
    await waitFor(() => expect(copyButton(view).textContent).toBe("Copied"));
  });

  it("returns focus from Recreate's dialog to Details when a late update answer moved Recreate there", async () => {
    let answerUpdate: (status: unknown) => void = () => {};
    fetchUpdateStatus.mockReturnValue(new Promise((resolve) => (answerUpdate = resolve)));
    const view = await renderScreen(
      ADAPTER_NEWER,
      info(sandbox),
      { recreateContainer: { block: null, title: "api-server" }, onSwitchToTerminal: () => {} },
      { closed: true },
    );
    fireEvent.click(view.getByRole("button", { name: "Recreate container" }));
    const dialog = await view.findByRole("dialog");
    await act(async () =>
      answerUpdate({ update_command: "aoe update", update_check_mode: "notify", current_version: "1.0.0" }),
    );
    await waitFor(() => expect(view.getByTestId("startup-error-copy-command")).toBeTruthy());
    expect(view.queryByTestId("startup-error-recreate-container"), "Recreate moved under closed Details").toBeNull();
    fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
    expect(document.activeElement).toBe(view.getByTestId("startup-error-details"));
  });

  it("hands focus on when it leaves while its Recreate dialog holds focus", async () => {
    const held = vi.fn();
    const view = await renderScreen(
      ADAPTER_NEWER,
      info(sandbox),
      { recreateContainer: { block: null, title: "api-server" }, onSwitchToTerminal: () => {}, onLeaveWithFocus: held },
      { closed: true },
    );
    // With the update status known, Recreate waits under Details.
    openDetails(view.getByTestId);
    fireEvent.click(view.getByTestId("startup-error-recreate-container"));
    const dialog = await view.findByRole("dialog");
    await waitFor(() => expect(dialog.contains(document.activeElement)).toBe(true));
    // Another Device's restart clears the refusal, which removes the card and its dialog.
    view.rerender(<></>);
    expect(held).toHaveBeenCalledTimes(1);
  });

  it("moves focus to Details when a late update answer moves the focused Recreate there", async () => {
    let answerUpdate: (status: unknown) => void = () => {};
    fetchUpdateStatus.mockReturnValue(new Promise((resolve) => (answerUpdate = resolve)));
    const view = await renderScreen(
      ADAPTER_NEWER,
      info(sandbox),
      { recreateContainer: { block: null, title: "api-server" }, onSwitchToTerminal: () => {} },
      { closed: true },
    );
    view.getByRole("button", { name: "Recreate container" }).focus();
    await act(async () =>
      answerUpdate({ update_command: "aoe update", update_check_mode: "notify", current_version: "1.0.0" }),
    );
    await waitFor(() => expect(view.getByTestId("startup-error-copy-command")).toBeTruthy());
    expect(view.queryByTestId("startup-error-recreate-container"), "Recreate moved under closed Details").toBeNull();
    expect(document.activeElement).toBe(view.getByTestId("startup-error-details"));
  });

  it("hands focus on when it leaves while holding it, and leaves focus elsewhere alone", async () => {
    const held = vi.fn();
    const view = await renderScreen(incompatible(), info(), { onLeaveWithFocus: held }, { closed: true });
    view.getByTestId("startup-error-details").focus();
    view.rerender(<></>);
    expect(held).toHaveBeenCalledTimes(1);
    cleanup();

    const elsewhere = vi.fn();
    const outside = document.createElement("button");
    document.body.append(outside);
    const other = await renderScreen(incompatible(), info(), { onLeaveWithFocus: elsewhere }, { closed: true });
    outside.focus();
    other.rerender(<></>);
    expect(elsewhere).not.toHaveBeenCalled();
    expect(document.activeElement).toBe(outside);
    outside.remove();
  });
});
