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
});

describe("which side a protocol mismatch updates", () => {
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
});

describe("a protocol mismatch's install command", () => {
  const older = (install_command?: string): IncompatibleAgentDetail => ({
    kind: "unsupported_protocol_version",
    expected: "2",
    received: "1",
    ...(install_command === undefined ? {} : { install_command }),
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
