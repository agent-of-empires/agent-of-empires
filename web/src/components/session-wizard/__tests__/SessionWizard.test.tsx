// @vitest-environment jsdom
import type { ComponentProps } from "react";
import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";
import { act, cleanup, fireEvent, screen, waitFor } from "@testing-library/react";

import { SessionWizard, type WizardPrefill } from "../SessionWizard";
import { passAnswerDelay } from "./answerDelay";
import { keepFolded, renderUnfolded as render, unfoldOnRender } from "./renderUnfolded";
import { initialData } from "../wizardReducer";
import {
  fetchProfileAgents,
  fetchCreateOrigin,
  fetchCreateProgress,
  fetchDockerStatus,
  fetchIsGitRepo,
  fetchProfiles,
  fetchProjects,
  fetchSandboxImageStatus,
  fetchSettings,
  fetchVolumeIgnoresPreview,
  markVolumeIgnoresGlobsAcknowledged,
  fetchAgentExtensionOffer,
  decideAgentExtension,
} from "../../../lib/api";
import { agent } from "./fixtures";
import { toastBus } from "../../../lib/toastBus";
import { toWizardPrefill } from "../../../lib/suggestionPrefill";
import type { SuggestionPrepared } from "../../../lib/types";
import { creatingSession } from "../../../lib/creatingSessions";
import type { DockerStatusResponse } from "../../../lib/types";
import { SANDBOX_IMAGE_PULLED_EVENT } from "../../../lib/sandboxImageEvents";

const createSession = vi.fn();
const approveAgentHooks = vi.fn();
const onOpenSettingsTab = vi.fn();
const onOpenCreating = vi.fn();
const reviewCreationTrust = vi.fn();
const FINGERPRINT = {
  project_path: "/tmp/proj",
  base_hooks_hash: "base",
  hooks_hash: "repo",
  mcp_hash: null,
};

vi.mock("../../../lib/api", () => ({
  CREATE_OUTCOME_UNKNOWN: "create_outcome_unknown",
  fetchCreateProgress: vi.fn().mockResolvedValue(null),
  fetchCreateOrigin: vi.fn().mockResolvedValue({ bootId: "boot-1" }),
  fetchSettings: vi.fn().mockResolvedValue({ acp: { structured_view: "structured" } }),
  fetchProfileAgents: vi.fn().mockResolvedValue([]),
  fetchAgents: vi.fn().mockResolvedValue([]),
  fetchIsGitRepo: vi.fn().mockResolvedValue(true),
  fetchBranches: vi.fn().mockResolvedValue([]),
  fetchGroups: vi.fn().mockResolvedValue([]),
  fetchDockerStatus: vi.fn().mockResolvedValue({ available: false, runtime: "docker", runtime_name: "Docker" }),
  fetchSandboxImageStatus: vi.fn().mockResolvedValue(null),
  fetchProfiles: vi.fn().mockResolvedValue([]),
  fetchVolumeIgnoresPreview: vi.fn().mockResolvedValue([]),
  fetchAgentExtensionOffer: vi.fn().mockResolvedValue({ ok: true, offer: null }),
  decideAgentExtension: vi.fn().mockResolvedValue({ ok: true }),
  markVolumeIgnoresGlobsAcknowledged: vi.fn().mockResolvedValue(undefined),
  fetchSessions: vi.fn().mockResolvedValue({ sessions: [] }),
  // One recent keeps ProjectStep on the Recent tab instead of the directory browser.
  fetchRecentProjects: vi.fn().mockResolvedValue({
    projects: [
      {
        path: "/tmp/proj",
        display_name: "proj",
        tool: "claude",
        last_used_at: "2026-01-01T00:00:00Z",
      },
    ],
  }),
  fetchProjects: vi.fn().mockResolvedValue([]),
  listImportableSessions: vi.fn().mockResolvedValue({
    ok: true,
    truncated: false,
    sessions: [
      {
        session_id: "native",
        cwd: "/tmp/proj",
        title: "Native title",
        updated_at: "2020-01-01T00:00:00Z",
        cwd_exists: true,
      },
    ],
  }),
  createSession: (...args: unknown[]) => createSession(...args),
  approveAgentHooks: () => approveAgentHooks(),
  reviewCreationTrust: (...args: unknown[]) => reviewCreationTrust(...args),
}));

const INSTRUCTION_KEY = "aoe-new-session-last-instruction";

beforeEach(() => {
  vi.clearAllMocks();
  // clearAllMocks keeps queued answers, and a test can leave some unread.
  vi.mocked(fetchProfileAgents)
    .mockReset()
    .mockResolvedValue([agent("claude")]);
  vi.mocked(fetchSettings).mockResolvedValue({ acp: { structured_view: "structured" } } as never);
  vi.mocked(fetchCreateProgress).mockReset().mockResolvedValue(null);
  vi.mocked(fetchAgentExtensionOffer).mockReset().mockResolvedValue({ ok: true, offer: null });
  vi.mocked(decideAgentExtension).mockReset().mockResolvedValue({ ok: true });
  localStorage.clear();
  // Most cases drive the folded rows; the More options cases start folded.
  unfoldOnRender();
  createSession.mockResolvedValue({ ok: true, session: { id: "s1" } });
  reviewCreationTrust.mockResolvedValue({
    ok: true,
    review: {
      fingerprint: FINGERPRINT,
      merged_hooks: {
        on_create: ["bash scripts/setup-worktree.sh"],
        on_launch: ["npm start"],
      },
      repo_hooks: {},
      mcp_summaries: [],
      hooks_need_trust: true,
      mcp_need_trust: false,
    },
  });
  vi.mocked(fetchIsGitRepo).mockImplementation(async (path) => path !== "/tmp/plain");
  vi.mocked(fetchProjects).mockResolvedValue([]);
});

afterEach(() => {
  cleanup();
  localStorage.clear();
});

function renderWizard(prefill: WizardPrefill = { path: "/tmp/proj", tool: "claude" }, servedProfile = "default") {
  const onCreated = vi.fn();
  const onClose = vi.fn();
  const onCreatedInBackground = vi.fn();
  onOpenSettingsTab.mockClear();
  render(
    <SessionWizard
      onOpenSettingsTab={onOpenSettingsTab}
      servedProfile={servedProfile}
      onClose={onClose}
      onCreated={onCreated}
      onOpenCreating={onOpenCreating}
      onCreatedInBackground={onCreatedInBackground}
      prefill={prefill}
    />,
  );
  return { onCreated, onClose, onCreatedInBackground };
}

// Launch stays disabled until the profile defaults settle, as for a real click.
const launch = async () => {
  const button = screen.getByText(/Launch session/).closest("button") as HTMLButtonElement;
  await waitFor(() => expect(button.disabled).toBe(false));
  fireEvent.click(button);
};
const payload = (call = 0) => createSession.mock.calls[call]![0];
/** The Daemon names the running create's Session, so the wizard opens it and leaves the create in the background. */
const sessionOpens = async () => {
  const before = onOpenCreating.mock.calls.length;
  vi.mocked(fetchCreateProgress).mockResolvedValueOnce({
    stage: "running_hooks",
    hook: null,
    output: [],
    session_id: "s1",
  });
  await waitFor(() => expect(onOpenCreating.mock.calls.slice(before)).toEqual([["s1"]]), {
    timeout: 3000,
  });
};

describe("SessionWizard companion extension offer", () => {
  const offer = {
    plugin_id: "acme.omp",
    plugin_version: "1.0.0",
    tool: "claude",
    display_name: "Claude",
    targets: ["/home/user/.claude/extensions/aoe-status.js"],
    is_update: false,
  };
  const openOffer = async () => {
    expect(await screen.findByText("Claude companion extension")).toBeTruthy();
    // The dialog can be on screen before its key listener is attached.
    await act(async () => {});
    passAnswerDelay();
  };

  it("installs the offered extension through the Daemon before it creates the session", async () => {
    vi.mocked(fetchAgentExtensionOffer).mockResolvedValueOnce({ ok: true, offer });
    vi.mocked(decideAgentExtension).mockResolvedValueOnce({ ok: true });
    renderWizard();

    await launch();

    await openOffer();
    expect(screen.getByText("/home/user/.claude/extensions/aoe-status.js")).toBeTruthy();
    expect(createSession).not.toHaveBeenCalled();
    expect(fetchAgentExtensionOffer).toHaveBeenCalledWith({
      tool: "claude",
      profile: expect.any(String),
      path: "/tmp/proj",
      sandbox: false,
    });
    fireEvent.click(screen.getByTestId("agent-extension-proceed"));
    await waitFor(() => expect(createSession).toHaveBeenCalledOnce());
    expect(decideAgentExtension).toHaveBeenCalledWith(
      expect.objectContaining({
        plugin_id: "acme.omp",
        tool: "claude",
        path: "/tmp/proj",
        targets: offer.targets,
        action: "install",
      }),
    );
  });

  it("sends a skip answer and still creates the session", async () => {
    vi.mocked(fetchAgentExtensionOffer).mockResolvedValueOnce({ ok: true, offer: { ...offer, is_update: true } });
    vi.mocked(decideAgentExtension).mockResolvedValueOnce({ ok: true });
    renderWizard();

    await launch();

    await openOffer();
    expect(screen.getByTestId("agent-extension-proceed").textContent).toContain("Update");
    fireEvent.click(screen.getByText("Skip"));
    await waitFor(() => expect(createSession).toHaveBeenCalledOnce());
    expect(decideAgentExtension).toHaveBeenCalledWith(expect.objectContaining({ action: "skip" }));
  });

  it.each([
    ["Install", {}, "Companion extension install not confirmed. It may still finish, so this session may not have it."],
    ["Install", { message: "a file is in the way" }, "Companion extension not installed: a file is in the way"],
    ["Skip", {}, "Companion extension not saved: the Daemon did not confirm it"],
  ])("says what became of %s when it fails with %o, and still creates the session", async (name, failure, text) => {
    vi.mocked(fetchAgentExtensionOffer).mockResolvedValueOnce({ ok: true, offer });
    vi.mocked(decideAgentExtension).mockResolvedValueOnce({ ok: false, ...failure });
    const error = vi.fn();
    toastBus.handler = { push: vi.fn(), error, info: vi.fn(), openLink: vi.fn() };
    onTestFinished(() => {
      toastBus.handler = null;
    });
    renderWizard();

    await launch();

    await openOffer();
    fireEvent.click(screen.getByRole("button", { name }));
    await waitFor(() => expect(createSession).toHaveBeenCalledOnce());
    expect(error).toHaveBeenCalledWith(text);
    expect(screen.queryByTestId("agent-extension-dialog")).toBeNull();
  });
});

describe("SessionWizard native import late defaults", () => {
  it.each([true, false])(
    "keeps a native import on the host after the original registry settles (success %s)",
    async (success) => {
      let resolveProjects!: (projects: Awaited<ReturnType<typeof fetchProjects>>) => void;
      let resolveSettings!: (settings: Awaited<ReturnType<typeof fetchSettings>>) => void;
      vi.mocked(fetchProjects).mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveProjects = resolve;
          }),
      );
      vi.mocked(fetchSettings).mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveSettings = resolve;
          }),
      );
      vi.mocked(fetchProfileAgents).mockResolvedValueOnce([agent("claude", { acp_installed: true })]);
      renderWizard({ path: "/tmp/proj", worktreeEnabled: true, sandboxEnabled: true });
      fireEvent.click(screen.getByTestId("wizard-project-row"));
      fireEvent.click(await screen.findByRole("button", { name: "Import session" }));
      fireEvent.click((await screen.findByText("Native title")).closest("button")!);
      await act(async () => {
        resolveProjects(
          success
            ? [
                {
                  name: "proj",
                  path: "/tmp/proj",
                  scope: "global",
                  pinned: false,
                  overrides: { worktree_enabled: true, sandbox_enabled: true },
                },
              ]
            : null,
        );
        resolveSettings({ worktree: { enabled: true }, sandbox: { enabled_by_default: true } });
      });
      await launch();
      await waitFor(() => expect(createSession).toHaveBeenCalledOnce());
      expect(payload()).toMatchObject({
        import_acp_session_id: "native",
        path: "/tmp/proj",
        sandbox: false,
        worktree_enabled: false,
      });
      expect(payload().worktree_branch).toBeUndefined();
      expect(payload().extra_repo_paths).toBeUndefined();
      expect(payload().base_branch).toBeUndefined();
    },
  );
});

describe("SessionWizard runtime payload", () => {
  it.each(["auto", "terminal", "structured", "off"])(
    "leaves the runtime to the Daemon for the configured default %s (#8372)",
    async (setting) => {
      vi.mocked(fetchSettings).mockResolvedValueOnce({ acp: { structured_view: setting } } as never);
      renderWizard();
      await launch();
      await waitFor(() => expect(createSession).toHaveBeenCalled());
      expect(payload()).toMatchObject({ tool: "claude" });
      expect(payload().view).toBeUndefined();
    },
  );

  it("has no Structured vs Terminal choice in the form", async () => {
    renderWizard();
    await waitFor(() => expect(screen.getByTestId("wizard-agent-row").textContent).toContain("claude"));
    await waitFor(() => expect(screen.getByTestId("wizard-more-options").getAttribute("aria-expanded")).toBe("true"));
    expect(screen.queryByTestId("wizard-view-row")).toBeNull();
    expect(screen.queryByRole("radio", { name: "Structured view" })).toBeNull();
    expect(screen.queryByRole("radio", { name: "Terminal view" })).toBeNull();
  });

  it("sends profile-resolved agent model and effort defaults", async () => {
    vi.mocked(fetchSettings).mockResolvedValueOnce({
      session: { default_tool: "opencode" },
      acp: {
        structured_view: "structured",
        acp_defaults: { opencode: { model: "openai/gpt-5.5", effort: "high" } },
      },
      sandbox: {},
    } as never);
    vi.mocked(fetchProfileAgents).mockResolvedValue([agent("opencode")]);
    renderWizard({ path: "/tmp/proj" });
    // The Agent row names opencode once the defaults have applied.
    await waitFor(() => expect(screen.getByTestId("wizard-agent-row").textContent).toContain("opencode"));
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalled());
    expect(payload()).toMatchObject({
      tool: "opencode",
      agent_model: "openai/gpt-5.5",
      agent_effort: "high",
    });
    expect(payload().view).toBeUndefined();
  });
});

describe("SessionWizard last instruction memory", () => {
  it("prefills the stored instruction into the create payload", async () => {
    localStorage.setItem(INSTRUCTION_KEY, "always be terse");
    const { onCreated } = renderWizard();
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload()).toMatchObject({ custom_instruction: "always be terse" });
    await waitFor(() => expect(onCreated).toHaveBeenCalledWith({ id: "s1" }));
  });
});

describe("SessionWizard hooks trust", () => {
  const REFUSAL = {
    ok: false,
    error: "Repository hooks require trust.",
    hooksNeedTrust: {
      onCreate: ["bash scripts/setup-worktree.sh"],
      onLaunch: ["npm start"],
      onDestroy: [],
      needsMcpTrust: false,
    },
  };
  const openDialog = async () => {
    await launch();
    await waitFor(() => expect(screen.getByTestId("hooks-trust-dialog")).toBeTruthy());
  };

  it("renders redacted MCP summaries as inert review text", async () => {
    const summary = 'project-search <img src=x onerror="window.__mcpXss=true">';
    createSession.mockResolvedValueOnce(REFUSAL);
    reviewCreationTrust.mockResolvedValueOnce({
      ok: true,
      review: {
        fingerprint: FINGERPRINT,
        merged_hooks: { on_create: [] },
        repo_hooks: {},
        mcp_summaries: [summary],
        hooks_need_trust: false,
        mcp_need_trust: true,
      },
    });
    renderWizard();
    await openDialog();

    const list = screen.getByTestId("hooks-trust-list");
    expect(list.textContent).toContain(summary);
    expect(list.querySelector("img")).toBeNull();
    expect((window as Window & { __mcpXss?: boolean }).__mcpXss).toBeUndefined();
  });

  it("pauses on the trust dialog, then resubmits with trust_hooks on Proceed", async () => {
    createSession.mockResolvedValueOnce(REFUSAL).mockResolvedValueOnce({ ok: true, session: { id: "s1" } });
    const { onCreated } = renderWizard();
    await openDialog();
    expect(screen.getByTestId("hooks-trust-list").textContent).toContain("bash scripts/setup-worktree.sh");
    expect(screen.getByTestId("hooks-trust-list").textContent).toContain("npm start");
    expect(payload()).not.toHaveProperty("trust_hooks", true);
    fireEvent.click(screen.getByTestId("hooks-trust-proceed"));
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(2));
    expect(payload(1)).toMatchObject({ trust_hooks: true, trust_review: FINGERPRINT });
    await waitFor(() => expect(onCreated).toHaveBeenCalledWith({ id: "s1" }));
  });

  it("re-reviews after creation_trust_changed instead of auto-approving", async () => {
    const changed = {
      ok: false,
      error: "Repository hook configuration changed; review it again",
      trustChanged: true,
    };
    createSession.mockResolvedValueOnce(REFUSAL).mockResolvedValueOnce(changed);
    reviewCreationTrust
      .mockResolvedValueOnce({
        ok: true,
        review: {
          fingerprint: FINGERPRINT,
          merged_hooks: { on_create: ["old"] },
          repo_hooks: {},
          mcp_summaries: [],
          hooks_need_trust: true,
          mcp_need_trust: false,
        },
      })
      .mockResolvedValueOnce({
        ok: true,
        review: {
          fingerprint: { ...FINGERPRINT, hooks_hash: "new" },
          merged_hooks: { on_create: ["new reviewed command"] },
          repo_hooks: {},
          mcp_summaries: [],
          hooks_need_trust: true,
          mcp_need_trust: false,
        },
      });
    renderWizard();
    await openDialog();
    fireEvent.click(screen.getByTestId("hooks-trust-proceed"));
    await waitFor(() => expect(reviewCreationTrust).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(screen.getByTestId("hooks-trust-list").textContent).toContain("new reviewed command"));
    expect(createSession).toHaveBeenCalledTimes(2);
  });

  it("does not submit an approval when the canonical review fails", async () => {
    createSession.mockResolvedValueOnce(REFUSAL);
    reviewCreationTrust.mockResolvedValueOnce({ ok: false, error: "review unavailable" });
    renderWizard();
    await launch();
    await waitFor(() => expect(screen.getByText("review unavailable")).toBeTruthy());
    expect(createSession).toHaveBeenCalledTimes(1);
    expect(screen.queryByTestId("hooks-trust-dialog")).toBeNull();
  });

  it("Cancel dismisses the dialog without a second submit", async () => {
    createSession.mockResolvedValue(REFUSAL);
    renderWizard();
    await openDialog();
    fireEvent.click(screen.getByText("Cancel"));
    await waitFor(() => expect(screen.queryByTestId("hooks-trust-dialog")).toBeNull());
    expect(createSession).toHaveBeenCalledTimes(1);
  });
});

describe("SessionWizard rows", () => {
  it.each([
    ["sandbox_enabled", "Sandbox unavailable: hostx runs on the host only"],
    ["worktree_enabled", "Worktree unavailable: hostx runs on the host only"],
  ])("refuses a host-only agent with a seeded %s project override", async (field, message) => {
    vi.mocked(fetchProfileAgents).mockResolvedValueOnce([agent("hostx", { host_only: true })]);
    vi.mocked(fetchProjects).mockResolvedValueOnce([
      {
        name: "proj",
        path: "/tmp/proj",
        scope: "global",
        pinned: false,
        overrides: { [field]: true },
      },
    ]);
    renderWizard({ path: "/tmp/proj", tool: "hostx" });
    await launch();
    await screen.findByText(message + ". Turn it off to launch.");
    expect(createSession).not.toHaveBeenCalled();
  });
  const noAdapter = [agent("claude", { display_name: "Claude Code", acp_create_ready: false })];

  it("leaves the runtime to the Daemon when the adapter is missing", async () => {
    vi.mocked(fetchProfileAgents).mockResolvedValueOnce(noAdapter);
    renderWizard();
    await waitFor(() => expect(screen.getByTestId("wizard-agent-row").textContent).toContain("claude"));
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalled());
    expect(payload()).toMatchObject({ tool: "claude" });
    expect(payload().view).toBeUndefined();
  });

  describe("an Agent that isn't installed", () => {
    const gone = (over: Parameters<typeof agent>[1] = {}) =>
      agent("claude", {
        display_name: "Claude Code",
        installed: false,
        acp_create_ready: false,
        install_hint: "npm install -g claude",
        ...over,
      });
    const other = agent("codex");

    it.each([
      ["none is", [gone()], "No Agent is installed where aoe runs. Install one first, such as Claude Code:"],
      ["another one is", [gone(), other], "Claude Code isn't installed where aoe runs. Install it first, or pick"],
    ])("is named with its install command before Launch when %s", async (_label, agents, text) => {
      vi.mocked(fetchProfileAgents).mockResolvedValueOnce(agents);
      renderWizard({ path: "/tmp/proj", tool: "claude" });
      const notice = await screen.findByTestId("wizard-agent-missing");
      expect(notice.textContent).toContain(text);
      expect(screen.getByTestId("wizard-agent-install-command").textContent).toBe("npm install -g claude");
      // Detection can miss a program, so the Daemon still decides.
      await launch();
      await waitFor(() => expect(createSession).toHaveBeenCalled());
    });

    it("leads to the other Agents and their install commands", async () => {
      const codex = agent("codex", { installed: false, acp_create_ready: false, install_hint: "npm install -g codex" });
      vi.mocked(fetchProfileAgents).mockResolvedValueOnce([gone(), codex]);
      renderWizard({ path: "/tmp/proj", tool: "claude" });
      fireEvent.click(await screen.findByRole("button", { name: "Show other Agents" }));
      expect(await screen.findByText("npm install -g codex")).toBeTruthy();
    });

    it("is not called missing without the Settings", async () => {
      let settle = (_: object) => {};
      vi.mocked(fetchSettings).mockImplementation(() => new Promise((done) => (settle = done)) as never);
      onTestFinished(() => void vi.mocked(fetchSettings).mockResolvedValue({} as never));
      vi.mocked(fetchProfileAgents).mockResolvedValueOnce([gone()]);
      renderWizard({ path: "/tmp/proj", tool: "claude" });
      await waitFor(() => expect(screen.queryByText("checking the agent…")).toBeNull());
      expect(screen.queryByTestId("wizard-agent-missing")).toBeNull();
      await act(async () => settle({}));
      expect(await screen.findByTestId("wizard-agent-missing")).toBeTruthy();

      cleanup();
      vi.mocked(fetchSettings).mockRejectedValue(new Error("offline"));
      vi.mocked(fetchProfileAgents).mockResolvedValueOnce([gone()]);
      renderWizard({ path: "/tmp/proj", tool: "claude" });
      await launch();
      await waitFor(() => expect(createSession).toHaveBeenCalled());
      expect(screen.queryByTestId("wizard-agent-missing")).toBeNull();
    });

    it("offers no copy for a hint that isn't a command", async () => {
      const cursor = gone({ display_name: "Cursor", install_hint: "see https://docs.cursor.com/cli" });
      const fromPlugin = agent("acme", { ...gone(), name: "acme", install_hint: "Install acme from its vendor" });
      vi.mocked(fetchProfileAgents).mockResolvedValueOnce([cursor, fromPlugin]);
      renderWizard({ path: "/tmp/proj", tool: "claude" });
      const link = await screen.findByRole("link", { name: "https://docs.cursor.com/cli (opens in a new tab)" });
      expect(link.getAttribute("href")).toBe("https://docs.cursor.com/cli");
      cleanup();
      vi.mocked(fetchProfileAgents).mockResolvedValueOnce([cursor, fromPlugin]);
      renderWizard({ path: "/tmp/proj", tool: "acme" });
      expect(await screen.findByText("Install acme from its vendor")).toBeTruthy();
      expect(screen.queryByTestId("wizard-agent-install-command")).toBeNull();
    });

    it.each([
      ["a hook may install it", [gone({ acp_create_ready: true })], {}],
      [
        "it has no Structured view and a hook may install it",
        [
          gone({ acp_capable: false }),
          agent("gemini", { installed: false, acp_installed: false, acp_create_ready: true }),
        ],
        {},
      ],
      ["it is a custom Agent", [gone({ kind: "custom" })], {}],
      ["Settings override its command", [gone()], { session: { agent_command_override: { claude: "/opt/claude" } } }],
    ])("is not called missing when %s", async (_label, agents, settings) => {
      vi.mocked(fetchProfileAgents).mockResolvedValueOnce(agents);
      vi.mocked(fetchSettings).mockResolvedValue(settings as never);
      onTestFinished(() => void vi.mocked(fetchSettings).mockResolvedValue({} as never));
      renderWizard({ path: "/tmp/proj", tool: "claude" });
      await waitFor(() => expect(fetchProfileAgents).toHaveBeenCalled());
      await waitFor(() => expect(screen.queryByText("checking the agent…")).toBeNull());
      expect(screen.queryByTestId("wizard-agent-missing")).toBeNull();
    });
  });

  it("preselects the agent the Daemon marks as default and shows a missing plugin's agent as unselectable", async () => {
    vi.mocked(fetchProfileAgents).mockResolvedValueOnce([
      agent("first"),
      agent("daemon-pick", { default: true }),
      agent("featured", {
        installed: false,
        unavailable: { plugin_id: "acme.featured", install_hint: "aoe plugin install acme.featured" },
      }),
    ]);
    renderWizard({ path: "/tmp/proj" });
    await waitFor(() => expect(screen.getByTestId("wizard-agent-row").textContent).toContain("daemon-pick"));
    fireEvent.click(screen.getByTestId("wizard-agent-row"));
    expect(await screen.findByText("Install the acme.featured plugin")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Back", exact: true }));
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalled());
    expect(payload()).toMatchObject({ tool: "daemon-pick" });
  });

  it("does not adopt a settings default whose plugin is missing", async () => {
    vi.mocked(fetchSettings).mockResolvedValueOnce({ session: { default_tool: "featured" } } as never);
    vi.mocked(fetchProfileAgents).mockResolvedValueOnce([
      agent("first"),
      agent("featured", { installed: false, unavailable: { plugin_id: "acme.featured", install_hint: "x" } }),
    ]);
    renderWizard({ path: "/tmp/proj" });
    await waitFor(() => expect(screen.getByTestId("wizard-agent-row").textContent).toContain("first"));
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalled());
    expect(payload()).toMatchObject({ tool: "first" });
  });

  describe("profile", () => {
    const PROFILES = [
      { name: "default", is_default: true, description: "Stock setup" },
      { name: "work", is_default: false },
    ];

    it("confirms before a profile overwrites edits", async () => {
      vi.mocked(fetchProfiles).mockResolvedValue(PROFILES);
      const confirmSpy = vi.spyOn(window, "confirm").mockReturnValue(false);
      try {
        renderWizard();
        fireEvent.click(await screen.findByRole("switch", { name: "Yolo mode" }));
        fireEvent.click(await screen.findByText("Profile"));
        fireEvent.click(screen.getByRole("radio", { name: /work/ }));
        expect(confirmSpy).toHaveBeenCalled();
        expect(fetchSettings).not.toHaveBeenCalledWith("work");
      } finally {
        confirmSpy.mockRestore();
      }
    });
  });
});

describe("SessionWizard create progress", () => {
  const deferred = () => {
    let resolve!: (v: unknown) => void;
    const promise = new Promise((r) => (resolve = r));
    return { promise, resolve };
  };

  it("opens the Session once the Daemon names it and reports the outcome in the background", async () => {
    const pending = deferred();
    createSession.mockReturnValueOnce(pending.promise);
    const { onCreated, onCreatedInBackground } = renderWizard();
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalled());
    const key = payload().idempotency_key;
    await waitFor(() => expect(fetchCreateProgress).toHaveBeenCalledWith(key, true));
    expect(onOpenCreating).not.toHaveBeenCalled();
    await sessionOpens();
    expect(creatingSession("s1")).toEqual({
      key,
      waitingForUpdate: false,
      progress: expect.objectContaining({ session_id: "s1" }),
    });
    pending.resolve({ ok: true, session: { id: "s1" } });
    await waitFor(() => expect(onCreatedInBackground).toHaveBeenCalledWith({ id: "s1" }));
    expect(onCreated).not.toHaveBeenCalled();
    expect(creatingSession("s1")).toBeUndefined();
  });
});

describe("SessionWizard unknown create outcome", () => {
  const LOST = { ok: false, error: "Network error: offline", network: true };
  const toastError = vi.fn();

  beforeEach(() => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    toastBus.handler = { push: vi.fn(), error: toastError, info: vi.fn(), openLink: vi.fn() };
  });
  afterEach(() => {
    vi.useRealTimers();
    toastBus.handler = null;
    toastError.mockReset();
  });

  // Every response lost: the server may still have created the session.
  const loseEveryResponse = async () => {
    createSession.mockResolvedValue(LOST);
    await launch();
    await vi.advanceTimersByTimeAsync(60_000);
  };

  const DAY_MS = 24 * 60 * 60 * 1000;

  it("stops without sending once the replay window passes while the browser is offline", async () => {
    let online = true;
    Object.defineProperty(window.navigator, "onLine", { configurable: true, get: () => online });
    try {
      renderWizard();
      createSession.mockImplementation(async () => {
        online = false;
        return LOST;
      });
      await launch();
      await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));

      // A day offline, then the connection returns.
      vi.setSystemTime(Date.now() + DAY_MS + 1_000);
      online = true;
      window.dispatchEvent(new Event("online"));
      await vi.advanceTimersByTimeAsync(10_000);

      await waitFor(() => expect(screen.getByText(/Gave up waiting/)).toBeTruthy());
      expect(createSession).toHaveBeenCalledTimes(1);
    } finally {
      Object.defineProperty(window.navigator, "onLine", { configurable: true, get: () => true });
    }
  });

  it("does not resend an unknown outcome from Launch once its replay window has passed", async () => {
    renderWizard();
    await loseEveryResponse();
    await waitFor(() => expect(screen.getByText(/may still be created/)).toBeTruthy());
    const sent = createSession.mock.calls.length;

    vi.setSystemTime(Date.now() + DAY_MS);
    createSession.mockResolvedValue({ ok: true, session: { id: "s1" } });
    await launch();
    await waitFor(() => expect(screen.getByText(/Gave up waiting/)).toBeTruthy());
    expect(createSession).toHaveBeenCalledTimes(sent);

    // The expired request is gone, so the next Launch is a fresh one.
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(sent + 1));
    expect(payload(sent).idempotency_key).not.toBe(payload(0).idempotency_key);
  });

  it("stops at a restarted server's unknown outcome instead of calling it a failure", async () => {
    renderWizard();
    await loseEveryResponse();
    await waitFor(() => expect(screen.getByText(/may still be created/)).toBeTruthy());
    const message = "The server restarted before confirming this session.";
    createSession.mockResolvedValue({ ok: false, error: message, outcomeUnknown: true });
    await launch();
    await waitFor(() => expect(screen.getByText(message)).toBeTruthy());
    const sent = createSession.mock.calls.length;

    // Settled: the next Launch is a fresh request under a new key.
    createSession.mockResolvedValue({ ok: true, session: { id: "s1" } });
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(sent + 1));
    expect(payload(sent).idempotency_key).not.toBe(payload(0).idempotency_key);
    expect(payload(sent).retry_origin).toBeUndefined();
  });

  it("keeps the key and retries the same request from Launch", async () => {
    const { onCreated } = renderWizard();
    await loseEveryResponse();
    await waitFor(() => expect(screen.getByText(/may still be created/)).toBeTruthy());
    const calls = createSession.mock.calls.length;
    expect(new Set(createSession.mock.calls.map(([body]) => body.idempotency_key)).size).toBe(1);

    createSession.mockResolvedValue({ ok: true, session: { id: "s1" } });
    await launch();
    await waitFor(() => expect(onCreated).toHaveBeenCalledWith({ id: "s1" }));
    expect(payload(calls).idempotency_key).toBe(payload(0).idempotency_key);
  });

  it("reconciles under the same key when the connection returns", async () => {
    const { onCreated } = renderWizard();
    await loseEveryResponse();
    await waitFor(() => expect(screen.getByText(/may still be created/)).toBeTruthy());
    createSession.mockResolvedValue({ ok: true, session: { id: "s1" } });
    window.dispatchEvent(new Event("online"));
    await waitFor(() => expect(onCreated).toHaveBeenCalledWith({ id: "s1" }));
    expect(payload(createSession.mock.calls.length - 1).idempotency_key).toBe(payload(0).idempotency_key);
  });

  // The wizard really unmounts on close, as in App, so only a longer-lived owner can keep the key.
  const launchInBackgroundAndClose = async () => {
    createSession.mockResolvedValue(LOST);
    const onCreatedInBackground = vi.fn();
    const view = render(
      <SessionWizard
        onOpenSettingsTab={onOpenSettingsTab}
        servedProfile="default"
        onClose={() => view.unmount()}
        onCreated={vi.fn()}
        onOpenCreating={(id) => {
          onOpenCreating(id);
          view.unmount();
        }}
        onCreatedInBackground={onCreatedInBackground}
        prefill={{ path: "/tmp/proj", tool: "claude" }}
      />,
    );
    await launch();
    await sessionOpens();
    expect(screen.queryByTestId("session-wizard")).toBeNull();
    await vi.advanceTimersByTimeAsync(5 * 60_000);
    const key = payload(0).idempotency_key;
    expect(new Set(createSession.mock.calls.map(([body]) => body.idempotency_key))).toEqual(new Set([key]));
    expect(toastError).not.toHaveBeenCalled();
    return { key, onCreatedInBackground };
  };

  it("a reopened wizard retries a closed wizard's unresolved create under its key", async () => {
    const { key } = await launchInBackgroundAndClose();
    const { onCreated } = renderWizard({ path: "/tmp/other", tool: "claude" });
    await waitFor(() => expect(screen.getByText(/may still be created/)).toBeTruthy());

    createSession.mockResolvedValue({ ok: true, session: { id: "s1" } });
    await launch();
    await waitFor(() => expect(onCreated).toHaveBeenCalledWith({ id: "s1" }));
    expect(payload(createSession.mock.calls.length - 1).idempotency_key).toBe(key);
  });

  const REFUSED = {
    ok: false,
    error: "boom",
    failure: { code: "create_failed", stage: "preparing", message: "boom", reference: null },
  };

  it("a wizard reopened from a failure sends its own form, not a closed wizard's unresolved create", async () => {
    const { key } = await launchInBackgroundAndClose();
    const restore = {
      data: { ...initialData, path: "/tmp/other", tool: "claude" },
      failure: REFUSED.failure,
    };
    render(
      <SessionWizard
        onOpenSettingsTab={onOpenSettingsTab}
        servedProfile="default"
        onClose={vi.fn()}
        onCreated={vi.fn()}
        restore={restore}
      />,
    );
    expect(screen.queryByText(/may still be created/)).toBeNull();
    const before = createSession.mock.calls.length;
    createSession.mockResolvedValue({ ok: true, session: { id: "s2" } });
    const tryAgain = () => screen.getByTestId("create-failure-try_again") as HTMLButtonElement;
    await waitFor(() => expect(tryAgain().disabled).toBe(false));
    fireEvent.click(tryAgain());
    await waitFor(() =>
      expect(createSession.mock.calls.slice(before).map(([body]) => body.path)).toContain("/tmp/other"),
    );
    const sent = createSession.mock.calls.slice(before).find(([body]) => body.path === "/tmp/other")![0];
    expect(sent.idempotency_key).not.toBe(key);
  });

  it("Allow and launch on an adopted create's hooks refusal resends that create, not the open form", async () => {
    await launchInBackgroundAndClose();
    renderWizard({ path: "/tmp/other", tool: "claude" });
    await waitFor(() => expect(screen.getByText(/may still be created/)).toBeTruthy());
    const adopted = payload(0);
    createSession.mockResolvedValue({
      ok: false,
      error: "not approved",
      failure: { code: "agent_hooks_not_approved", stage: "starting", message: "not approved", reference: null },
    });
    await launch();
    const allow = await screen.findByTestId("create-failure-allow_hooks");
    const before = createSession.mock.calls.length;
    createSession.mockResolvedValue({ ok: true, session: { id: "s1" } });
    approveAgentHooks.mockResolvedValueOnce(null);
    fireEvent.click(allow);
    await waitFor(() => expect(createSession.mock.calls.length).toBe(before + 1));
    const { idempotency_key, ...resent } = payload(before);
    // The first send of a resend names no earlier Daemon run.
    const { idempotency_key: adoptedKey, retry_origin: _, ...original } = adopted;
    expect(resent).toEqual(original);
    expect(idempotency_key).not.toBe(adoptedKey);
  });
});

describe("SessionWizard served-profile authority", () => {
  const profiles = [
    { name: "Main", is_default: true },
    { name: "Alpha", is_default: false },
    { name: "Beta", is_default: false },
  ];
  const settings = (profile: string) => ({
    session: {
      yolo_mode_default: profile === "Beta",
      agent_command_override: { claude: profile + "-claude" },
    },
    worktree: { enabled: true },
    acp: { structured_view: "terminal" },
  });
  const open = (label: string) => fireEvent.click(screen.getByText(label).closest("button")!);
  const chooseProfile = async (profile: string) => {
    await screen.findByText("Profile");
    open("Profile");
    fireEvent.click(screen.getByRole("radio", { name: profile === "" ? /Server default/ : new RegExp(profile) }));
    await waitFor(() =>
      expect(screen.getByRole("switch", { name: "Yolo mode" }).getAttribute("aria-checked")).toBe(
        profile === "Beta" ? "true" : "false",
      ),
    );
  };

  it("scopes settings, remembered registry overrides, project and extra-repo suggestions to Alpha, including after Beta -> implicit", async () => {
    vi.mocked(fetchProfiles).mockResolvedValueOnce(profiles as never);
    vi.mocked(fetchSettings).mockImplementation(async (profile) => settings(profile ?? "Alpha"));
    vi.mocked(fetchProjects).mockImplementation(
      async ({ profile }) =>
        [
          {
            name: profile + "-only-project",
            path: "/" + profile.toLowerCase(),
            scope: "profile",
            pinned: false,
          },
        ] as never,
    );
    renderWizard({ path: "/tmp/proj", tool: "claude" }, "Alpha");
    await waitFor(() => expect(fetchSettings).toHaveBeenCalledWith("Alpha"));
    await waitFor(() => expect(screen.getByText("Profile")).toBeTruthy());
    await waitFor(() => expect(fetchProjects).toHaveBeenCalledWith({ profile: "Alpha" }));
    for (const profile of ["Alpha", "Beta", "Alpha"]) {
      if (profile === "Beta") await chooseProfile("Beta");
      else if (vi.mocked(fetchSettings).mock.calls.some(([p]) => p === "Beta")) await chooseProfile("");
      fireEvent.click(screen.getByTestId("wizard-project-row"));
      expect(await screen.findByText(profile + "-only-project")).toBeTruthy();
      expect(screen.queryByText("Main-only-project")).toBeNull();
      fireEvent.click(screen.getByRole("button", { name: "Back", exact: true }));
      open("Extra repos");
      expect(await screen.findByText(profile + "-only-project")).toBeTruthy();
      expect(screen.queryByText("Main-only-project")).toBeNull();
      fireEvent.click(screen.getByRole("button", { name: "Back", exact: true }));
      fireEvent.click(screen.getByTestId("wizard-agent-row"));
      expect(await screen.findByText(new RegExp(profile + "-claude"))).toBeTruthy();
      fireEvent.click(screen.getByRole("button", { name: "Back", exact: true }));
    }
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalled());
    expect(payload().profile).toBe("Alpha");
    expect(payload().yolo_mode).toBe(false);
    expect(vi.mocked(fetchSettings).mock.calls.some(([profile]) => profile === "Main")).toBe(false);
    expect(vi.mocked(fetchProjects).mock.calls.some(([context]) => context.profile === "Main")).toBe(false);
  });

  it("does not let a delayed Alpha seed overwrite Beta selection, and keeps explicit prefill authority", async () => {
    vi.mocked(fetchProfiles).mockResolvedValueOnce(profiles as never);
    const seed = Promise.withResolvers<Awaited<ReturnType<typeof fetchSettings>>>();
    vi.mocked(fetchSettings).mockImplementation(async (profile) =>
      profile === "Alpha" ? seed.promise : settings(profile!),
    );
    renderWizard({ path: "/tmp/proj", tool: "claude" }, "Alpha");
    await waitFor(() => expect(fetchSettings).toHaveBeenCalledWith("Alpha"));
    await waitFor(() => expect(screen.getByText("Profile")).toBeTruthy());
    await chooseProfile("Beta");
    await act(async () => seed.resolve(settings("Alpha")));
    expect(screen.getByRole("switch", { name: "Yolo mode" }).getAttribute("aria-checked")).toBe("true");
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalled());
    expect(payload()).toMatchObject({ profile: "Beta", yolo_mode: true });
    cleanup();
    createSession.mockClear();
    renderWizard(
      {
        path: "/tmp/proj",
        tool: "claude",
        profile: "Beta",
        yoloMode: false,
        worktreeEnabled: false,
      },
      "Alpha",
    );
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalled());
    expect(payload()).toMatchObject({ profile: "Beta", yolo_mode: false, worktree_enabled: false });
  });

  it.each([
    ["implicit", ""],
    ["explicit", "Main"],
  ])("follows a served Profile that changes under the open form, %s choice", async (_, chosen) => {
    vi.mocked(fetchProfiles).mockResolvedValueOnce(profiles as never);
    vi.mocked(fetchSettings).mockImplementation(async (profile) => settings(profile!));
    const view = (served?: string, check?: "checking" | "failed") => (
      <SessionWizard
        onOpenSettingsTab={onOpenSettingsTab}
        servedProfile={served}
        servedProfileCheck={check}
        onClose={vi.fn()}
        onCreated={vi.fn()}
        onOpenCreating={onOpenCreating}
        prefill={{ path: "/tmp/proj", tool: "claude" }}
      />
    );
    const { rerender } = render(view("Alpha"));
    await waitFor(() => expect(fetchSettings).toHaveBeenCalledWith("Alpha"));
    if (chosen) await chooseProfile(chosen);
    const launchButton = () => screen.getByText(/Launch session/).closest("button")!;
    await waitFor(() => expect(launchButton().disabled).toBe(false));
    // Until /api/about confirms the Profile after a Daemon change, an implicit create could go to another one.
    rerender(view("Alpha", "checking"));
    expect(launchButton().disabled).toBe(!chosen);
    rerender(view("Alpha", "failed"));
    expect(screen.queryByText(/The server profile could not be loaded/) !== null).toBe(!chosen);
    // The Daemon restarted serving Beta, and App learned it from /api/about.
    rerender(view("Beta"));
    const shown = chosen || "Server default (Beta)";
    await waitFor(() => expect(screen.getByText("Profile").closest("button")!.textContent).toContain(shown));
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalled());
    expect(payload().profile).toBe(chosen || "Beta");
    expect(payload().yolo_mode).toBe(!chosen);
  });

  // What Alpha left on the form must not reach a create that says Beta.
  it.each([
    ["drops a default Agent Beta's list does not offer", { default_tool: "opencode" }, { tool: "claude" }, ""],
    ["clears Alpha's project override when Beta has none", {}, { worktree_enabled: true }, ""],
    ["clears it when Beta comes before Alpha's defaults", {}, { worktree_enabled: true }, "alphaPending"],
    ["clears an auto-selected project's override the same way", {}, { worktree_enabled: true }, "autoProject"],
    ["seeds Beta's Yolo after an edit to Worktree alone", {}, { yolo_mode: true, worktree_enabled: true }, "edit"],
    ["drops Alpha's sandbox image when Beta names none", {}, null, "image"],
    ["holds Launch when Beta's defaults fail to load, also on retry", null, null, ""],
    ["holds Launch with a Profile row to retry when one Profile is listed", null, null, "single"],
  ])("after the served Profile changes from Alpha to Beta, %s", async (_, beta, sent, step) => {
    const alphaPending = step === "alphaPending" || step === "autoProject";
    let served = "Alpha";
    vi.mocked(fetchProfiles).mockResolvedValueOnce((step === "single" ? profiles.slice(0, 1) : profiles) as never);
    // Alpha names an image; Beta sandboxes by default and leaves the image automatic.
    const sandbox = (p: string) => (p === "Alpha" ? { default_image: "custom:1" } : { enabled_by_default: true });
    if (step === "image") {
      vi.mocked(fetchDockerStatus).mockResolvedValue({ available: true, runtime: "docker", runtime_name: "Docker" });
      onTestFinished(() => {
        vi.mocked(fetchDockerStatus).mockResolvedValue({ available: false, runtime: "docker", runtime_name: "Docker" });
      });
    }
    // An implicit form asks for the served Profile's agents without naming it.
    vi.mocked(fetchProfileAgents).mockImplementation(async () =>
      served === "Alpha" ? [agent("claude"), agent("opencode")] : [agent("claude")],
    );
    vi.mocked(fetchSettings).mockImplementation(async (p) => {
      const own = { ...settings(p!), ...(step === "image" && { sandbox: sandbox(p!) }) };
      if (p === "Alpha") return alphaPending ? new Promise<never>(() => {}) : (own as never);
      return beta && ({ ...own, session: { ...own.session, ...beta } } as never);
    });
    vi.mocked(fetchProjects).mockImplementation(async ({ profile }) =>
      profile === "Alpha"
        ? [{ name: "proj", path: "/tmp/proj", scope: "global", pinned: false, overrides: { worktree_enabled: false } }]
        : [],
    );
    const view = () => (
      <SessionWizard
        onOpenSettingsTab={onOpenSettingsTab}
        servedProfile={served}
        onClose={vi.fn()}
        onCreated={vi.fn()}
        onOpenCreating={onOpenCreating}
        // No Agent: a prefilled one would outrank the Profile default. No path: the only Project is picked.
        prefill={step === "autoProject" ? {} : { path: "/tmp/proj" }}
      />
    );
    const { rerender } = render(view());
    const launchButton = () => screen.getByText(/Launch session/).closest("button")!;
    if (alphaPending) {
      // Alpha's project override is seeded while its defaults are still loading.
      await waitFor(() => expect(fetchProjects).toHaveBeenCalledWith(expect.objectContaining({ profile: "Alpha" })));
      await act(async () => {});
    } else await waitFor(() => expect(launchButton().disabled).toBe(false));
    // Alpha's project turns Worktree off; turning it on marks the form edited.
    if (step === "edit") fireEvent.click(screen.getByRole("switch", { name: "Create a worktree" }));
    served = "Beta";
    rerender(view());
    if (step === "image") {
      // The Sandbox row shows the image the create sends.
      const row = screen.getByTestId("wizard-sandbox-row");
      await waitFor(() => expect(row.textContent).toContain("default image"));
      expect(row.textContent).not.toContain("custom:1");
      return;
    }
    if (!sent) {
      const failure = "Could not load the defaults for profile Beta. Choose a Profile to retry.";
      await screen.findByText(failure);
      await chooseProfile("");
      await screen.findByText(failure);
      expect(launchButton().disabled).toBe(true);
      return;
    }
    await waitFor(() => expect(fetchSettings).toHaveBeenCalledWith("Beta"));
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalled());
    expect(payload()).toMatchObject(sent);
  });

  it("holds a pick whose defaults fail when Alpha's first load lands during it", async () => {
    vi.mocked(fetchProfiles).mockResolvedValueOnce(profiles as never);
    const alpha = Promise.withResolvers<Awaited<ReturnType<typeof fetchSettings>>>();
    const beta = Promise.withResolvers<Awaited<ReturnType<typeof fetchSettings>>>();
    vi.mocked(fetchSettings).mockImplementation((p) => (p === "Alpha" ? alpha.promise : beta.promise));
    renderWizard({ path: "/tmp/proj", tool: "claude" }, "Alpha");
    await screen.findByText("Profile");
    open("Profile");
    fireEvent.click(screen.getByRole("radio", { name: /Beta/ }));
    await act(async () => alpha.resolve(settings("Alpha") as never));
    await act(async () => beta.resolve(null));
    await screen.findByText("Could not load the defaults for profile Beta. Choose a Profile to retry.");
    expect(screen.getByText(/Launch session/).closest("button")!.disabled).toBe(true);
  });

  it("loads the Profile served when a Server default pick lands after a Daemon change", async () => {
    vi.mocked(fetchProfiles).mockResolvedValueOnce(profiles as never);
    const late = Promise.withResolvers<Awaited<ReturnType<typeof fetchSettings>>>();
    let hold = false;
    vi.mocked(fetchSettings).mockImplementation(async (p) =>
      p === "Alpha" && hold ? late.promise : (settings(p!) as never),
    );
    const view = (served: string) => (
      <SessionWizard
        onOpenSettingsTab={onOpenSettingsTab}
        servedProfile={served}
        onClose={vi.fn()}
        onCreated={vi.fn()}
        onOpenCreating={onOpenCreating}
        prefill={{ path: "/tmp/proj", tool: "claude" }}
      />
    );
    const { rerender } = render(view("Alpha"));
    await chooseProfile("Main");
    hold = true;
    open("Profile");
    fireEvent.click(screen.getByRole("radio", { name: /Server default/ }));
    rerender(view("Beta"));
    await act(async () => late.resolve(settings("Alpha") as never));
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalled());
    expect(payload()).toMatchObject({ profile: "Beta", yolo_mode: true });
  });

  describe("a Server default pick", () => {
    const launchButton = () => screen.getByText(/Launch session/).closest("button")!;
    const pick = (name: RegExp) => {
      open("Profile");
      fireEvent.click(screen.getByRole("radio", { name }));
    };
    /** Serves Alpha, and holds each settings read of `held.profile` until `release`. */
    const start = async (props: Partial<ComponentProps<typeof SessionWizard>>) => {
      vi.mocked(fetchProfiles).mockResolvedValueOnce(profiles as never);
      const held = { profile: "", release: () => {} };
      vi.mocked(fetchSettings).mockImplementation(async (p) => {
        if (p === held.profile) await new Promise<void>((r) => (held.release = r));
        return { ...settings(p!), session: { ...settings(p!).session, default_tool: "claude" } } as never;
      });
      vi.mocked(fetchProfileAgents).mockResolvedValue([agent("claude"), agent("opencode")]);
      render(
        <SessionWizard
          onOpenSettingsTab={onOpenSettingsTab}
          servedProfile="Alpha"
          onClose={vi.fn()}
          onCreated={vi.fn()}
          onOpenCreating={onOpenCreating}
          {...props}
        />,
      );
      await screen.findByText("Profile");
      return held;
    };

    it("releases Launch when it supersedes a pick still loading", async () => {
      const held = await start({ prefill: { path: "/tmp/proj", tool: "claude" } });
      await waitFor(() => expect(launchButton().disabled).toBe(false));
      held.profile = "Beta";
      pick(/Beta/);
      await waitFor(() => expect(launchButton().disabled).toBe(true));
      pick(/Server default/);
      await waitFor(() => expect(launchButton().disabled).toBe(false));
    });

    it("holds Launch while it resets, and keeps an edit made meanwhile", async () => {
      const held = await start({ prefill: { path: "/tmp/proj", tool: "claude" } });
      await chooseProfile("Alpha");
      fireEvent.click(screen.getByRole("switch", { name: "Yolo mode" }));
      const confirm = vi.spyOn(window, "confirm").mockReturnValue(true);
      onTestFinished(() => confirm.mockRestore());
      held.profile = "Alpha";
      pick(/Server default/);
      await act(async () => {});
      const heldDuringReset = launchButton().disabled;
      fireEvent.click(screen.getByRole("switch", { name: "Create a worktree" }));
      await act(async () => held.release());
      await launch();
      await waitFor(() => expect(createSession).toHaveBeenCalled());
      expect({ heldDuringReset, ...payload() }).toMatchObject({
        heldDuringReset: true,
        yolo_mode: false,
        worktree_enabled: false,
      });
    });

    it.each([
      ["a prefilled Agent", { prefill: { path: "/tmp/proj", tool: "opencode" } }],
      [
        "a form reopened from a failure",
        {
          restore: {
            data: { ...initialData, path: "/tmp/proj", tool: "opencode" },
            failure: { code: "create_failed", stage: "preparing", message: "boom", reference: null },
          },
        },
      ],
    ])("applies the served Profile's defaults over %s", async (_, props) => {
      await start(props as never);
      await chooseProfile("Beta");
      await chooseProfile("");
      await launch();
      await waitFor(() => expect(createSession).toHaveBeenCalled());
      expect(payload()).toMatchObject({ profile: "Alpha", yolo_mode: false, tool: "claude" });
    });
  });

  // Every way a Profile's defaults reach the form: the first load, a pick, and a change of the served Profile, each
  // read in time, late, failed or superseded. Only Beta turns Yolo on, so a value from another Profile shows.
  describe("each path of a Profile load", () => {
    const sent = { data: { ...initialData, path: "/tmp/proj", tool: "claude", yoloMode: true, profile: "Alpha" } };
    const restore = { ...sent, failure: { code: "create_failed", stage: "preparing", message: "x", reference: null } };
    const launchButton = () => screen.getByText(/Launch session/).closest("button")!;
    const flush = () => act(async () => {});
    const form = async (props: object, late: string[], failing: string[]) => {
      const reads = {
        late: new Set(late),
        failing: new Set(failing),
        noProjects: false,
        release: [] as (() => void)[],
      };
      vi.mocked(fetchProfiles).mockResolvedValueOnce(profiles as never);
      vi.mocked(fetchProfileAgents).mockResolvedValue([agent("claude"), agent("opencode")]);
      vi.mocked(fetchSettings).mockImplementation(async (p) => {
        if (reads.late.has(p!)) await new Promise<void>((r) => reads.release.push(r));
        return reads.failing.has(p!) ? null : (settings(p!) as never);
      });
      // Beta's Project turns Worktree off; every Profile's own default is on.
      vi.mocked(fetchProjects).mockImplementation(async ({ profile }) => {
        if (reads.noProjects) return null;
        const overrides = profile === "Beta" ? { worktree_enabled: false } : undefined;
        return [{ name: "proj", path: "/tmp/proj", scope: "global", pinned: false, overrides }] as never;
      });
      const confirm = vi.spyOn(window, "confirm").mockReturnValue(true);
      onTestFinished(() => confirm.mockRestore());
      const view = (served?: string) => (
        <SessionWizard
          onOpenSettingsTab={onOpenSettingsTab}
          servedProfile={served}
          onRetryServedProfile={async () => {}}
          onClose={vi.fn()}
          onCreated={vi.fn()}
          onOpenCreating={onOpenCreating}
          prefill={{ path: "/tmp/proj" }}
          {...props}
        />
      );
      const { rerender } = render(view("Alpha"));
      await screen.findByText("Profile");
      await flush();
      return {
        reads,
        serve: async (p?: string) => (rerender(view(p)), flush()),
        pick: async (p: string) => {
          open("Profile");
          fireEvent.click(screen.getByRole("radio", { name: p ? new RegExp(p) : /Server default/ }));
          await flush();
        },
        toggle: (name: string) => fireEvent.click(screen.getByRole("switch", { name })),
        agent: (name: string) => {
          fireEvent.click(screen.getByTestId("wizard-agent-row"));
          fireEvent.click(screen.getByRole("button", { name: new RegExp(`^${name}`) }));
          fireEvent.click(screen.getByRole("button", { name: "Done" }));
        },
        settle: async () => (reads.late.clear(), reads.release.forEach((r) => r()), flush()),
      };
    };
    type Form = Awaited<ReturnType<typeof form>>;
    const HELD = null;
    const YOLO = "Yolo mode";
    const prefill = { path: "/tmp/proj", tool: "claude", yoloMode: true };

    it.each<[string, object, (f: Form) => Promise<unknown>, object | null, { late?: string; failing?: string }?]>([
      // First load
      [
        "first load fails: the form's own values can launch",
        {},
        async () => {},
        { yolo_mode: false },
        { failing: "Alpha" },
      ],
      // A pick
      ["pick read in time", {}, (f) => f.pick("Beta"), { profile: "Beta", yolo_mode: true, worktree_enabled: false }],
      ["pick fails before the first load settles", {}, (f) => f.pick("Beta"), HELD, { late: "Alpha", failing: "Beta" }],
      ["pick fails over another Profile", {}, (f) => f.pick("Beta"), HELD, { failing: "Beta" }],
      [
        "pick fails for the Profile already picked",
        {},
        async (f) => (await f.pick("Main"), f.reads.failing.add("Main"), f.pick("Main")),
        HELD,
      ],
      [
        "failed pick is retried",
        {},
        async (f) => (await f.pick("Beta"), f.reads.failing.clear(), f.pick("Beta")),
        { profile: "Beta", yolo_mode: true },
        { failing: "Beta" },
      ],
      [
        "pick without its Project lookup changes nothing",
        {},
        async (f) => ((f.reads.noProjects = true), f.pick("Beta")),
        { profile: "Alpha", yolo_mode: false },
      ],
      [
        "pick superseded by another pick",
        {},
        async (f) => (await f.pick("Beta"), await f.pick("Main"), f.settle()),
        { profile: "Main", yolo_mode: false, worktree_enabled: true },
        { late: "Beta" },
      ],
      [
        "pick superseded by Server default while no Profile is served",
        {},
        async (f) => (await f.serve(), await f.pick("Beta"), await f.pick(""), await f.serve("Alpha"), f.settle()),
        { profile: "Alpha", yolo_mode: false },
        { late: "Beta" },
      ],
      [
        "edits made before a pick are reset, those made during it stay",
        {},
        async (f) => {
          f.toggle("Create a worktree");
          await f.pick("Main");
          f.toggle(YOLO);
          f.agent("opencode");
          await f.settle();
        },
        { profile: "Main", yolo_mode: true, tool: "opencode", worktree_enabled: true },
        { late: "Main" },
      ],
      // Server default
      [
        "Server default fails over another Profile",
        {},
        async (f) => (await f.pick("Beta"), f.reads.failing.add("Alpha"), f.pick("")),
        HELD,
      ],
      [
        "Server default fails after the served Profile changed during it",
        {},
        async (f) => {
          await f.pick("Main");
          f.reads.late.add("Alpha");
          await f.pick("");
          await f.serve("Beta");
          await f.settle();
        },
        HELD,
        { failing: "Beta" },
      ],
      [
        "Server default with none served, then a failed read",
        {},
        async (f) => (
          await f.pick("Beta"),
          await f.serve(),
          await f.pick(""),
          f.reads.failing.add("Main"),
          f.serve("Main")
        ),
        HELD,
      ],
      [
        "Server default with none served keeps an edit made meanwhile",
        {},
        async (f) => (await f.pick("Main"), await f.serve(), await f.pick(""), f.toggle(YOLO), f.serve("Alpha")),
        { profile: "Alpha", yolo_mode: true },
      ],
      [
        "Server default with none served resets a reopened form",
        { prefill: undefined, restore },
        async (f) => (await f.pick("Beta"), await f.serve(), await f.pick(""), f.serve("Alpha")),
        { profile: "Alpha", yolo_mode: false },
      ],
      [
        "failed Server default on a reopened form, then another Profile served",
        { prefill: undefined, restore },
        async (f) => (await f.pick("Beta"), f.reads.failing.add("Alpha"), await f.pick(""), f.serve("Main")),
        { profile: "Main", yolo_mode: false },
      ],
      // The served Profile changes
      [
        "served change leaves a picked Profile alone",
        {},
        async (f) => (await f.pick("Main"), f.serve("Beta")),
        { profile: "Main", yolo_mode: false, worktree_enabled: true },
      ],
      [
        "served change comes back while it loads: Launch waits for the reload",
        {},
        async (f) => (f.reads.late.add("Beta").add("Alpha"), await f.serve("Beta"), f.serve("Alpha")),
        HELD,
      ],
      [
        "served change comes back while it loads: its own values return",
        {},
        async (f) => (f.reads.late.add("Beta"), await f.serve("Beta"), await f.serve("Alpha"), f.settle()),
        { yolo_mode: false, worktree_enabled: true },
      ],
      [
        "the same Profile is served again and fails to load: its values stand",
        {},
        async (f) => (f.reads.failing.add("Alpha"), await f.serve(), f.serve("Alpha")),
        { yolo_mode: false },
      ],
      [
        "served change keeps what a reopened form sent, and where",
        { prefill: undefined, restore },
        (f) => f.serve("Main"),
        { profile: "Alpha", yolo_mode: true },
      ],
      [
        "served change after a reset replaces a reopened form",
        { prefill: undefined, restore },
        async (f) => (await f.pick("Beta"), await f.pick(""), f.serve("Beta")),
        { yolo_mode: true, worktree_enabled: false },
      ],
      ["served change keeps prefilled values", { prefill }, (f) => f.serve("Main"), { yolo_mode: true }],
      [
        "served change keeps a prefilled Worktree choice",
        { prefill: { path: "/tmp/proj", worktreeEnabled: false } },
        (f) => f.serve("Main"),
        { worktree_enabled: false },
      ],
      [
        "served change after a reset does not bring prefilled values back",
        { prefill },
        async (f) => (await f.pick("Main"), await f.pick(""), f.serve("Main")),
        { yolo_mode: false },
      ],
      [
        "served change replaces a value edited before a reset",
        {},
        async (f) => (f.toggle(YOLO), await f.pick(""), f.toggle("Create a worktree"), f.serve("Beta")),
        { yolo_mode: true },
      ],
    ])("%s", async (_, props, steps, sends, reads = {}) => {
      const f = await form(props, reads.late ? [reads.late] : [], reads.failing ? [reads.failing] : []);
      await steps(f);
      await flush();
      expect(launchButton().disabled).toBe(sends === HELD);
      if (sends === HELD) return;
      await launch();
      await waitFor(() => expect(createSession).toHaveBeenCalled());
      expect(payload()).toMatchObject(sends);
    });
  });

  // Alpha and Beta differ in every input a Profile sets. However Beta becomes the form's Profile, what Alpha left on
  // an unedited form must not show: it sends what a form opened on Beta sends.
  describe("a form that reaches Beta sends what one opened on Beta sends", () => {
    const own = {
      Alpha: {
        session: { yolo_mode_default: true, default_tool: "opencode" },
        sandbox: { enabled_by_default: true, default_image: "alpha:1", environment: ["A=1"] },
        worktree: { enabled: true, workspace_by_default: true },
        acp: {
          structured_view: "structured",
          acp_defaults: { opencode: { model: "a-model", effort: "high" }, claude: { model: "a-claude" } },
        },
      },
      bare: { session: {}, sandbox: {}, worktree: {}, acp: { structured_view: "structured" } },
      bareSandbox: {
        session: {},
        sandbox: { enabled_by_default: true },
        worktree: { enabled: true },
        acp: { structured_view: "terminal" },
      },
      full: {
        session: { yolo_mode_default: false, default_tool: "codex" },
        sandbox: { enabled_by_default: true, default_image: "beta:1", environment: ["B=1"] },
        worktree: { enabled: true, workspace_by_default: false },
        acp: { structured_view: "structured", acp_defaults: { codex: { model: "b-model", effort: "low" } } },
      },
    };
    type Beta = "bare" | "bareSandbox" | "full";
    const flush = () => act(async () => {});
    const form = async (beta: Beta, first: string | undefined, props: object = {}) => {
      const failing = new Set<string>();
      let served = first;
      vi.mocked(fetchDockerStatus).mockResolvedValue({ available: true, runtime: "docker", runtime_name: "Docker" });
      onTestFinished(() => {
        vi.mocked(fetchDockerStatus).mockResolvedValue({ available: false, runtime: "docker", runtime_name: "Docker" });
      });
      vi.mocked(fetchVolumeIgnoresPreview).mockResolvedValue(null);
      vi.mocked(fetchProfiles).mockResolvedValueOnce(profiles as never);
      // Only Beta offers the remembered codex, and only Alpha gemini.
      localStorage.setItem("aoe-acp-last-tool", "codex");
      vi.mocked(fetchProfileAgents).mockImplementation(async (p) =>
        ["claude", "opencode", (p ?? served) === "Beta" ? "codex" : "gemini"].map((name) => agent(name)),
      );
      const confirm = vi.spyOn(window, "confirm").mockReturnValue(true);
      onTestFinished(() => confirm.mockRestore());
      vi.mocked(fetchSettings).mockImplementation(async (p) =>
        failing.has(p!) ? null : (own[p === "Beta" ? beta : "Alpha"] as never),
      );
      vi.mocked(fetchProjects).mockImplementation(async ({ profile }) => [
        {
          name: "proj",
          path: "/tmp/proj",
          scope: "global",
          pinned: false,
          overrides: profile === "Beta" ? undefined : { worktree_enabled: true, default_tool: "opencode" },
        } as never,
      ]);
      const view = (check?: "checking" | "failed") => (
        <SessionWizard
          onOpenSettingsTab={onOpenSettingsTab}
          servedProfile={served}
          servedProfileCheck={check}
          onRetryServedProfile={async () => {}}
          onClose={vi.fn()}
          onCreated={vi.fn()}
          onOpenCreating={onOpenCreating}
          prefill={{ path: "/tmp/proj" }}
          {...props}
        />
      );
      const { rerender } = render(view());
      await flush();
      return {
        failing,
        chooseGemini: () => {
          fireEvent.click(screen.getByTestId("wizard-agent-row"));
          fireEvent.click(screen.getByRole("button", { name: /^gemini/ }));
          fireEvent.click(screen.getByRole("button", { name: "Done" }));
        },
        serve: async (p?: string, check?: "checking" | "failed") => ((served = p), rerender(view(check)), flush()),
        pick: async (p: string) => {
          open("Profile");
          fireEvent.click(screen.getByRole("radio", { name: p ? new RegExp(p) : /Server default/ }));
          await flush();
        },
        sent: async () => {
          await flush();
          const at = createSession.mock.calls.length;
          await launch();
          await waitFor(() => expect(createSession.mock.calls.length).toBe(at + 1));
          const { idempotency_key: _, profile: __, ...rest } = payload(at);
          cleanup();
          return rest;
        },
      };
    };
    type Form = Awaited<ReturnType<typeof form>>;
    it.each<[string, string | undefined, (f: Form) => Promise<unknown>]>([
      ["picked", "Alpha", (f) => f.pick("Beta")],
      ["served next", "Alpha", (f) => f.serve("Beta")],
      [
        "served after a failed check",
        "Alpha",
        async (f) => (await f.serve("Alpha", "failed"), await f.serve(undefined, "failed"), f.serve("Beta")),
      ],
      ["served again", "Beta", async (f) => (await f.serve("Alpha"), f.serve("Beta"))],
      ["served by a Server default pick", "Beta", async (f) => (await f.pick("Alpha"), f.pick(""))],
      [
        "served late, after a Server default pick",
        "Alpha",
        async (f) => (await f.pick("Alpha"), await f.serve(), await f.pick(""), f.serve("Beta")),
      ],
      [
        "picked again after a failed read",
        "Alpha",
        async (f) => (f.failing.add("Beta"), await f.pick("Beta"), f.failing.clear(), f.pick("Beta")),
      ],
      [
        "served, its read failed, and a pick retried",
        "Alpha",
        async (f) => (f.failing.add("Beta"), await f.serve("Beta"), f.failing.clear(), f.pick("")),
      ],
      [
        "served late, with an Agent chosen meanwhile",
        "Alpha",
        async (f) => (await f.pick("Alpha"), await f.serve(), await f.pick(""), f.chooseGemini(), f.serve("Beta")),
      ],
    ])("%s", async (_, first, steps) => {
      for (const beta of ["bare", "bareSandbox", "full"] as const) {
        const fresh = await (await form(beta, "Beta")).sent();
        const f = await form(beta, first);
        await steps(f);
        expect.soft(await f.sent(), beta).toEqual(fresh);
        if (first !== "Alpha") continue;
        // An Agent only Alpha offers goes the same way, chosen or not.
        const chosen = await form(beta, first);
        chosen.chooseGemini();
        await steps(chosen);
        expect.soft(await chosen.sent(), beta + ", Agent chosen").toEqual(fresh);
      }
    });
    it.each<[string, (f: Form) => Promise<unknown>]>([
      ["served next", (f) => f.serve("Beta")],
      [
        "failed, then retried",
        async (f) => (
          f.failing.add("Beta"),
          await f.serve("Beta"),
          f.failing.clear(),
          fireEvent.click(screen.getByRole("button", { name: "Retry defaults" })),
          flush()
        ),
      ],
    ])("title-only, %s", async (_, steps) => {
      for (const beta of ["bare", "bareSandbox", "full"] as const) {
        const fresh = await (await form(beta, "Beta", { nameOnly: true, prefill: undefined })).sent();
        const f = await form(beta, "Alpha", { nameOnly: true, prefill: undefined });
        await steps(f);
        expect.soft(await f.sent(), beta).toEqual(fresh);
      }
    });
  });

  describe("a launch paused before its first send", () => {
    const stale = /The server's Profile changed or is being checked/;
    const onRetryServedProfile = vi.fn(async () => {});
    const origin = (profile: string) => ({ bootId: "boot-1", profile });
    const flush = () => act(async () => {});
    const offer = { plugin_id: "p", plugin_version: "1", tool: "claude", targets: [], is_update: false };
    /** Launches a sandboxed form on Beta, which alone turns Yolo on, with `pause` holding it. */
    const launched = async (pause: () => void, profile?: string) => {
      vi.mocked(fetchDockerStatus).mockResolvedValue({ available: true, runtime: "docker", runtime_name: "Docker" });
      vi.mocked(fetchVolumeIgnoresPreview).mockResolvedValue(null);
      onTestFinished(() => {
        vi.mocked(fetchDockerStatus).mockResolvedValue({ available: false, runtime: "docker", runtime_name: "Docker" });
        vi.mocked(fetchVolumeIgnoresPreview).mockResolvedValue(null);
      });
      vi.mocked(fetchSettings).mockImplementation(async (p) => settings(p!) as never);
      pause();
      const view = (served: string, check?: "checking") => (
        <SessionWizard
          onOpenSettingsTab={onOpenSettingsTab}
          servedProfile={served}
          servedProfileCheck={check}
          onRetryServedProfile={onRetryServedProfile}
          onClose={vi.fn()}
          onCreated={vi.fn()}
          onOpenCreating={onOpenCreating}
          prefill={{ path: "/tmp/proj", useSandbox: true, profile }}
        />
      );
      const { rerender } = render(view("Beta"));
      await launch();
      await flush();
      return async (served: string, check?: "checking") => (rerender(view(served, check)), flush());
    };
    const globs = () =>
      vi.mocked(fetchVolumeIgnoresPreview).mockResolvedValue({
        acknowledged: false,
        globs: [{ pattern: "x/*", matched_paths: ["x/a"] }],
      } as never);

    it.each<[string, () => void, string, number]>([
      ["volume", globs, "Proceed", 0],
      [
        "extension",
        () => void vi.mocked(fetchAgentExtensionOffer).mockResolvedValueOnce({ ok: true, offer } as never),
        "Install",
        0,
      ],
      [
        "hook trust",
        () => void createSession.mockResolvedValueOnce({ ok: false, hooksNeedTrust: {} }),
        "Trust and create",
        1,
      ],
    ])("drops its %s confirmation when another Profile is served", async (_, pause, button, refused) => {
      const serve = await launched(pause);
      await screen.findByRole("button", { name: button });
      await serve("Alpha");
      expect(screen.queryByRole("button", { name: button })).toBeNull();
      await screen.findByText(stale);
      expect(createSession).toHaveBeenCalledTimes(refused);
      expect(decideAgentExtension).not.toHaveBeenCalled();
      vi.mocked(fetchVolumeIgnoresPreview).mockResolvedValue(null);
      await launch();
      await waitFor(() => expect(createSession).toHaveBeenCalledTimes(refused + 1));
      expect(payload(refused)).toMatchObject({ yolo_mode: false });
    });

    it("isn't sent while the served Profile is being checked", async () => {
      const serve = await launched(globs);
      await serve("Beta", "checking");
      fireEvent.click(screen.getByRole("button", { name: "Proceed" }));
      await screen.findByText(stale);
      expect(createSession).not.toHaveBeenCalled();
    });

    it("isn't sent when another Profile is served after the last confirmation", async () => {
      const boot = Promise.withResolvers<{ bootId: string; profile: string }>();
      const serve = await launched(() => void vi.mocked(fetchCreateOrigin).mockReturnValueOnce(boot.promise));
      await serve("Alpha");
      await act(async () => boot.resolve(origin("Beta")));
      await screen.findByText(stale);
      expect(createSession).not.toHaveBeenCalled();
    });

    // The later Launch pauses on the same dialog, which the late answer must leave alone.
    it.each<[string, (late: Promise<never>) => void, string]>([
      [
        "extension decision",
        (late) => {
          vi.mocked(fetchAgentExtensionOffer).mockResolvedValue({ ok: true, offer } as never);
          vi.mocked(decideAgentExtension).mockReturnValueOnce(late);
        },
        "Install",
      ],
      [
        "volume acknowledgement",
        (late) => (globs(), void vi.mocked(markVolumeIgnoresGlobsAcknowledged).mockReturnValueOnce(late)),
        "Proceed",
      ],
    ])("is forgotten when its %s answers after another Launch", async (_, hold, button) => {
      const late = Promise.withResolvers<never>();
      const serve = await launched(() => hold(late.promise));
      let delay = 0;
      const answer = async () => {
        await screen.findByRole("button", { name: button });
        // A spy restores to the clock under it, so each dialog passes its own delay.
        vi.spyOn(performance, "now").mockRestore();
        passAnswerDelay((delay += 1000));
        const again = screen.queryByRole("checkbox", { name: "Don't show this again" });
        if (again) fireEvent.click(again);
        fireEvent.click(screen.getByRole("button", { name: button }));
        await flush();
      };
      await answer();
      await serve("Alpha");
      await launch();
      await screen.findByRole("button", { name: button });
      await act(async () => late.resolve({ ok: true } as never));
      expect(screen.getByRole("button", { name: button })).toBeTruthy();
      expect(createSession).not.toHaveBeenCalled();
      await answer();
      await waitFor(() => expect(createSession).toHaveBeenCalledOnce());
      expect(payload()).toMatchObject({ yolo_mode: false });
    });

    it("stays cancelled when its Profile is served again before its answer", async () => {
      const late = Promise.withResolvers<never>();
      vi.mocked(markVolumeIgnoresGlobsAcknowledged).mockReturnValueOnce(late.promise);
      const serve = await launched(globs);
      fireEvent.click(screen.getByRole("checkbox", { name: "Don't show this again" }));
      fireEvent.click(screen.getByRole("button", { name: "Proceed" }));
      await serve("Alpha");
      await serve("Beta");
      await act(async () => late.resolve(undefined as never));
      expect(createSession).not.toHaveBeenCalled();
    });

    // The App learns of a restarted Daemon from its next poll, and a closed form learns nothing more.
    it("isn't sent when the Daemon that takes it serves another Profile than the form knows", async () => {
      await launched(() => void vi.mocked(fetchCreateOrigin).mockResolvedValueOnce(origin("Alpha")));
      await screen.findByText(stale);
      expect(createSession).not.toHaveBeenCalled();
      expect(onRetryServedProfile).toHaveBeenCalledOnce();
    });

    // The Daemon can change after the lookup answered, or the lookup can fail; the name decides where it goes.
    it.each<[string, () => void]>([
      ["the lookup answers", () => {}],
      ["the lookup fails", () => void vi.mocked(fetchCreateOrigin).mockResolvedValueOnce({ bootId: null })],
    ])("names its Profile when %s", async (_, pause) => {
      await launched(pause);
      await waitFor(() => expect(createSession).toHaveBeenCalledOnce());
      expect(payload()).toMatchObject({ profile: "Beta", yolo_mode: true });
      for (const read of [fetchVolumeIgnoresPreview, fetchAgentExtensionOffer])
        expect(JSON.stringify(vi.mocked(read).mock.calls[0])).toContain("Beta");
    });

    it("asks before a failed one is launched again on another Profile", async () => {
      const refused = { code: "create_failed", stage: "preparing", message: "boom", reference: null };
      const answer = Promise.withResolvers<unknown>();
      const serve = await launched(() => void createSession.mockReturnValueOnce(answer.promise));
      await serve("Alpha");
      // The refusal arrives once the form already shows the other Profile.
      await act(async () => answer.resolve({ ok: false, error: "boom", failure: refused }));
      const confirm = vi.spyOn(window, "confirm").mockReturnValueOnce(false).mockReturnValue(true);
      onTestFinished(() => confirm.mockRestore());
      const again = await screen.findByTestId("create-failure-try_again");
      fireEvent.click(again);
      await flush();
      expect(confirm).toHaveBeenCalledWith(expect.stringMatching(/"Beta".*"Alpha"/));
      expect(createSession).toHaveBeenCalledOnce();
      fireEvent.click(again);
      await waitFor(() => expect(createSession).toHaveBeenCalledTimes(2));
      expect(payload(1)).toMatchObject({ profile: "Alpha", yolo_mode: false });
    });

    it.each<[string, (late: Promise<never>) => void, unknown]>([
      ["boot-ID lookup", (late) => vi.mocked(fetchCreateOrigin).mockReturnValueOnce(late), origin("Beta")],
      ["extension offer", (late) => vi.mocked(fetchAgentExtensionOffer).mockReturnValueOnce(late), { ok: true }],
    ])("isn't sent when the form closes during its %s, and says so", async (_, hold, answer) => {
      const info = vi.fn();
      toastBus.handler = { push: vi.fn(), error: vi.fn(), info, openLink: vi.fn() };
      onTestFinished(() => void (toastBus.handler = null));
      const late = Promise.withResolvers<never>();
      await launched(() => void hold(late.promise));
      cleanup();
      await act(async () => late.resolve(answer as never));
      expect(createSession).not.toHaveBeenCalled();
      expect(info).toHaveBeenCalledExactlyOnceWith(expect.stringMatching(/closed before/));
    });

    it("goes on when it names its Profile", async () => {
      const serve = await launched(globs, "Beta");
      await serve("Alpha");
      fireEvent.click(screen.getByRole("button", { name: "Proceed" }));
      await waitFor(() => expect(createSession).toHaveBeenCalled());
      expect(payload()).toMatchObject({ profile: "Beta", yolo_mode: true });
    });

    it("is still retried once sent", async () => {
      const serve = await launched(() => void createSession.mockResolvedValueOnce({ ok: false, network: true }));
      await serve("Alpha");
      await waitFor(() => expect(createSession).toHaveBeenCalledTimes(2), { timeout: 3000 });
      expect(payload(1).idempotency_key).toBe(payload(0).idempotency_key);
    });
  });

  it("retries failed defaults from the title-only form", async () => {
    let fails = true;
    vi.mocked(fetchSettings).mockImplementation(async (p) => (p === "Beta" && fails ? null : (settings(p!) as never)));
    const view = (served: string) => (
      <SessionWizard servedProfile={served} onClose={vi.fn()} onCreated={vi.fn()} nameOnly />
    );
    const { rerender } = render(view("Alpha"));
    const launchButton = () => screen.getByText(/Launch session/).closest("button")!;
    await waitFor(() => expect(launchButton().disabled).toBe(false));
    rerender(view("Beta"));
    const retry = await screen.findByRole("button", { name: "Retry defaults" });
    expect(launchButton().disabled).toBe(true);
    fails = false;
    fireEvent.click(retry);
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalled());
    expect(payload()).toMatchObject({ yolo_mode: true });
  });

  it("retries the served Profile before its failed defaults in the title-only form", async () => {
    vi.mocked(fetchSettings).mockImplementation(async (p) => (p === "Beta" ? null : (settings(p!) as never)));
    const retryServed = vi.fn(async () => {});
    const view = (served: string, check?: "failed") => (
      <SessionWizard
        servedProfile={served}
        servedProfileCheck={check}
        onRetryServedProfile={retryServed}
        onClose={vi.fn()}
        onCreated={vi.fn()}
        nameOnly
      />
    );
    const { rerender } = render(view("Alpha"));
    await act(async () => {});
    rerender(view("Beta"));
    await screen.findByRole("button", { name: "Retry defaults" });
    rerender(view("Beta", "failed"));
    fireEvent.click(await screen.findByRole("button", { name: "Retry server profile" }));
    await act(async () => {});
    expect(retryServed).toHaveBeenCalledOnce();
    rerender(view("Beta"));
    expect(await screen.findByRole("button", { name: "Retry defaults" })).toBeTruthy();
  });

  it("waits for the served Profile's Agents in the title-only form, which can't change the Agent", async () => {
    const list = Promise.withResolvers<Awaited<ReturnType<typeof fetchProfileAgents>>>();
    vi.mocked(fetchProfileAgents).mockReturnValue(list.promise);
    render(<SessionWizard servedProfile="Alpha" onClose={vi.fn()} onCreated={vi.fn()} nameOnly />);
    await act(async () => {});
    expect(screen.getByText(/Launch session/).closest("button")!.disabled).toBe(true);
    await act(async () => list.resolve([agent("codex")]));
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalled());
    expect(payload()).toMatchObject({ tool: "codex" });
  });

  it("says why Launch waits when the title-only form has no Agent and the list fails", async () => {
    vi.mocked(fetchProfileAgents).mockResolvedValue(null);
    render(<SessionWizard servedProfile="Alpha" onClose={vi.fn()} onCreated={vi.fn()} nameOnly />);
    expect(await screen.findByText(/Couldn't load the agent list/)).toBeTruthy();
    expect(screen.getByText(/Launch session/).closest("button")!.disabled).toBe(true);
  });
});
// #4517: only a sandboxed launch has to wait on the Docker probe.
describe("SessionWizard Docker readiness", () => {
  const launchButton = () => screen.getByText(/Launch session/).closest("button") as HTMLButtonElement;
  const pendingProbe = () => {
    let answer!: (v: DockerStatusResponse) => void;
    vi.mocked(fetchDockerStatus).mockReturnValueOnce(new Promise((r) => (answer = r)));
    return (available: boolean) => answer({ available, runtime: "docker", runtime_name: "Docker" });
  };

  it("holds a sandboxed Launch for the probe, then reports an unavailable runtime", async () => {
    const answer = pendingProbe();
    vi.mocked(fetchProfileAgents).mockResolvedValue([agent("opencode")]);
    vi.mocked(fetchSettings).mockResolvedValueOnce({
      session: { default_tool: "opencode" },
      sandbox: {},
    } as never);
    renderWizard({ path: "/tmp/proj", sandboxEnabled: true });
    // The seeded defaults are applied, so only the Docker probe can still hold Launch.
    await waitFor(() => expect(screen.getByTestId("wizard-agent-row").textContent).toContain("opencode"));
    await act(async () => {});
    expect(launchButton().disabled).toBe(true);
    answer(false);
    await waitFor(() => expect(launchButton().disabled).toBe(false));
    fireEvent.click(launchButton());
    expect(await screen.findByText(/Sandbox unavailable: Docker is not running/)).toBeTruthy();
    expect(createSession).not.toHaveBeenCalled();
  });
});

describe("SessionWizard aoe tools reach", () => {
  it("sends no level by default and the picked one otherwise", async () => {
    renderWizard({ path: "/tmp/proj" });
    const row = await screen.findByTestId("wizard-mcp-access-row");
    expect(row.textContent).toContain("project, profile or global setting");
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload().mcp_access).toBeUndefined();
    cleanup();

    renderWizard({ path: "/tmp/proj" });
    fireEvent.click(await screen.findByRole("radio", { name: "Whole profile" }));
    expect(screen.getByTestId("wizard-mcp-access-row").textContent).toContain("every live session in its profile");
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(2));
    expect(payload(1)).toMatchObject({ mcp_access: "profile" });
  });
});

describe("SessionWizard Yolo mode", () => {
  const yolo = () => screen.getByRole("switch", { name: "Yolo mode" }) as HTMLButtonElement;
  const yoloRow = () => screen.getByTestId("wizard-yolo-row").textContent ?? "";
  const pickAgent = (name: string) => {
    fireEvent.click(screen.getByTestId("wizard-agent-row"));
    fireEvent.click(screen.getByRole("button", { name: new RegExp(`^${name}`) }));
    fireEvent.click(screen.getByRole("button", { name: "Done" }));
  };

  it("locks on for an agent that always runs in Yolo mode, and gives the value back after", async () => {
    vi.mocked(fetchProfileAgents).mockResolvedValue([
      agent("claude"),
      agent("pi", { always_yolo: true, acp_capable: false }),
    ]);
    vi.mocked(fetchSettings).mockResolvedValueOnce({
      session: { yolo_mode_default: false },
      sandbox: {},
    } as never);
    renderWizard({ path: "/tmp/proj", tool: "pi" });
    await waitFor(() => expect(yoloRow()).toContain("always on for pi"));
    expect(yolo().disabled).toBe(true);
    expect(yolo().getAttribute("aria-checked")).toBe("true");

    pickAgent("claude");
    await waitFor(() => expect(yoloRow()).toContain("asks before running commands"));
    expect(yolo().getAttribute("aria-checked")).toBe("false");
    expect(yolo().disabled).toBe(false);

    pickAgent("pi");
    await waitFor(() => expect(yoloRow()).toContain("always on for pi"));
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload()).toMatchObject({ tool: "pi", yolo_mode: false });
  });

  it("locks on for a custom agent with its own adapter only when its base runs that way", async () => {
    // A resolved structured runtime runs own-pi's adapter; a terminal one runs the Pi CLI it detects as.
    const ownPi = agent("own-pi", { kind: "custom", always_yolo: true, acp_always_yolo: false });
    vi.mocked(fetchProfileAgents).mockResolvedValue([agent("claude"), ownPi]);
    vi.mocked(fetchSettings).mockResolvedValueOnce({
      session: { yolo_mode_default: false },
      sandbox: {},
      acp: { structured_view: "structured" },
    } as never);
    renderWizard({ path: "/tmp/proj", tool: "own-pi" });
    await waitFor(() => expect(yoloRow()).toContain("asks before running commands"));
    expect(yolo().disabled).toBe(false);
    cleanup();
    vi.mocked(fetchSettings).mockResolvedValueOnce({
      session: { yolo_mode_default: false },
      sandbox: {},
      acp: { structured_view: "terminal" },
    } as never);
    renderWizard({ path: "/tmp/proj", tool: "own-pi" });
    await waitFor(() => expect(yoloRow()).toContain("always on for own-pi"));
    expect(yolo().disabled).toBe(true);
  });

  it("locks on for a built-in agent aliased to an always-Yolo adapter only in Structured view", async () => {
    const copilotAsPi = agent("copilot", {
      kind: "builtin",
      always_yolo: false,
      acp_always_yolo: true,
      acp_capable: false,
      acp_create_ready: true,
    });
    vi.mocked(fetchProfileAgents).mockResolvedValue([agent("claude"), copilotAsPi]);
    vi.mocked(fetchSettings).mockResolvedValueOnce({
      session: { yolo_mode_default: false },
      sandbox: {},
      acp: { structured_view: "terminal" },
    } as never);
    renderWizard({ path: "/tmp/proj", tool: "copilot" });
    await waitFor(() => expect(yoloRow()).toContain("asks before running commands"));
    expect(yolo().getAttribute("aria-checked")).toBe("false");
    expect(yolo().disabled).toBe(false);
    cleanup();

    vi.mocked(fetchSettings).mockResolvedValueOnce({
      session: { yolo_mode_default: false },
      sandbox: {},
      acp: { structured_view: "structured" },
    } as never);
    renderWizard({ path: "/tmp/proj", tool: "copilot" });
    await waitFor(() => expect(yoloRow()).toContain("always on for copilot"));
    expect(yolo().getAttribute("aria-checked")).toBe("true");
    expect(yolo().disabled).toBe(true);
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload()).toMatchObject({ tool: "copilot", yolo_mode: false });
  });

  const AGENTS = [agent("claude"), agent("pi", { always_yolo: true, acp_capable: false })];
  const launchButton = () => screen.getByText(/Launch session/).closest("button") as HTMLButtonElement;

  it("waits for the agent list before promising prompts or launching", async () => {
    let answer: (agents: typeof AGENTS) => void = () => {};
    vi.mocked(fetchProfileAgents).mockReturnValue(new Promise((resolve) => (answer = resolve)));
    vi.mocked(fetchSettings).mockResolvedValueOnce({
      session: { yolo_mode_default: false },
      sandbox: {},
    } as never);
    renderWizard({ path: "/tmp/proj", tool: "pi" });
    await waitFor(() => expect(fetchSettings).toHaveBeenCalled());
    // Let the profile defaults settle, which alone used to enable Launch.
    await act(async () => {});
    expect(yoloRow()).toContain("checking the agent…");
    expect(yoloRow()).not.toContain("asks before running commands");
    expect(launchButton().disabled).toBe(true);

    await act(async () => answer(AGENTS));
    expect(yoloRow()).toContain("always on for pi");
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload()).toMatchObject({ tool: "pi", yolo_mode: false });
  });
});

describe("SessionWizard Pull latest image first", () => {
  const IMAGE = "ghcr.io/x/sb:1";
  const UPDATE = {
    image: IMAGE,
    state: "available",
    remote_digest: "sha256:b",
    dismissed: false,
    pull_blocked: null,
    pull_command: `docker pull ${IMAGE}`,
    pull: { state: "idle" },
  };
  afterEach(() => {
    vi.mocked(fetchDockerStatus)
      .mockReset()
      .mockResolvedValue({ available: false, runtime: "docker", runtime_name: "Docker" });
    vi.mocked(fetchSandboxImageStatus).mockReset().mockResolvedValue(null);
    vi.mocked(fetchSettings).mockReset().mockResolvedValue({});
  });
  // The image comes from the settings' default, and only that image has a status.
  const open = (status: object) => {
    vi.mocked(fetchDockerStatus).mockResolvedValue({
      available: true,
      runtime: "docker",
      runtime_name: "Docker",
    });
    vi.mocked(fetchVolumeIgnoresPreview).mockResolvedValue(null);
    vi.mocked(fetchSettings).mockResolvedValue({
      sandbox: { default_image: IMAGE },
      acp: { structured_view: "structured" },
    } as never);
    vi.mocked(fetchSandboxImageStatus).mockImplementation(async (image) =>
      image === IMAGE ? (status as never) : null,
    );
    renderWizard({ path: "/tmp/proj", tool: "claude", sandboxEnabled: true });
  };
  const box = () => screen.findByRole("checkbox", { name: "Pull latest image first" }) as Promise<HTMLInputElement>;
  const pulledSignals = () => {
    const seen = vi.fn();
    window.addEventListener(SANDBOX_IMAGE_PULLED_EVENT, seen);
    onTestFinished(() => window.removeEventListener(SANDBOX_IMAGE_PULLED_EVENT, seen));
    return seen;
  };

  it.each([
    ["an update, checked by default", UPDATE, true],
    ["a dismissed update, unchecked", { ...UPDATE, dismissed: true }, false],
  ])("offers %s, and Launch sends what it says", async (_name, status, checked) => {
    const pulled = pulledSignals();
    open(status);
    expect((await box()).checked).toBe(checked);
    expect(screen.getByTestId("wizard-pull-latest").textContent).toContain(
      "Your image is out of date; Structured view Sessions may stop with an adapter error without it.",
    );
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledOnce());
    expect(payload(0).pull_latest_image).toBe(checked || undefined);
    // Only a create that pulled tells the update banner to ask again, naming the image its row showed.
    await waitFor(() => expect(pulled).toHaveBeenCalledTimes(checked ? 1 : 0));
    if (checked) expect((pulled.mock.calls[0][0] as CustomEvent).detail, "the pulled image").toBe(IMAGE);
  });

  // A refusal comes when pulling was turned off, or the image dropped from the config, after the dialog checked it.
  it.each<[string, "pulling_image" | null, string]>([
    [
      "sandbox_image_update_failed",
      "pulling_image",
      `Couldn't pull the latest Sandbox image ${IMAGE}. manifest unknown`,
    ],
    ["pull_disabled", null, "Pulling sandbox images from the web is off. Enable sandbox.allow_image_pull."],
    ["unknown_image", null, "Only a configured sandbox image can be checked or pulled"],
  ])(
    "a pull answered %s offers Launch with current image, resent without the pull under a new key",
    async (code, stage, message) => {
      createSession.mockResolvedValueOnce({
        ok: false,
        error: message,
        failure: { code, stage, message, reference: "3f9c1a2b-77d0-4e0b-9b1f-0d3b5c2a11a1" },
      });
      const pulled = pulledSignals();
      open(UPDATE);
      await box();
      await launch();
      const shown = await screen.findByTestId("create-failure");
      expect(shown.textContent).toContain("Couldn't pull the latest image");
      expect(shown.textContent).toContain("The session wasn't created.");
      expect(shown.textContent).toContain(message);
      expect(payload(0).pull_latest_image).toBe(true);

      fireEvent.click(screen.getByTestId("create-failure-launch_with_current_image"));
      await waitFor(() => expect(createSession).toHaveBeenCalledTimes(2));
      expect(payload(1).pull_latest_image).toBeUndefined();
      expect(payload(1).sandbox).toBe(true);
      expect(payload(1).idempotency_key).toBeTruthy();
      expect(payload(1).idempotency_key).not.toBe(payload(0).idempotency_key);
      expect((await box()).checked).toBe(false);
      expect(pulled).not.toHaveBeenCalled();
    },
  );
});

describe("SessionWizard create failures", () => {
  const failure = (code: string, stage: string | null, message: string) => ({
    ok: false,
    error: message,
    failure: { code, stage, message, reference: "3f9c1a2b-77d0-4e0b-9b1f-0d3b5c2a11a1" },
  });
  const UNAVAILABLE = failure(
    "sandbox_unavailable",
    "starting_container",
    "Docker isn't running, so the Sandbox can't start. Start Docker, then try again.",
  );
  const box = () => screen.getByTestId("create-failure");
  // A failed case must not leave a queued Docker answer for the next one.
  afterEach(() => {
    vi.mocked(fetchDockerStatus)
      .mockReset()
      .mockResolvedValue({ available: false, runtime: "docker", runtime_name: "Docker" });
    vi.mocked(fetchCreateProgress).mockResolvedValue(null);
  });
  const sandboxed = () => {
    vi.mocked(fetchDockerStatus).mockResolvedValueOnce({
      available: true,
      runtime: "docker",
      runtime_name: "Docker",
    });
    vi.mocked(fetchVolumeIgnoresPreview).mockResolvedValue(null);
    return renderWizard({ path: "/tmp/proj", tool: "claude", sandboxEnabled: true });
  };

  it.each([
    { approved: true, launches: 2 },
    { approved: false, launches: 1 },
  ])(
    "Allow and launch approves the hooks, then relaunches only once approved ($approved)",
    async ({ approved, launches }) => {
      createSession.mockResolvedValueOnce(failure("agent_hooks_not_approved", "starting", "not approved"));
      if (approved) createSession.mockResolvedValueOnce({ ok: true, session: { id: "s1" } });
      approveAgentHooks.mockResolvedValueOnce(approved ? null : "Confirm your passphrase, then allow again.");
      renderWizard({ path: "/tmp/proj", tool: "claude" });
      await launch();
      expect((await screen.findByTestId("create-failure")).textContent).toContain("Allow agent hooks to launch");
      fireEvent.click(screen.getByTestId("create-failure-allow_hooks"));
      await waitFor(() => expect(approveAgentHooks).toHaveBeenCalledOnce());
      await act(async () => {});
      expect(createSession).toHaveBeenCalledTimes(launches);
    },
  );

  it.each([
    ["a second click", 2],
    ["closing", 1],
    ["an edit", 1],
  ])(
    "Allow and launch approves once, and with %s during the approval sends %i creates in all",
    async (during, creates) => {
      createSession.mockResolvedValueOnce(failure("agent_hooks_not_approved", "starting", "not approved"));
      let approve!: (error: string | null) => void;
      approveAgentHooks.mockReturnValueOnce(new Promise((r) => (approve = r)));
      renderWizard({ path: "/tmp/proj", tool: "claude" });
      await launch();
      const allow = (await screen.findByTestId("create-failure-allow_hooks")) as HTMLButtonElement;
      fireEvent.click(allow);
      await waitFor(() => expect(approveAgentHooks).toHaveBeenCalledOnce());
      if (during === "a second click") {
        fireEvent.click(allow);
        expect(allow.disabled).toBe(true);
      } else if (during === "closing") cleanup();
      else fireEvent.click(screen.getByRole("switch", { name: "Yolo mode" }));
      await act(async () => approve(null));
      await act(async () => {});
      expect(approveAgentHooks).toHaveBeenCalledOnce();
      expect(createSession).toHaveBeenCalledTimes(creates);
    },
  );

  it.each(["Launch", "close"])("while Retry re-checks the runtime, %s sends no second create", async (during) => {
    createSession.mockResolvedValueOnce(UNAVAILABLE);
    sandboxed();
    await launch();
    let answer!: (v: DockerStatusResponse) => void;
    vi.mocked(fetchDockerStatus).mockReturnValueOnce(new Promise((r) => (answer = r)));
    const checks = vi.mocked(fetchDockerStatus).mock.calls.length;
    fireEvent.click(await screen.findByTestId("create-failure-retry_runtime"));
    await waitFor(() => expect(fetchDockerStatus).toHaveBeenCalledTimes(checks + 1));

    if (during === "Launch") {
      const button = screen.getByText(/Launch session/).closest("button") as HTMLButtonElement;
      expect(button.disabled).toBe(true);
      fireEvent.click(button);
      fireEvent.keyDown(window, { key: "Enter", metaKey: true });
      fireEvent.keyDown(window, { key: "Enter", ctrlKey: true });
      await act(async () => answer({ available: true, runtime: "docker", runtime_name: "Docker" }));
      // Retry's own resend is the only one.
      await waitFor(() => expect(createSession).toHaveBeenCalledTimes(2));
      await act(async () => {});
      expect(createSession).toHaveBeenCalledTimes(2);
    } else {
      cleanup();
      await act(async () => answer({ available: true, runtime: "docker", runtime_name: "Docker" }));
      await act(async () => {});
      expect(createSession).toHaveBeenCalledOnce();
    }
  });

  it("Launch without Sandbox sends the Session on the host under a fresh key", async () => {
    createSession.mockResolvedValueOnce(
      failure("sandbox_image_pull_failed", "starting_container", "Couldn't pull the Sandbox image ghcr.io/x/y:1."),
    );
    sandboxed();
    await launch();
    expect((await screen.findByTestId("create-failure")).textContent).toContain("ghcr.io/x/y:1");
    fireEvent.click(screen.getByTestId("create-failure-launch_without_sandbox"));
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(2));
    expect(payload(0).sandbox).toBeTruthy();
    expect(payload(1).sandbox).toBeFalsy();
    expect(payload(1).idempotency_key).toBeTruthy();
    expect(payload(1).idempotency_key).not.toBe(payload(0).idempotency_key);
  });

  it("Launch without Sandbox refuses rather than drop First message when the host adapter is missing", async () => {
    vi.mocked(fetchProfileAgents).mockResolvedValue([agent("claude", { acp_create_ready: false })]);
    createSession.mockResolvedValueOnce(
      failure("sandbox_image_pull_failed", "starting_container", "Couldn't pull the Sandbox image ghcr.io/x/y:1."),
    );
    sandboxed();
    const field = (await screen.findByLabelText("First message")) as HTMLTextAreaElement;
    await waitFor(() => expect(field.disabled).toBe(false));
    fireEvent.change(field, { target: { value: "fix it" } });
    await launch();
    await screen.findByTestId("create-failure");
    fireEvent.click(screen.getByTestId("create-failure-launch_without_sandbox"));
    await waitFor(() => expect(screen.getByTestId("session-wizard").textContent).toContain("leave out First message"));
    expect(createSession).toHaveBeenCalledTimes(1);
  });

  it("Launch without Sandbox confirms when host permissions change to Yolo", async () => {
    vi.mocked(fetchProfileAgents).mockResolvedValue([
      agent("own-pi", { kind: "custom", always_yolo: true, acp_always_yolo: false, acp_create_ready: false }),
    ]);
    vi.mocked(fetchDockerStatus).mockResolvedValueOnce({
      available: true,
      runtime: "docker",
      runtime_name: "Docker",
    });
    vi.mocked(fetchVolumeIgnoresPreview).mockResolvedValue(null);
    createSession.mockResolvedValueOnce(
      failure("sandbox_image_pull_failed", "starting_container", "Couldn't pull the Sandbox image ghcr.io/x/y:1."),
    );
    renderWizard({ path: "/tmp/proj", tool: "own-pi", sandboxEnabled: true });
    await launch();
    await screen.findByTestId("create-failure");
    const confirm = vi.spyOn(window, "confirm").mockReturnValueOnce(false).mockReturnValueOnce(true);
    onTestFinished(() => confirm.mockRestore());
    fireEvent.click(screen.getByTestId("create-failure-launch_without_sandbox"));
    await act(async () => {});
    expect(confirm).toHaveBeenCalledWith(expect.stringContaining("Yolo mode"));
    expect(createSession).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByTestId("create-failure-launch_without_sandbox"));
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(2));
    expect(payload(1).sandbox).toBeFalsy();
  });

  it("Launch without Sandbox refuses rather than drop Issue text from a custom-agent suggestion", async () => {
    vi.mocked(fetchProfileAgents).mockResolvedValue([
      agent("own-pi", { kind: "custom", always_yolo: true, acp_always_yolo: false, acp_create_ready: false }),
    ]);
    vi.mocked(fetchDockerStatus).mockResolvedValueOnce({
      available: true,
      runtime: "docker",
      runtime_name: "Docker",
    });
    vi.mocked(fetchVolumeIgnoresPreview).mockResolvedValue(null);
    createSession.mockResolvedValueOnce(
      failure("sandbox_image_pull_failed", "starting_container", "Couldn't pull the Sandbox image ghcr.io/x/y:1."),
    );
    renderWizard({
      path: "/tmp/proj",
      tool: "own-pi",
      sandboxEnabled: true,
      source: { label: "GitHub", title: "Fix", url: "https://example.test/issues/1", text: "issue body" },
    });
    fireEvent.click(await screen.findByRole("switch", { name: "Add the issue text to the prompt" }));
    await launch();
    await screen.findByTestId("create-failure");
    fireEvent.click(screen.getByTestId("create-failure-launch_without_sandbox"));
    await waitFor(() => expect(screen.getByTestId("session-wizard").textContent).toContain("leave out First message"));
    expect(createSession).toHaveBeenCalledTimes(1);
  });

  it("Create without setup resends with skip_on_create under a new key, and only that once", async () => {
    createSession
      .mockResolvedValueOnce(failure("hook_failed", "running_hooks", "An on_create hook exited with code 1."))
      .mockResolvedValueOnce(failure("create_failed", "starting", "The agent exited."));
    renderWizard();
    await launch();
    await screen.findByTestId("create-failure");
    expect(screen.getByTestId("create-failure-try_again").textContent).toBe("Try again");
    fireEvent.click(screen.getByTestId("create-failure-create_without_setup"));
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(2));
    expect(payload(0).skip_on_create).toBeUndefined();
    expect(payload(1).skip_on_create).toBe(true);
    expect(payload(1).idempotency_key).toBeTruthy();
    expect(payload(1).idempotency_key).not.toBe(payload(0).idempotency_key);
    // The skip was for that resend; trying again after another failure runs setup.
    await waitFor(() => expect(box().textContent).toContain("The agent exited."));
    fireEvent.click(screen.getByTestId("create-failure-try_again"));
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(3));
    expect(payload(2).skip_on_create).toBeUndefined();
  });

  it("Allow and launch after Create without setup still skips setup", async () => {
    createSession
      .mockResolvedValueOnce(failure("hook_failed", "running_hooks", "An on_create hook exited with code 1."))
      .mockResolvedValueOnce(failure("agent_hooks_not_approved", "starting", "not approved"))
      .mockResolvedValueOnce({ ok: true, session: { id: "s1" } });
    approveAgentHooks.mockResolvedValueOnce(null);
    renderWizard();
    await launch();
    await screen.findByTestId("create-failure");
    fireEvent.click(screen.getByTestId("create-failure-create_without_setup"));
    fireEvent.click(await screen.findByTestId("create-failure-allow_hooks"));
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(3));
    expect(payload(1).skip_on_create).toBe(true);
    expect(payload(2).skip_on_create).toBe(true);
  });

  /** Backgrounds a create that then fails with `sent`, and returns what Reopen hands the next wizard.
   *  `whileSending` runs after Launch, before the progress view replaces the form. */
  const backgroundFailure = async (
    sent: ReturnType<typeof failure>,
    tool = "claude",
    whileSending?: () => void,
    extra: Partial<WizardPrefill> = {},
    beforeLaunch?: () => void,
  ) => {
    const toastAction = vi.fn();
    toastBus.handler = {
      push: vi.fn(),
      error: vi.fn(),
      info: vi.fn(),
      openLink: vi.fn(),
      action: toastAction,
    };
    let finish!: (r: unknown) => void;
    createSession.mockReturnValueOnce(new Promise((r) => (finish = r)));
    const onReopenFailure = vi.fn();
    render(
      <SessionWizard
        onOpenSettingsTab={onOpenSettingsTab}
        servedProfile="default"
        onClose={vi.fn()}
        onCreated={vi.fn()}
        onOpenCreating={onOpenCreating}
        onCreatedInBackground={vi.fn()}
        onReopenFailure={onReopenFailure}
        prefill={{ path: "/tmp/proj", tool, ...extra }}
      />,
    );
    beforeLaunch?.();
    await launch();
    whileSending?.();
    await sessionOpens();
    await act(async () => finish(sent));
    await waitFor(() => expect(toastAction).toHaveBeenCalledOnce());
    toastBus.handler = null;
    const [message, label, reopen] = toastAction.mock.calls[0]!;
    reopen();
    cleanup();
    return { message, label, restore: onReopenFailure.mock.calls[0]![0] };
  };

  it("a background failure toasts its title and reference, and Reopen restores the box", async () => {
    const sent = failure(
      "working_dir_missing",
      "preparing",
      "The Working directory doesn't exist where the Daemon runs.",
    );
    const { message, label, restore } = await backgroundFailure(sent);
    expect(message).toBe(
      "Session was not created: The Working directory is missing. Reference 3f9c1a2b… · in debug.log",
    );
    expect(label).toBe("Reopen");
    expect(restore.failure).toEqual(sent.failure);
    expect(restore.data.path).toBe("/tmp/proj");

    render(
      <SessionWizard
        onOpenSettingsTab={onOpenSettingsTab}
        servedProfile="default"
        onClose={vi.fn()}
        onCreated={vi.fn()}
        restore={restore}
      />,
    );
    expect(box().textContent).toContain("The Working directory is missing");
    expect(screen.getByTestId("wizard-project-row").textContent).toContain("not found where the Daemon runs");
    fireEvent.click(screen.getByTestId("create-failure-choose_project"));
    expect(screen.getByText("Back")).toBeTruthy();
  });

  it("a form reopened after another Profile is served sends to the one it was launched on", async () => {
    const { restore } = await backgroundFailure(failure("create_failed", "preparing", "boom"));
    expect(payload().profile).toBe("default");
    render(
      <SessionWizard
        onOpenSettingsTab={onOpenSettingsTab}
        servedProfile="other"
        onClose={vi.fn()}
        onCreated={vi.fn()}
        restore={restore}
      />,
    );
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(2));
    expect(payload(1).profile).toBe("default");
  });
});

describe("SessionWizard initial prompt", () => {
  it("does not send a prefilled prompt from a name-only wizard, which never shows it", async () => {
    render(
      <SessionWizard
        servedProfile="default"
        onClose={vi.fn()}
        onCreated={vi.fn()}
        nameOnly
        prefill={{ title: "Fix it", initialPrompt: "provider draft" }}
      />,
    );
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload().initial_prompt).toBeUndefined();
  });
});

describe("SessionWizard First message", () => {
  const field = () => screen.queryByLabelText("First message") as HTMLTextAreaElement | null;
  const type = (text: string) => fireEvent.change(field()!, { target: { value: text } });
  const pickAgent = (name: string) => {
    fireEvent.click(screen.getByTestId("wizard-agent-row"));
    fireEvent.click(screen.getByRole("button", { name: new RegExp(`^${name}`) }));
    fireEvent.click(screen.getByRole("button", { name: "Done" }));
  };

  it.each<[string, () => void, boolean, string | undefined]>([
    ["sends nothing when left empty", () => {}, true, undefined],
    ["sends what was typed in Structured view", () => type("fix the test"), true, "fix the test"],
  ])("%s", async (_label, edit, shown, sent) => {
    vi.mocked(fetchProfileAgents).mockResolvedValue([agent("claude"), agent("aider", { acp_capable: false })]);
    renderWizard();
    // Held disabled until the agent list says which view; edits go to an enabled field.
    await waitFor(() => expect(field()?.disabled).toBe(false));
    edit();
    await waitFor(() => expect(!!field()).toBe(shown));
    if (shown) expect(field()!.value).toBe(sent ?? "");
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload().initial_prompt).toBe(sent);
  });

  it("hides the field for an agent without Structured view", async () => {
    vi.mocked(fetchProfileAgents).mockResolvedValue([agent("claude"), agent("aider", { acp_capable: false })]);
    renderWizard({ path: "/tmp/proj", tool: "aider" });
    await waitFor(() => expect(screen.getByTestId("wizard-agent-row").textContent).toContain("aider"));
    expect(field()).toBeNull();
  });

  it("holds a First message when a runtime switch to Terminal view makes it unsendable after settings load", async () => {
    vi.mocked(fetchProfileAgents).mockResolvedValue([agent("worker", { worker_only: true }), agent("claude")]);
    vi.mocked(fetchSettings).mockResolvedValue({ acp: { structured_view: "auto" } } as never);
    renderWizard({ path: "/tmp/proj", tool: "worker" });
    await waitFor(() => expect(field()?.disabled).toBe(false));
    type("fix the test");

    pickAgent("claude");
    await waitFor(() => expect(screen.getByTestId("wizard-prompt-held")).toBeTruthy());
    expect(field()?.value).toBe("fix the test");
    await launch();
    await waitFor(() =>
      expect(screen.getByTestId("session-wizard").textContent).toContain(
        "Copy it and clear First message to launch without it",
      ),
    );
    expect(createSession).not.toHaveBeenCalled();

    pickAgent("worker");
    await waitFor(() => expect(screen.queryByTestId("wizard-prompt-held")).toBeNull());
    fireEvent.click(screen.getByTestId("wizard-agent-row"));
    fireEvent.change(screen.getByLabelText("Command override"), { target: { value: "/usr/bin/worker" } });
    fireEvent.click(screen.getByRole("button", { name: "Done" }));
    await waitFor(() => expect(screen.getByTestId("wizard-prompt-held")).toBeTruthy());
    expect(field()?.value).toBe("fix the test");
  });

  it("hides in a terminal profile and sends nothing", async () => {
    vi.mocked(fetchSettings).mockResolvedValueOnce({ acp: { structured_view: "terminal" } } as never);
    renderWizard();
    await waitFor(() => expect(screen.getByTestId("wizard-agent-row").textContent).toContain("claude"));
    fireEvent.click(screen.getByTestId("wizard-more-options"));
    expect(field()).toBeNull();
  });

  it("sends an explicit worker view for a plain First message", async () => {
    renderWizard();
    await waitFor(() => expect(field()?.disabled).toBe(false));
    type("fix the test");
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload()).toMatchObject({ view: "structured", initial_prompt: "fix the test" });
  });

  it("holds a plain First message until the profile settings confirm the runtime", async () => {
    vi.mocked(fetchSettings).mockRejectedValue(new Error("offline"));
    renderWizard();
    await waitFor(() => expect(field()?.disabled).toBe(false));
    type("fix the test");
    await launch();
    await waitFor(() =>
      expect(screen.getByTestId("session-wizard").textContent).toContain("Couldn't confirm this Agent's runtime"),
    );
    expect(createSession).not.toHaveBeenCalled();
    expect(field()?.value).toBe("fix the test");
  });

  it("retries an initial settings failure without losing First message or edits", async () => {
    vi.mocked(fetchSettings).mockRejectedValueOnce(new Error("offline"));
    renderWizard();
    await waitFor(() => expect(field()?.disabled).toBe(false));
    type("fix the test");
    fireEvent.click(screen.getByRole("switch", { name: "Create a worktree" }));
    fireEvent.click(await screen.findByRole("button", { name: "Retry defaults" }));
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload()).toMatchObject({ initial_prompt: "fix the test", worktree_enabled: true });
  });

  it("keeps a held First message when retry recovers to Terminal view, and launches after discard", async () => {
    vi.mocked(fetchSettings)
      .mockRejectedValueOnce(new Error("offline"))
      .mockResolvedValue({ acp: { structured_view: "auto" } } as never);
    renderWizard();
    await waitFor(() => expect(field()?.disabled).toBe(false));
    type("fix the test");
    fireEvent.click(await screen.findByRole("button", { name: "Retry defaults" }));
    await waitFor(() => expect(screen.queryByRole("button", { name: "Retry defaults" })).toBeNull());
    await waitFor(() => expect(screen.getByTestId("wizard-prompt-held")).toBeTruthy());
    expect(field()?.value).toBe("fix the test");
    expect(field()?.disabled).toBe(false);
    await launch();
    await waitFor(() =>
      expect(screen.getByTestId("session-wizard").textContent).toContain(
        "Copy it and clear First message to launch without it",
      ),
    );
    expect(createSession).not.toHaveBeenCalled();
    expect(field()?.value).toBe("fix the test");
    fireEvent.click(screen.getByRole("button", { name: "Discard message" }));
    await waitFor(() => expect(field()).toBeNull());
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload().initial_prompt).toBeUndefined();
  });

  it("keeps a held First message when the same Agent or a command edit keeps Terminal view", async () => {
    vi.mocked(fetchSettings)
      .mockRejectedValueOnce(new Error("offline"))
      .mockResolvedValue({ acp: { structured_view: "auto" } } as never);
    renderWizard();
    await waitFor(() => expect(field()?.disabled).toBe(false));
    type("fix the test");
    fireEvent.click(await screen.findByRole("button", { name: "Retry defaults" }));
    await waitFor(() => expect(screen.queryByRole("button", { name: "Retry defaults" })).toBeNull());
    await waitFor(() => expect(screen.getByTestId("wizard-prompt-held")).toBeTruthy());

    pickAgent("claude");
    expect(screen.getByTestId("wizard-prompt-held")).toBeTruthy();
    expect(field()?.value).toBe("fix the test");

    fireEvent.click(screen.getByTestId("wizard-agent-row"));
    fireEvent.change(screen.getByLabelText("Command override"), { target: { value: "/usr/bin/claude" } });
    fireEvent.click(screen.getByRole("button", { name: "Done" }));
    expect(screen.getByTestId("wizard-prompt-held")).toBeTruthy();
    expect(field()?.value).toBe("fix the test");

    await launch();
    await waitFor(() =>
      expect(screen.getByTestId("session-wizard").textContent).toContain(
        "Copy it and clear First message to launch without it",
      ),
    );
    expect(createSession).not.toHaveBeenCalled();
  });

  it("clears a held First message when an Agent edit changes the runtime to Structured view", async () => {
    vi.mocked(fetchProfileAgents).mockResolvedValue([agent("claude"), agent("worker", { worker_only: true })]);
    vi.mocked(fetchSettings)
      .mockRejectedValueOnce(new Error("offline"))
      .mockResolvedValue({ acp: { structured_view: "auto" } } as never);
    renderWizard();
    await waitFor(() => expect(field()?.disabled).toBe(false));
    type("fix the test");
    fireEvent.click(await screen.findByRole("button", { name: "Retry defaults" }));
    await waitFor(() => expect(screen.getByTestId("wizard-prompt-held")).toBeTruthy());

    pickAgent("worker");
    expect(screen.queryByTestId("wizard-prompt-held")).toBeNull();
    expect(field()?.value).toBe("fix the test");
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload()).toMatchObject({ tool: "worker", initial_prompt: "fix the test" });
  });

  it("preserves the displayed runtime for an empty First message when the settings cannot confirm it", async () => {
    const ownPi = agent("own-pi", { kind: "custom", always_yolo: true, acp_always_yolo: false });
    vi.mocked(fetchProfileAgents).mockResolvedValue([ownPi]);
    vi.mocked(fetchSettings).mockRejectedValue(new Error("offline"));
    renderWizard({ path: "/tmp/proj", tool: "own-pi" });
    await waitFor(() =>
      expect(screen.getByTestId("wizard-yolo-row").textContent).toContain("asks before running commands"),
    );
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload()).toMatchObject({ tool: "own-pi", view: "structured", yolo_mode: false });
  });

  it("preserves the displayed Structured view when a Command override hides a missing adapter", async () => {
    const ownPi = agent("own-pi", {
      kind: "custom",
      always_yolo: true,
      acp_always_yolo: false,
      acp_create_ready: false,
    });
    vi.mocked(fetchProfileAgents).mockResolvedValue([ownPi]);
    vi.mocked(fetchSettings).mockResolvedValue({ acp: { structured_view: "structured" } } as never);
    renderWizard({ path: "/tmp/proj", tool: "own-pi" });
    await waitFor(() => expect(screen.getByTestId("wizard-agent-row").textContent).toContain("own-pi"));
    fireEvent.click(screen.getByTestId("wizard-agent-row"));
    fireEvent.change(screen.getByLabelText("Command override"), { target: { value: "pi" } });
    fireEvent.click(screen.getByRole("button", { name: "Done" }));
    await waitFor(() =>
      expect(screen.getByTestId("wizard-yolo-row").textContent).toContain("asks before running commands"),
    );
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload()).toMatchObject({
      tool: "own-pi",
      command_override: "pi",
      view: "structured",
      yolo_mode: false,
    });
  });
});

describe("SessionWizard suggestion link", () => {
  it("sends the suggestion reference, and nothing when the prefill has none", async () => {
    renderWizard({
      path: "/tmp/proj",
      tool: "claude",
      suggestion: { provider_id: "github", id: "issue-1" },
    });
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload()).toMatchObject({ suggestion: { provider_id: "github", id: "issue-1" } });
  });
});

describe("SessionWizard suggestion source", () => {
  it("keeps the preset's sandbox over the Project's override", async () => {
    const prepared = {
      title: "t",
      initial_prompt: "p",
      project: null,
      sandbox: true,
    } as unknown as SuggestionPrepared;
    expect(toWizardPrefill(prepared, { label: "G", title: "t", url: "" }).useSandbox).toBe(true);
    vi.mocked(fetchProjects).mockResolvedValue([
      {
        name: "proj",
        path: "/tmp/proj",
        scope: "global",
        pinned: false,
        overrides: { sandbox_enabled: false },
      },
    ] as never);
    renderWizard({ path: "/tmp/proj", tool: "claude", useSandbox: true });
    await waitFor(() => expect(fetchProjects).toHaveBeenCalled());
    await waitFor(() => expect(fetchSettings).toHaveBeenCalled());
    // Both seeds have resolved; let their state updates commit before looking at the switch.
    await act(async () => {
      await Promise.all(vi.mocked(fetchProjects).mock.results.map((r) => r.value));
      await Promise.all(vi.mocked(fetchSettings).mock.results.map((r) => r.value));
    });
    expect(screen.getByRole("switch", { name: "Run in a safe container" }).getAttribute("aria-checked")).toBe("true");
  });

  const source = { label: "GitHub", title: "Fix lifecycle", url: "https://example.test/issues/1" };

  it("shows the Issue text toggle only with source text, and sends it without touching the prompt", async () => {
    renderWizard({ path: "/tmp/proj", tool: "claude", initialPrompt: "draft", source });
    expect(screen.queryByTestId("wizard-issue-text-row")).toBeNull();
    cleanup();
    renderWizard({
      path: "/tmp/proj",
      tool: "claude",
      initialPrompt: "draft",
      source: { ...source, text: "issue body" },
    });
    const row = screen.getByTestId("wizard-issue-text-row");
    expect(row.textContent).toContain("Not checked by AoE.");
    expect(screen.getByTestId("wizard-source").textContent).not.toContain("issue body");
    expect((screen.getByLabelText("First message") as HTMLTextAreaElement).value).toBe("draft");
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload().issue_text).toBeUndefined();
    cleanup();
    vi.mocked(createSession).mockClear();
    renderWizard({
      path: "/tmp/proj",
      tool: "claude",
      initialPrompt: "draft",
      source: { ...source, text: "issue body" },
    });
    fireEvent.click(screen.getByRole("switch", { name: "Add the issue text to the prompt" }));
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload()).toMatchObject({ issue_text: "issue body", initial_prompt: "draft" });
  });

  it("does not link a non-http source url, and shows no strip without a source", () => {
    renderWizard({
      path: "/tmp/proj",
      tool: "claude",
      source: { ...source, url: "javascript:alert(1)" },
    });
    expect(screen.getByTestId("wizard-source").querySelector("a")).toBeNull();
    cleanup();
    renderWizard();
    expect(screen.queryByTestId("wizard-source")).toBeNull();
  });
});

describe("SessionWizard More options", () => {
  const toggle = () => screen.getByTestId("wizard-more-options");
  beforeEach(() => keepFolded());

  it("sends the folded rows' values", async () => {
    renderWizard();
    fireEvent.click(toggle());
    fireEvent.click(await screen.findByRole("switch", { name: "Yolo mode" }));
    fireEvent.change(screen.getByLabelText("Title"), { target: { value: "night shift" } });
    fireEvent.click(screen.getByRole("radio", { name: "Own tree" }));
    fireEvent.change(screen.getByLabelText("Group"), { target: { value: "work" } });
    fireEvent.click(toggle());
    expect(screen.queryByRole("switch", { name: "Yolo mode" })).toBeNull();
    expect(toggle().textContent).toContain("yolo, aoe tools tree, group work, title night shift");
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload()).toMatchObject({ title: "night shift", yolo_mode: true, mcp_access: "tree", group: "work" });
  });
});
