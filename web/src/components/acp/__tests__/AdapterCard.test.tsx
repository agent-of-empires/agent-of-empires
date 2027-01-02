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
  ...(await importOriginal<typeof import("../../../lib/api")>()),
  fetchAgentInstallInfo: (...args: unknown[]) => fetchAgentInstallInfo(...args),
  installAcpAgent: (...args: unknown[]) => installAcpAgent(...args),
  recreateSessionContainer: (...args: unknown[]) => recreateSessionContainer(...args),
  fetchUpdateStatus: (...args: unknown[]) => fetchUpdateStatus(...args),
}));

const CLAUDE_NPM = "npm install -g @agentclientprotocol/claude-agent-acp@latest";
const IN_CONTAINER = "podman exec aoe-sandbox-s1 npm install -g @agentclientprotocol/claude-agent-acp@latest";
const GEMINI_NPM = "npm install -g @google/gemini-cli";
const GEMINI_IN_CONTAINER = `podman exec aoe-sandbox-s1 ${GEMINI_NPM}`;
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
  install_refused: null,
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
const gemini = info({
  agent: "gemini",
  display_name: "Gemini",
  install_command: `${GEMINI_NPM}  (then \`gemini --acp\`)`,
});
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
  else await view.findByRole("button", { name: "Try again" });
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
  writeClipboard.mockClear();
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
      eyebrow: "Connector out of date",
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
      eyebrow: "Connector out of date",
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
      eyebrow: "Connector out of date",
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
      eyebrow: "Connector out of date",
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
      eyebrow: "Connector out of date",
      steps: ["Run this where the Daemon runs", "Click Check again"],
      buttons: ["Check again", "Copy update command"],
      command: OPENCODE_COMMAND,
    },
    {
      label: "Sandbox, adapter npm can't install",
      detail: incompatible(false, OPENCODE),
      answer: { ...opencode, sandboxed: true },
      eyebrow: "Connector out of date",
      steps: ["Run this inside this Session's container", "Click Check again"],
      buttons: ["Check again", "Copy update command"],
      command: OPENCODE_COMMAND,
    },
    {
      label: "read-only",
      detail: incompatible(),
      answer: info({ install_blocked: "read_only" }),
      eyebrow: "Connector out of date",
      steps: ["Run this where the Daemon runs", "Restart the agent from the TUI"],
      buttons: [],
      command: CLAUDE_NPM,
      text: "This dashboard is read-only",
    },
    {
      label: "CityHall, Sandbox",
      detail: incompatible(),
      answer: info({ ...sandbox, install_blocked: "cityhall" }),
      eyebrow: "Connector out of date",
      steps: ["Run this where the Daemon runs", "Restart the agent from the TUI"],
      buttons: [],
      command: IN_CONTAINER,
      text: "A CityHall dashboard can't restart the agent.",
    },
    {
      label: "protocol, adapter older",
      detail: ADAPTER_OLDER,
      answer: info(allowed),
      eyebrow: "Connector not supported",
      steps: ["Update the connector on the Daemon's machine", "Click Check again"],
      buttons: ["Check again"],
      command: null,
      text: "Install a version that speaks protocol 2; this one speaks 1.",
    },
    {
      // Check again would restart it against the same AoE.
      label: "protocol, adapter newer",
      detail: ADAPTER_NEWER,
      answer: info(allowed),
      eyebrow: "Connector not supported",
      steps: ["Update AoE on the Daemon's machine", "Then restart the Daemon"],
      buttons: ["Copy update command"],
      command: null,
      text: "This AoE speaks protocol 1, and the connector speaks 2.",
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
        "plugin adapter",
        incompatible(false, ""),
        info({ ...sandbox, install_command: null }),
        title,
        ["Update & restart", "Copy update command", "Check again", "Recreate container"],
      ],
      [
        "plugin adapter AoE has no command for",
        incompatible(false, ""),
        info({ install_command: null, npm_installable: false }),
        title,
        ["Check again"],
      ],
      [
        "refused plugin lock",
        incompatible(),
        info({
          ...sandbox,
          ...allowed,
          install_command: null,
          npm_installable: false,
          container_install_command: null,
          install_refused:
            "Plugin `acme.zeta`'s files are not the ones you approved. Run `aoe plugin update acme.zeta` where the Daemon runs.",
        }),
        title,
        ["Check again", "Recreate container"],
      ],
      [
        "refused on the host, with a saved command",
        incompatible(),
        info({ ...allowed, install_command: null, npm_installable: false, install_refused: "Plugin refused." }),
        title,
        ["Check again"],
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
      ["install-info failed", ADAPTER_OLDER, null, { ...title, isSandboxed: true }, ["Try again"]],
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
    { label: "older protocol", detail: ADAPTER_OLDER },
    {
      label: "saved rejected proxy hello",
      detail: {
        kind: "invalid_proxy_hello",
        reason: "saved proxy hello has an unsupported field",
      } satisfies IncompatibleAgentDetail,
    },
  ])("a current refused plugin lock outranks $label guidance", async ({ detail }) => {
    const refused =
      "Plugin `acme.zeta`'s files are not the ones you approved. Run `aoe plugin update acme.zeta` where the Daemon runs.";
    const { getByRole, getByTestId, queryByTestId, container } = await renderScreen(
      detail,
      info({ ...sandbox, npm_installable: false, container_install_command: null, install_refused: refused }),
      {},
      { closed: true },
    );
    expect(getByTestId("startup-error-version").textContent).toBe(refused);
    expect(queryByTestId("startup-error-details-body")).toBeNull();
    if (detail.kind === "invalid_proxy_hello") expect(container.textContent).not.toContain(detail.reason);
    openDetails(getByTestId);
    expect(stepTitles(getByTestId)).toEqual(["Fix what stops AoE updating this connector", "Click Check again"]);
    expect(getByTestId("startup-error-refused").textContent).toBe(refused);
    expect(container.textContent!.split(refused)).toHaveLength(2);
    expect(queryByTestId("startup-error-install-command")).toBeNull();
    const details = getByTestId("startup-error-details-body");
    expect(details.textContent).not.toContain("Refreshing the Sandbox image");
    if (detail.kind === "invalid_proxy_hello") expect(details.textContent).toContain(detail.reason);
    const checkAgain = getByRole("button", { name: "Check again" }) as HTMLButtonElement;
    expect(checkAgain.disabled).toBe(false);
    fireEvent.click(checkAgain);
    await waitFor(spawnCall);
    expect(installAcpAgent).not.toHaveBeenCalled();
  });

  it("a rejected host proxy hello keeps proxy guidance without copying a managed connector repair", async () => {
    const detail: IncompatibleAgentDetail = { kind: "invalid_proxy_hello", reason: "unsupported proxy capability" };
    const doctorCommand = "aoe acp doctor --fix --adapter @aoe:claude";
    const { getByTestId, queryByTestId, queryByRole, container } = await renderScreen(
      detail,
      info({ managed_by: "auto_install_off", install_blocked: "auto_install_off", doctor_command: doctorCommand }),
    );
    expect(getByTestId("startup-error-step-1").textContent).toContain(
      `The agent's proxy sent a hello this aoe build rejects: ${detail.reason}.`,
    );
    expect(buttons(getByTestId("startup-error-screen"))).toEqual(["Check again"]);
    expect(queryByTestId("startup-error-copy-command")).toBeNull();
    expect(queryByTestId("startup-error-doctor-command")).toBeNull();
    expect(queryByTestId("startup-error-install-command")).toBeNull();
    expect(queryByRole("button", { name: "Copy", exact: true })).toBeNull();
    expect(container.textContent).not.toContain(doctorCommand);
    expect(writeClipboard).not.toHaveBeenCalled();
  });

  it("a newer protocol still requires updating AoE before fixing a refused plugin lock", async () => {
    const refused = "Plugin `acme.zeta` needs approval. Run `aoe plugin update acme.zeta` where the Daemon runs.";
    const { getByTestId, queryByTestId } = await renderScreen(
      ADAPTER_NEWER,
      info({ ...sandbox, npm_installable: false, container_install_command: null, install_refused: refused }),
    );
    expect(getByTestId("startup-error-version").textContent).toBe("protocol 2 · this AoE speaks 1");
    expect(stepTitles(getByTestId)).toEqual(["Update AoE on the Daemon's machine", "Then restart the Daemon"]);
    expect(getByTestId("startup-error-aoe-update-command").textContent).toBe("aoe update");
    expect(queryByTestId("startup-error-refused")).toBeNull();
    expect(queryByTestId("startup-error-restart")).toBeNull();
    expect(installAcpAgent).not.toHaveBeenCalled();
    expect(fetch).not.toHaveBeenCalled();
  });

  it("does not offer the saved package for a sandboxed custom command with no install target", async () => {
    const { getByTestId, queryByTestId, container } = await renderScreen(
      incompatible(),
      info({ ...allowed, sandboxed: true, install_command: null, npm_installable: false }),
      { isSandboxed: true },
    );
    expect(buttons(getByTestId("startup-error-screen"))).toEqual(["Check again"]);
    expect(queryByTestId("startup-error-refused")).toBeNull();
    expect(queryByTestId("startup-error-install-command")).toBeNull();
    expect(container.textContent).not.toMatch(/Refreshing the Sandbox image|aoe acp doctor --fix/);
  });

  it("rechecks install policy after Check again fails without replacing the saved detail", async () => {
    const { container, getByTestId, queryByTestId } = await renderScreen(
      incompatible(),
      info({ ...sandbox, ...allowed }),
    );
    const refused = "Plugin `aoe.login`'s files are not the ones you approved.";
    vi.mocked(fetch).mockResolvedValueOnce(
      new Response(JSON.stringify({ error: "spawn_failed", message: refused }), { status: 400 }),
    );
    const answer = Promise.withResolvers<AgentInstallInfo | null>();
    fetchAgentInstallInfo.mockReturnValue(answer.promise);
    fireEvent.click(getByTestId("startup-error-restart"));
    await waitFor(() => expect(getByTestId("startup-error-policy").textContent).toContain("Checking"));
    expect(queryByTestId("startup-error-update-restart")).toBeNull();
    expect(queryByTestId("startup-error-copy-command")).toBeNull();
    expect(container.textContent).not.toContain("Refreshing the Sandbox image");
    await act(async () => {
      answer.resolve(
        info({ sandboxed: true, install_command: null, npm_installable: false, install_refused: refused }),
      );
    });
    expect(getByTestId("startup-error-refused").textContent).toBe(refused);
    expect(container.textContent!.split(refused)).toHaveLength(2);
    expect(queryByTestId("startup-error-update-restart")).toBeNull();
    expect(queryByTestId("startup-error-install-command")).toBeNull();
    expect(installAcpAgent).not.toHaveBeenCalled();
  });

  it.each([false, true])(
    "uses the fresh missing-connector result over saved proxy advice (sandbox: %s)",
    async (sandboxed) => {
      const detail: IncompatibleAgentDetail = { kind: "invalid_proxy_hello", reason: "saved hello rejection" };
      const restored = {
        ...gemini,
        install_command: null,
        install_refused: "Start the agent again to identify the connector.",
        npm_installable: false,
      };
      const view = await renderScreen(detail, restored);
      expect(view.getByTestId("startup-error-refused").textContent).toBe(restored.install_refused);
      expect(view.queryByTestId("startup-error-update-restart")).toBeNull();

      const answer = Promise.withResolvers<AgentInstallInfo>();
      fetchAgentInstallInfo.mockReturnValue(answer.promise);
      vi.mocked(fetch).mockResolvedValueOnce(new Response("binary `gemini` not found", { status: 500 }));
      fireEvent.click(view.getByRole("button", { name: "Check again" }));
      await waitFor(() => expect(fetchAgentInstallInfo).toHaveBeenCalledTimes(2));
      expect(view.queryByTestId("startup-error-copy-command")).toBeNull();
      expect(view.queryByTestId("startup-error-install-command")).toBeNull();
      await act(async () =>
        answer.resolve({
          ...gemini,
          ...allowed,
          sandboxed,
          container_install_command: sandboxed ? GEMINI_IN_CONTAINER : null,
          current_missing_connector: true,
        }),
      );

      expect(view.getByRole("heading").textContent).toBe(
        `Gemini's connector wasn't found${sandboxed ? " in this sandbox" : ""}`,
      );
      expect(view.queryByText("Agent proxy rejected")).toBeNull();
      expect(view.queryByText("Update the agent plugin or aoe")).toBeNull();
      expect(view.getByText("Earlier compatibility check:")).toBeTruthy();
      expect(view.getByTestId("startup-error-install-command").textContent).toBe(
        sandboxed ? GEMINI_IN_CONTAINER : GEMINI_NPM,
      );
      const install = view.getByRole("button", {
        name: sandboxed ? "Install in sandbox and retry" : "Install and retry",
      });
      installAcpAgent.mockResolvedValue({ ...installOk(), package: "@google/gemini-cli" });
      fireEvent.click(install);
      await waitFor(() => expect(fetch).toHaveBeenCalledTimes(2));
      expect(installAcpAgent).toHaveBeenCalledExactlyOnceWith("s1");
      spawnCall();
    },
  );

  it("refreshes the saved protocol card when a new startup failure leaves the old detail intact", async () => {
    const view = await renderScreen(ADAPTER_NEWER);
    expect(view.getByText("Update AoE on the Daemon's machine")).toBeTruthy();
    fetchAgentInstallInfo.mockResolvedValue(
      info({
        current_missing_connector: true,
        install_command: null,
        npm_installable: false,
        install_blocked: "managed",
        managed_by: "managed",
      }),
    );
    view.rerender(<AdapterCard detail={ADAPTER_NEWER} sessionId="s1" restartEpoch={1} />);
    await view.findByRole("heading", { name: "Claude's connector wasn't found" });
    expect(view.queryByText("Update AoE on the Daemon's machine")).toBeNull();
    expect(view.queryByRole("button", { name: "Install and retry" })).toBeNull();
    expect(view.getByRole("button", { name: "Retry" })).toBeTruthy();
  });

  it.each(["local", "external"])(
    "retries a sandbox install after a stale stopped-container refusal (%s launch)",
    async (launch) => {
      const running = info({ ...sandbox, ...allowed });
      const detail = incompatible();
      const view = await renderScreen(detail, running);
      installAcpAgent.mockRejectedValueOnce(new InstallAgentError("Container stopped", "container_not_running"));
      fireEvent.click(view.getByRole("button", { name: "Update & restart" }));
      const start = await view.findByRole("button", { name: "Start the container" });
      fetchAgentInstallInfo.mockResolvedValue({ ...running, current_missing_connector: true });
      if (launch === "local") {
        vi.mocked(fetch).mockResolvedValueOnce(new Response("binary `claude-agent-acp` not found", { status: 500 }));
        fireEvent.click(start);
      } else {
        view.rerender(<AdapterCard detail={detail} sessionId="s1" restartEpoch={1} />);
      }
      await view.findByRole("button", { name: "Install in sandbox and retry" });
      expect(view.queryByRole("button", { name: "Start the container" })).toBeNull();
    },
  );

  it("shows a newer Retry error even when missing-connector evidence remains valid", async () => {
    const view = await renderScreen(incompatible(), { ...gemini, ...allowed, current_missing_connector: true });
    vi.mocked(fetch).mockResolvedValueOnce(new Response("Agent capacity full", { status: 503 }));
    fireEvent.click(view.getByRole("button", { name: "Retry" }));
    await view.findByText(/Retry failed:.*Agent capacity full/);
    expect(view.getByRole("heading").textContent).toBe("Gemini's connector wasn't found");
  });

  describe.each([
    { label: "host", detail: incompatible(), isSandboxed: false },
    { label: "Sandbox", detail: incompatible(), isSandboxed: true },
    { label: "older protocol", detail: { ...ADAPTER_OLDER, install_command: CLAUDE_NPM }, isSandboxed: false },
    { label: "Sandbox older protocol", detail: { ...ADAPTER_OLDER, install_command: CLAUDE_NPM }, isSandboxed: true },
  ])("confirmed manual commands, $label", ({ detail, isSandboxed }) => {
    it("hides saved commands and Copy while install-info is pending, then shows the refusal", async () => {
      const answer = Promise.withResolvers<AgentInstallInfo | null>();
      fetchAgentInstallInfo.mockReturnValue(answer.promise);
      const { getByTestId, queryByTestId, queryByRole, container } = render(
        <AdapterCard detail={detail} sessionId="s1" isSandboxed={isSandboxed} />,
      );
      openDetails(getByTestId);
      expect(getByTestId("startup-error-policy").textContent).toContain("Checking");
      expect(queryByTestId("startup-error-update-restart")).toBeNull();
      expect(queryByTestId("startup-error-install-command")).toBeNull();
      expect(queryByTestId("startup-error-copy-command")).toBeNull();
      expect(queryByRole("button", { name: "Copy", exact: true })).toBeNull();
      expect(container.textContent).not.toContain("aoe acp doctor --fix");
      const refused = "The current connector target cannot be confirmed. Start a fresh Session.";
      await act(async () => {
        answer.resolve(info({ sandboxed: isSandboxed, install_command: null, install_refused: refused }));
      });
      expect(getByTestId("startup-error-refused").textContent).toBe(refused);
      expect(queryByTestId("startup-error-install-command")).toBeNull();
      expect(queryByTestId("startup-error-copy-command")).toBeNull();
      expect(queryByRole("button", { name: "Copy", exact: true })).toBeNull();
      expect(container.textContent).not.toContain(CLAUDE_NPM);
      expect(writeClipboard).not.toHaveBeenCalled();
    });

    it("does not expose a manual install or Copy after install-info rejects", async () => {
      const answer = Promise.withResolvers<AgentInstallInfo | null>();
      fetchAgentInstallInfo.mockReturnValue(answer.promise);
      const { getByTestId, queryByTestId, queryByRole, container } = render(
        <AdapterCard detail={detail} sessionId="s1" isSandboxed={isSandboxed} />,
      );
      openDetails(getByTestId);
      await act(async () => {
        answer.reject(new Error("Daemon unavailable"));
      });
      expect(getByTestId("startup-error-policy").textContent).toContain("couldn't check");
      expect(getByTestId("startup-error-reread").textContent).toBe("Try again");
      expect(queryByTestId("startup-error-update-restart")).toBeNull();
      expect(queryByTestId("startup-error-install-command")).toBeNull();
      expect(queryByTestId("startup-error-copy-command")).toBeNull();
      expect(queryByRole("button", { name: "Copy", exact: true })).toBeNull();
      expect(container.textContent).not.toContain(CLAUDE_NPM);
      expect(container.textContent).not.toContain("aoe acp doctor --fix");
      expect(writeClipboard).not.toHaveBeenCalled();
    });

    it("renders and copies only the command confirmed by current install-info", async () => {
      const command = "npm install -g @acme/current-connector@latest";
      const confirmed = isSandboxed ? `podman exec current-container ${command}` : command;
      const { getByTestId, getByRole, container } = await renderScreen(
        detail,
        info({
          sandboxed: isSandboxed,
          install_command: command,
          container_install_command: isSandboxed ? confirmed : null,
        }),
        { isSandboxed },
      );
      expect(getByTestId("startup-error-install-command").textContent).toBe(confirmed);
      expect(container.textContent).not.toContain(CLAUDE_NPM);
      fireEvent.click(getByTestId("startup-error-copy-command"));
      await waitFor(() => expect(writeClipboard).toHaveBeenLastCalledWith(confirmed));
      writeClipboard.mockClear();
      fireEvent.click(getByRole("button", { name: "Copy", exact: true }));
      await waitFor(() => expect(writeClipboard).toHaveBeenLastCalledWith(confirmed));
    });
  });

  it("drops a previous Session's command while the new install-info is pending and after a failed read", async () => {
    const detail = incompatible(false);
    const { getByTestId, queryByTestId, queryByRole, rerender, container } = await renderScreen(detail);
    expect(getByTestId("startup-error-install-command").textContent).toBe(CLAUDE_NPM);
    const answer = Promise.withResolvers<AgentInstallInfo | null>();
    fetchAgentInstallInfo.mockReturnValue(answer.promise);
    rerender(<AdapterCard detail={detail} sessionId="s2" />);
    expect(queryByTestId("startup-error-install-command")).toBeNull();
    expect(queryByTestId("startup-error-copy-command")).toBeNull();
    expect(queryByRole("button", { name: "Copy", exact: true })).toBeNull();
    await act(async () => {
      answer.resolve(null);
    });
    expect(container.textContent).toContain("couldn't check");
    expect(container.textContent).not.toContain(CLAUDE_NPM);
    expect(container.textContent).not.toContain("aoe acp doctor --fix");
    expect(queryByRole("button", { name: "Copy", exact: true })).toBeNull();
  });

  it("drops a previous failure's command while the new detail waits for confirmation", async () => {
    const { getByTestId, queryByTestId, rerender } = await renderScreen(incompatible(false));
    expect(getByTestId("startup-error-install-command").textContent).toBe(CLAUDE_NPM);
    fetchAgentInstallInfo.mockReturnValue(new Promise(() => {}));
    rerender(<AdapterCard detail={incompatible(false, OPENCODE)} sessionId="s1" />);
    expect(queryByTestId("startup-error-install-command")).toBeNull();
    expect(queryByTestId("startup-error-copy-command")).toBeNull();
  });

  it("withdraws a confirmed command during focus refresh and after that refresh rejects", async () => {
    const { getByTestId, queryByTestId, queryByRole, container } = await renderScreen(incompatible(false));
    expect(getByTestId("startup-error-install-command").textContent).toBe(CLAUDE_NPM);
    const answer = Promise.withResolvers<AgentInstallInfo | null>();
    fetchAgentInstallInfo.mockReturnValue(answer.promise);
    fireEvent.focus(window);
    expect(queryByTestId("startup-error-install-command")).toBeNull();
    expect(queryByTestId("startup-error-copy-command")).toBeNull();
    expect(queryByRole("button", { name: "Copy", exact: true })).toBeNull();
    await act(async () => {
      answer.reject(new Error("Daemon unavailable"));
    });
    expect(container.textContent).toContain("couldn't check");
    expect(container.textContent).not.toContain(CLAUDE_NPM);
    expect(queryByTestId("startup-error-copy-command")).toBeNull();
    expect(queryByRole("button", { name: "Copy", exact: true })).toBeNull();
  });

  it("keeps Update AoE and its Copy available when install-info fails", async () => {
    fetchAgentInstallInfo.mockRejectedValue(new Error("Daemon unavailable"));
    fetchUpdateStatus.mockResolvedValue({ update_command: "brew upgrade aoe" });
    const { getByTestId, queryByTestId } = render(<AdapterCard detail={ADAPTER_NEWER} sessionId="s1" />);
    openDetails(getByTestId);
    await waitFor(() => expect(getByTestId("startup-error-aoe-update-command").textContent).toBe("brew upgrade aoe"));
    expect(queryByTestId("startup-error-install-command")).toBeNull();
    fireEvent.click(getByTestId("startup-error-copy-command"));
    await waitFor(() => expect(writeClipboard).toHaveBeenLastCalledWith("brew upgrade aoe"));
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
