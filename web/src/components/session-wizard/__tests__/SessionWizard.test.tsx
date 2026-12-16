// @vitest-environment jsdom

import { StrictMode, useState } from "react";
import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";
import { act, cleanup, fireEvent, renderHook, screen, waitFor, within } from "@testing-library/react";

import { SessionWizard, type WizardPrefill } from "../SessionWizard";
import { keepFolded, renderUnfolded as render, unfoldOnRender } from "./renderUnfolded";
import { initialData } from "../wizardReducer";
import {
  fetchProfileAgents,
  installAgentAdapter,
  fetchCreateProgress,
  fetchDockerStatus,
  fetchGroups,
  fetchIsGitRepo,
  fetchProfiles,
  fetchProjects,
  fetchRecentProjects,
  fetchSandboxImageStatus,
  fetchSettings,
  fetchVolumeIgnoresPreview,
  fetchAgentExtensionOffer,
  decideAgentExtension,
  type SettingsResponse,
} from "../../../lib/api";
import { agent } from "./fixtures";
import { toastBus } from "../../../lib/toastBus";
import { toWizardPrefill } from "../../../lib/suggestionPrefill";
import type { SuggestionPrepared } from "../../../lib/types";
import type { InstallAdapterFailure } from "../../../lib/api";
import { useAgentDisplayNames } from "../../../lib/agentDisplayName";
import { startPendingCreates } from "../../../lib/pendingCreates";
import { creatingSession } from "../../../lib/creatingSessions";
import type { AgentInfo, DockerStatusResponse } from "../../../lib/types";
import { SANDBOX_IMAGE_PULLED_EVENT, SANDBOX_IMAGE_PULL_STARTED_EVENT } from "../../../lib/sandboxImageEvents";
import { RUNNING_RECHECK_MS } from "../useSandboxImageRowStatus";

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
  fetchCreateBootId: vi.fn().mockResolvedValue("boot-1"),
  fetchSettings: vi.fn().mockResolvedValue({}),
  fetchProfileAgents: vi.fn().mockResolvedValue([]),
  installAgentAdapter: vi.fn().mockResolvedValue(null),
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
  vi.mocked(fetchCreateProgress).mockReset().mockResolvedValue(null);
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

function renderWizard(
  prefill: WizardPrefill = { path: "/tmp/proj", tool: "claude" },
  servedProfile = "default",
  canFixStructuredView = false,
) {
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
      canFixStructuredView={canFixStructuredView}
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

  it("installs the offered extension through the Daemon before it creates the session", async () => {
    vi.mocked(fetchAgentExtensionOffer).mockResolvedValueOnce({ ok: true, offer });
    vi.mocked(decideAgentExtension).mockResolvedValueOnce({ ok: true });
    renderWizard();

    await launch();

    expect(await screen.findByText("Claude companion extension")).toBeTruthy();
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

    expect(await screen.findByText("Claude companion extension")).toBeTruthy();
    expect(screen.getByTestId("agent-extension-proceed").textContent).toContain("Update");
    fireEvent.click(screen.getByText("Skip"));
    await waitFor(() => expect(createSession).toHaveBeenCalledOnce());
    expect(decideAgentExtension).toHaveBeenCalledWith(expect.objectContaining({ action: "skip" }));
  });

  it("keeps the offer open after an elevation refusal and installs on retry", async () => {
    vi.mocked(fetchAgentExtensionOffer).mockResolvedValueOnce({ ok: true, offer });
    vi.mocked(decideAgentExtension)
      .mockResolvedValueOnce({ ok: false, code: "elevation_required", message: "Confirm your passphrase" })
      .mockResolvedValueOnce({ ok: true });
    renderWizard();

    await launch();

    expect(await screen.findByText("Claude companion extension")).toBeTruthy();
    fireEvent.click(screen.getByTestId("agent-extension-proceed"));
    expect(await screen.findByTestId("agent-extension-notice")).toBeTruthy();
    expect(screen.getByText("Claude companion extension")).toBeTruthy();
    expect(createSession).not.toHaveBeenCalled();
    expect((screen.getByTestId("agent-extension-proceed") as HTMLButtonElement).disabled).toBe(false);

    fireEvent.click(screen.getByTestId("agent-extension-proceed"));
    await waitFor(() => expect(createSession).toHaveBeenCalledOnce());
    expect(decideAgentExtension).toHaveBeenCalledTimes(2);
  });

  it("treats Escape as Skip and still creates the session", async () => {
    vi.mocked(fetchAgentExtensionOffer).mockResolvedValueOnce({ ok: true, offer });
    vi.mocked(decideAgentExtension).mockResolvedValueOnce({ ok: true });
    renderWizard();

    await launch();

    expect(await screen.findByText("Claude companion extension")).toBeTruthy();
    fireEvent.keyDown(document, { key: "Escape" });
    await waitFor(() => expect(createSession).toHaveBeenCalledOnce());
    expect(decideAgentExtension).toHaveBeenCalledWith(
      expect.objectContaining({ action: "skip", targets: offer.targets }),
    );
  });

  it("creates without recording the answer when Skip is refused for elevation", async () => {
    vi.mocked(fetchAgentExtensionOffer).mockResolvedValueOnce({ ok: true, offer });
    vi.mocked(decideAgentExtension).mockResolvedValueOnce({
      ok: false,
      code: "elevation_required",
      message: "Confirm your passphrase",
    });
    renderWizard();

    await launch();

    expect(await screen.findByText("Claude companion extension")).toBeTruthy();
    fireEvent.click(screen.getByText("Skip"));
    await waitFor(() => expect(createSession).toHaveBeenCalledOnce());
    expect(decideAgentExtension).toHaveBeenCalledTimes(1);
    expect(screen.queryByTestId("agent-extension-notice")).toBeNull();
  });

  it("ignores a second answer while the first is in flight", async () => {
    vi.mocked(fetchAgentExtensionOffer).mockResolvedValueOnce({ ok: true, offer });
    let finish!: (value: { ok: boolean }) => void;
    vi.mocked(decideAgentExtension).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          finish = resolve;
        }),
    );
    renderWizard();

    await launch();

    expect(await screen.findByText("Claude companion extension")).toBeTruthy();
    fireEvent.click(screen.getByText("Skip"));
    await waitFor(() => expect(decideAgentExtension).toHaveBeenCalledOnce());
    fireEvent.click(screen.getByText("Skip"));
    fireEvent.keyDown(document, { key: "Escape" });
    finish({ ok: true });
    await waitFor(() => expect(createSession).toHaveBeenCalledOnce());
    expect(decideAgentExtension).toHaveBeenCalledTimes(1);
    expect(createSession).toHaveBeenCalledTimes(1);
  });

  it("keeps Escape for an open passphrase prompt", async () => {
    vi.mocked(fetchAgentExtensionOffer).mockResolvedValueOnce({ ok: true, offer });
    renderWizard();

    await launch();

    expect(await screen.findByText("Claude companion extension")).toBeTruthy();
    const prompt = document.createElement("div");
    prompt.dataset.testid = "elevation-prompt";
    document.body.appendChild(prompt);
    fireEvent.keyDown(document, { key: "Escape" });
    expect(decideAgentExtension).not.toHaveBeenCalled();
    prompt.remove();
    fireEvent.keyDown(document, { key: "Escape" });
    await waitFor(() => expect(decideAgentExtension).toHaveBeenCalledOnce());
  });
});

describe("SessionWizard dialog semantics", () => {
  it("is a modal dialog named by its heading", async () => {
    renderWizard();
    const dialog = screen.getByRole("dialog", { name: "New session" });
    expect(dialog.getAttribute("aria-modal")).toBe("true");
    await screen.findByRole("switch", { name: "Yolo mode" });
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

describe("SessionWizard structured view payload", () => {
  it.each([
    [false, "structured"],
    [true, "terminal"],
  ])("opting out=%s sends view %s", async (optOut, view) => {
    renderWizard();
    // Structured is only offered once the Daemon has reported the agent as ACP-capable.
    await waitFor(() =>
      expect(screen.getByRole("radio", { name: "Structured view" })).toHaveProperty("disabled", false),
    );
    if (optOut) fireEvent.click(screen.getByRole("radio", { name: "Terminal view" }));
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalled());
    expect(payload()).toMatchObject({ tool: "claude", view });
  });

  it.each([
    ["auto", "structured"],
    ["terminal", "terminal"],
    ["structured", "structured"],
    ["off", "terminal"],
  ])("opens on and sends the configured default view %s (#3517)", async (setting, view) => {
    vi.mocked(fetchSettings).mockResolvedValueOnce({ acp: { structured_view: setting } } as never);
    renderWizard();
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalled());
    expect(payload()).toMatchObject({ tool: "claude", view });
  });

  it.each([
    ["terminal", "structured"],
    ["off", "terminal"],
  ])("keeps a prefilled Structured view over the %s default, unless it's off", async (setting, view) => {
    vi.mocked(fetchSettings).mockResolvedValueOnce({
      acp: { structured_view: setting },
    } as never);
    renderWizard({ path: "/tmp/proj", tool: "claude", useStructuredView: true });
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalled());
    expect(payload()).toMatchObject({ tool: "claude", view });
  });

  it("hides the View row when structured_view is off", async () => {
    vi.mocked(fetchSettings).mockResolvedValueOnce({ acp: { structured_view: "off" } } as never);
    renderWizard();
    await screen.findByRole("switch", { name: "Yolo mode" });
    await waitFor(() => expect(screen.queryByTestId("wizard-view-row")).toBeNull());
  });

  it("sends profile-resolved agent model and effort defaults", async () => {
    vi.mocked(fetchSettings).mockResolvedValueOnce({
      session: { default_tool: "opencode" },
      acp: { acp_defaults: { opencode: { model: "openai/gpt-5.5", effort: "high" } } },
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
      view: "structured",
      agent_model: "openai/gpt-5.5",
      agent_effort: "high",
    });
  });

  it("falls back from a default agent the remote Daemon holds inactive", async () => {
    vi.mocked(fetchSettings).mockResolvedValueOnce({ session: { default_tool: "grok" }, sandbox: {} } as never);
    vi.mocked(fetchProfileAgents).mockResolvedValue([
      agent("grok", { kind: "plugin", installed: false, held_by_remote: true }),
      agent("claude"),
    ]);
    renderWizard({ path: "/tmp/proj" });
    await waitFor(() => expect(screen.getByTestId("wizard-agent-row").textContent).toContain("claude"));
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalled());
    expect(payload().tool).toBe("claude");
  });

  it("drops the previous agent's model and effort after switching agent", async () => {
    vi.mocked(fetchSettings).mockResolvedValueOnce({
      session: { default_tool: "opencode" },
      acp: { acp_defaults: { opencode: { model: "openai/gpt-5.5", effort: "high" } } },
      sandbox: {},
    } as never);
    vi.mocked(fetchProfileAgents).mockResolvedValueOnce([
      agent("opencode", { acp_installed: true }),
      agent("claude", { acp_installed: true }),
    ]);
    renderWizard({ path: "/tmp/proj" });
    await waitFor(() => expect(screen.getByTestId("wizard-agent-row").textContent).toContain("opencode"));
    fireEvent.click(screen.getByTestId("wizard-agent-row"));
    fireEvent.click(await screen.findByRole("button", { name: /^claude/ }));
    fireEvent.click(screen.getByRole("button", { name: "Done" }));
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalled());
    expect(payload().tool).toBe("claude");
    expect(payload().agent_model).toBeUndefined();
    expect(payload().agent_effort).toBeUndefined();
  });
});

describe("SessionWizard last tool memory", () => {
  const held = agent("grok", { kind: "plugin", installed: false, held_by_remote: true });
  it.each([
    ["is not listed", "ghost", [held, agent("claude")]],
    ["is held inactive by the remote Daemon", "grok", [held, agent("claude")]],
    ["is the only listed agent and is held", "grok", [held]],
  ])("falls back to claude when the stored tool %s", async (_case, stored, agents) => {
    vi.mocked(fetchProfileAgents).mockResolvedValue(agents);
    localStorage.setItem("aoe-acp-last-tool", stored);
    renderWizard({ path: "/tmp/proj" });
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload().tool).toBe("claude");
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

  it.each(["review for security", ""])("stores the submitted instruction %j", async (text) => {
    localStorage.setItem(INSTRUCTION_KEY, "stale text");
    renderWizard();
    fireEvent.click(screen.getByTestId("wizard-agent-row"));
    fireEvent.change(screen.getByPlaceholderText("Custom instructions for this session..."), {
      target: { value: text },
    });
    fireEvent.click(screen.getByRole("button", { name: "Done" }));
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload().custom_instruction).toBe(text || undefined);
    await waitFor(() => expect(localStorage.getItem(INSTRUCTION_KEY)).toBe(text));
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

  it("shows the error instead of looping when a trusted retry is refused again", async () => {
    createSession.mockResolvedValue(REFUSAL);
    renderWizard();
    await openDialog();
    fireEvent.click(screen.getByTestId("hooks-trust-proceed"));
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(screen.getByText("Repository hooks require trust.")).toBeTruthy());
  });
});

describe("SessionWizard rows", () => {
  // resolved.rs asserts text-primary on the group's surface-950 and text-on-brand on brand-600.
  it("labels an inactive View segment in the asserted readable token", async () => {
    renderWizard();
    const terminal = await screen.findByRole("radio", { name: "Terminal view" });
    expect(terminal.getAttribute("aria-checked")).toBe("false");
    expect(terminal.className).toContain("text-text-primary");
    expect(terminal.className).not.toContain("text-text-secondary");
    const structured = screen.getByRole("radio", { name: "Structured view" });
    expect(structured.className).toContain("bg-brand-600");
    expect(structured.className).toContain("text-text-on-brand");
  });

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
  const viewSwitch = () => screen.getByRole("radio", { name: "Structured view" }) as HTMLButtonElement;

  const noAdapter = [agent("claude", { display_name: "Claude Code", acp_create_ready: false })];
  const cards = /plan, tool calls and diffs as cards/;
  const notInstalled = /^Claude Code's ACP adapter isn't installed where the Daemon runs\./;
  const viewGates: [
    string,
    string,
    AgentInfo[] | undefined,
    WizardPrefill & { commandOverride?: string },
    boolean,
    RegExp,
  ][] = [
    ["claude", "claude", undefined, {}, false, cards],
    [
      "aider",
      "aider",
      [agent("aider", { display_name: "Aider", acp_capable: false })],
      {},
      true,
      /^Aider has no ACP adapter, so it runs in Terminal view\.$/,
    ],
    // Named by display_name, not the registry name.
    [
      "custom",
      "helper",
      [agent("helper", { display_name: "Helper Bot", kind: "custom", acp_capable: false })],
      {},
      true,
      /^Helper Bot has no Structured view command\.$/,
    ],
    [
      "not allowed",
      "claude",
      [agent("claude", { display_name: "Claude Code", acp_allowed: false })],
      {},
      true,
      /^Structured view isn't allowed for Claude Code on this machine\.$/,
    ],
    ["adapter missing", "claude", noAdapter, {}, true, notInstalled],
    ["adapter missing, Sandbox on", "claude", noAdapter, { sandboxEnabled: true }, false, cards],
    ["adapter missing, command override", "claude", noAdapter, { commandOverride: "my-wrapper acp" }, false, cards],
    // The list is loaded for the selected Profile, so its flag answers for that Profile.
    ["adapter missing, other Profile", "claude", noAdapter, { profile: "other" }, true, notInstalled],
    // A Profile hook that installs the adapter makes the create ready though it isn't installed yet.
    [
      "installed by a Profile hook",
      "claude",
      [agent("claude", { acp_installed: false, acp_create_ready: true })],
      {},
      false,
      cards,
    ],
  ];
  it("Install it installs the adapter, re-reads the agents and turns on Structured view", async () => {
    const npm = "npm install -g @agentclientprotocol/claude-agent-acp@latest";
    vi.mocked(fetchProfileAgents)
      .mockResolvedValueOnce([
        agent("claude", {
          display_name: "Claude Code",
          acp_create_ready: false,
          acp_install_command: npm,
          acp_installable: true,
        }),
      ])
      .mockResolvedValueOnce([agent("claude", { display_name: "Claude Code", acp_install_command: npm })]);
    // Folded: the offer unfolds More options by itself.
    keepFolded();
    // Terminal remembered: only the install itself turns Structured on.
    renderWizard({ path: "/tmp/proj", tool: "claude", useStructuredView: false }, "default", true);
    const install = await screen.findByRole("button", { name: "Install it" });
    install.focus();
    fireEvent.click(install);
    await waitFor(() => expect(viewSwitch().disabled).toBe(false));
    expect(installAgentAdapter).toHaveBeenCalledWith("claude");
    expect(viewSwitch().getAttribute("aria-checked")).toBe("true");
    expect(screen.queryByTestId("wizard-structured-reason")).toBeNull();
    // Install it is gone, so keyboard focus lands on the View it changed.
    await waitFor(() => expect(document.activeElement).toBe(viewSwitch()));
  });

  const pickAgent = (name: RegExp) => {
    fireEvent.click(screen.getByTestId("wizard-agent-row"));
    fireEvent.click(screen.getByRole("button", { name }));
    fireEvent.click(screen.getByRole("button", { name: "Done" }));
  };
  // [label, remembered View, picks made while the install runs]
  const choicesDuringInstall: [string, boolean | undefined, () => Promise<void>][] = [
    [
      "Terminal view on another Agent, then back",
      undefined,
      async () => {
        pickAgent(/^codex/i);
        await waitFor(() => expect(viewSwitch().disabled).toBe(false));
        fireEvent.click(screen.getByRole("radio", { name: "Terminal view" }));
        pickAgent(/^claude/i);
      },
    ],
    // Structured remembered, so the click re-picks the Terminal view the row shows.
    [
      "the shown Terminal view",
      undefined,
      async () => fireEvent.click(screen.getByRole("radio", { name: "Terminal view" })),
    ],
    [
      "another Agent, then back",
      false,
      async () => {
        pickAgent(/^codex/i);
        pickAgent(/^claude/i);
      },
    ],
  ];
  it.each(choicesDuringInstall)("Install it leaves the View alone after picking %s", async (_label, view, choose) => {
    let installed!: (v: null) => void;
    vi.mocked(installAgentAdapter).mockReturnValueOnce(new Promise((r) => (installed = r)));
    vi.mocked(fetchProfileAgents).mockResolvedValue([
      agent("claude", { display_name: "Claude Code", acp_create_ready: false, acp_installable: true }),
      agent("codex", { display_name: "Codex" }),
    ]);
    renderWizard({ path: "/tmp/proj", tool: "claude", useStructuredView: view }, "default", true);
    fireEvent.click(await screen.findByRole("button", { name: "Install it" }));
    await choose();
    vi.mocked(fetchProfileAgents).mockResolvedValue([
      agent("claude", { display_name: "Claude Code" }),
      agent("codex", { display_name: "Codex" }),
    ]);
    installed(null);
    await waitFor(() => expect(fetchProfileAgents).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(screen.queryByTestId("wizard-structured-reason")).toBeNull());
    expect(viewSwitch().getAttribute("aria-checked")).toBe("false");
  });

  const unpinned = (name: string, display_name: string) =>
    agent(name, { display_name, acp_create_ready: false, acp_installable: true });
  const holdInstall = () => {
    let settle!: (v: InstallAdapterFailure | null) => void;
    vi.mocked(installAgentAdapter).mockReturnValueOnce(new Promise((r) => (settle = r)));
    return (v: InstallAdapterFailure | null) => act(async () => settle(v));
  };
  const moreToggle = () => screen.getByTestId("wizard-more-options");

  it("Install it's progress and failure outlive folding More options", async () => {
    const settle = holdInstall();
    vi.mocked(fetchProfileAgents).mockResolvedValue([unpinned("claude", "Claude Code")]);
    renderWizard({ path: "/tmp/proj", tool: "claude" }, "default", true);
    fireEvent.click(await screen.findByRole("button", { name: "Install it" }));
    fireEvent.click(moreToggle());
    fireEvent.click(moreToggle());
    expect(screen.getByRole("button", { name: "Installing…" }).getAttribute("aria-disabled")).toBe("true");
    await settle({ message: "Couldn't download Node.", retry: false });
    expect(screen.getByRole("alert").textContent).toBe("Couldn't download Node.");
    expect(installAgentAdapter).toHaveBeenCalledOnce();
  });

  it("a finished install unfolds More options and holds Launch until the agents reload", async () => {
    const settle = holdInstall();
    vi.mocked(fetchProfileAgents).mockResolvedValueOnce([unpinned("claude", "Claude Code")]);
    let reloaded!: (agents: AgentInfo[]) => void;
    vi.mocked(fetchProfileAgents).mockReturnValueOnce(new Promise((r) => (reloaded = r)));
    renderWizard({ path: "/tmp/proj", tool: "claude" }, "default", true);
    fireEvent.click(await screen.findByRole("button", { name: "Install it" }));
    fireEvent.click(moreToggle());
    await settle(null);
    expect(moreToggle().getAttribute("aria-expanded")).toBe("true");
    const launchButton = screen.getByText(/Launch session/).closest("button") as HTMLButtonElement;
    expect(launchButton.disabled).toBe(true);
    await act(async () => reloaded([agent("claude", { display_name: "Claude Code" })]));
    await waitFor(() => expect(launchButton.disabled).toBe(false));
    expect(viewSwitch().getAttribute("aria-checked")).toBe("true");
  });

  it("a failed reload after an install holds Launch until a fresh list arrives", async () => {
    const settle = holdInstall();
    vi.mocked(fetchProfileAgents).mockResolvedValueOnce([unpinned("claude", "Claude Code")]);
    let failed!: (answer: null) => void;
    vi.mocked(fetchProfileAgents).mockReturnValueOnce(new Promise((r) => (failed = r)));
    vi.mocked(fetchProfileAgents).mockResolvedValueOnce([agent("claude", { display_name: "Claude Code" })]);
    renderWizard({ path: "/tmp/proj", tool: "claude" }, "default", true);
    fireEvent.click(await screen.findByRole("button", { name: "Install it" }));
    await settle(null);
    const launchButton = screen.getByText(/Launch session/).closest("button") as HTMLButtonElement;
    await act(async () => failed(null));
    expect(launchButton.disabled).toBe(true);
    // The retry's list is the first read since the install.
    await waitFor(() => expect(launchButton.disabled).toBe(false), { timeout: 3000 });
    expect(viewSwitch().getAttribute("aria-checked")).toBe("true");
  });

  it("a second Agent's install keeps the Terminal view picked during the first", async () => {
    const settleClaude = holdInstall();
    holdInstall();
    vi.mocked(fetchProfileAgents).mockResolvedValue([unpinned("claude", "Claude Code"), unpinned("codex", "Codex")]);
    renderWizard({ path: "/tmp/proj", tool: "claude" }, "default", true);
    fireEvent.click(await screen.findByRole("button", { name: "Install it" }));
    // Structured remembered, so this re-picks the Terminal view the row shows.
    fireEvent.click(screen.getByRole("radio", { name: "Terminal view" }));
    pickAgent(/^codex/i);
    fireEvent.click(await screen.findByRole("button", { name: "Install it" }));
    pickAgent(/^claude/i);
    vi.mocked(fetchProfileAgents).mockResolvedValue([
      agent("claude", { display_name: "Claude Code" }),
      unpinned("codex", "Codex"),
    ]);
    await settleClaude(null);
    await waitFor(() => expect(viewSwitch().disabled).toBe(false));
    expect(viewSwitch().getAttribute("aria-checked")).toBe("false");
  });

  it("an agents answer already in flight when an install finishes doesn't release Launch", async () => {
    let settleClaude!: (v: InstallAdapterFailure | null) => void;
    let settleCodex!: (v: InstallAdapterFailure | null) => void;
    vi.mocked(installAgentAdapter)
      .mockReturnValueOnce(new Promise((r) => (settleClaude = r)))
      .mockReturnValueOnce(new Promise((r) => (settleCodex = r)));
    const before = [unpinned("claude", "Claude Code"), unpinned("codex", "Codex")];
    vi.mocked(fetchProfileAgents).mockResolvedValueOnce(before);
    let inFlight!: (agents: AgentInfo[]) => void;
    vi.mocked(fetchProfileAgents).mockReturnValueOnce(new Promise((r) => (inFlight = r)));
    vi.mocked(fetchProfileAgents).mockReturnValueOnce(new Promise(() => {}));
    renderWizard({ path: "/tmp/proj", tool: "claude" }, "default", true);
    fireEvent.click(await screen.findByRole("button", { name: "Install it" }));
    pickAgent(/^codex/i);
    fireEvent.click(await screen.findByRole("button", { name: "Install it" }));
    await act(async () => settleClaude(null));
    // The Codex install finishes first, so the answer to Claude's reload predates it.
    await act(async () => {
      settleCodex(null);
      inFlight([agent("claude", { display_name: "Claude Code" }), unpinned("codex", "Codex")]);
    });
    const launchButton = screen.getByText(/Launch session/).closest("button") as HTMLButtonElement;
    expect(launchButton.disabled, "a pre-install agent list released Launch").toBe(true);
  });

  it("an install doesn't override the View of a Profile picked during it", async () => {
    onTestFinished(() => {
      vi.mocked(fetchSettings)
        .mockReset()
        .mockResolvedValue({} as never);
      vi.mocked(fetchProfiles).mockReset().mockResolvedValue([]);
    });
    const settle = holdInstall();
    vi.mocked(fetchSettings).mockResolvedValue({ acp: { structured_view: "terminal" } } as never);
    vi.mocked(fetchProfiles).mockResolvedValue([
      { name: "alpha", is_default: true },
      { name: "beta", is_default: false },
    ] as never);
    vi.mocked(fetchProfileAgents).mockResolvedValue([unpinned("claude", "Claude Code")]);
    renderWizard({ path: "/tmp/proj", tool: "claude" }, "alpha", true);
    fireEvent.click(await screen.findByRole("button", { name: "Install it" }));
    fireEvent.click(await screen.findByText("Profile"));
    fireEvent.click(screen.getByRole("radio", { name: /beta/ }));
    vi.mocked(fetchProfileAgents).mockResolvedValue([agent("claude", { display_name: "Claude Code" })]);
    await settle(null);
    await waitFor(() => expect(viewSwitch().disabled).toBe(false));
    expect(viewSwitch().getAttribute("aria-checked")).toBe("false");
  });

  it("a Profile with Structured view off doesn't unfold More options for Install it", async () => {
    onTestFinished(
      () =>
        void vi
          .mocked(fetchSettings)
          .mockReset()
          .mockResolvedValue({} as never),
    );
    keepFolded();
    vi.mocked(fetchSettings).mockResolvedValue({ acp: { structured_view: "off" } } as never);
    vi.mocked(fetchProfileAgents).mockResolvedValue([unpinned("claude", "Claude Code")]);
    renderWizard({ path: "/tmp/proj", tool: "claude" }, "default", true);
    await waitFor(() => expect(fetchProfileAgents).toHaveBeenCalled());
    await waitFor(() => expect(screen.getByText(/Launch session/).closest("button")!.disabled).toBe(false));
    expect(moreToggle().getAttribute("aria-expanded")).toBe("false");
  });

  it.each(viewGates)("gates the structured view: %s", async (_label, tool, agents, setup, disabled, text) => {
    if (agents) vi.mocked(fetchProfileAgents).mockResolvedValueOnce(agents);
    const { commandOverride, ...prefill } = setup;
    renderWizard({ path: "/tmp/proj", tool, ...prefill });
    if (agents) await waitFor(() => expect(fetchProfileAgents).toHaveBeenCalled());
    if (commandOverride) {
      fireEvent.click(screen.getByTestId("wizard-agent-row"));
      fireEvent.change(screen.getByLabelText("Command override"), {
        target: { value: commandOverride },
      });
      fireEvent.click(screen.getByRole("button", { name: "Done" }));
    }
    await waitFor(() => expect(viewSwitch().disabled).toBe(disabled));
    const summary = disabled ? /^Terminal view only$/ : text;
    // A summary cut off at md stays readable on hover.
    expect(screen.getByTestId("wizard-view-row").querySelector("[title]")?.getAttribute("title")).toMatch(summary);
    const describedBy = screen.getByRole("radiogroup", { name: "View" }).getAttribute("aria-describedby");
    expect(document.getElementById(describedBy ?? "")?.textContent).toMatch(summary);
    // The reason has its own line, and screen readers hear it with the disabled radio.
    const reason = screen.queryByTestId("wizard-structured-reason");
    expect(reason?.textContent ?? null).toEqual(disabled ? expect.stringMatching(text) : null);
    const radioNote = document.getElementById(viewSwitch().getAttribute("aria-describedby") ?? "");
    expect(radioNote?.textContent ?? null).toEqual(disabled ? expect.stringMatching(text) : null);
    // Terminal view is what an agent without Structured view gets.
    const terminal = screen.getByRole("radio", { name: "Terminal view" });
    expect(terminal.getAttribute("aria-checked")).toBe(String(disabled));
  });

  const fixCases: [string, AgentInfo, string | null][] = [
    ["not allowed", agent("claude", { acp_allowed: false }), "Change in Settings"],
    [
      "adapter missing",
      agent("claude", {
        acp_create_ready: false,
        acp_install_command: "npm i -g acp-claude (then `claude acp`)",
      }),
      "Show install command",
    ],
    ["adapter missing, no known command", agent("claude", { acp_create_ready: false }), null],
    ["custom", agent("claude", { kind: "custom", acp_capable: false }), null],
    ["no adapter", agent("claude", { acp_capable: false }), null],
  ];
  it.each(fixCases)("offers a fix only where this dashboard can act: %s", async (_label, a, button) => {
    for (const canFix of [true, false]) {
      vi.mocked(fetchProfileAgents).mockResolvedValueOnce([a]);
      renderWizard(undefined, "default", canFix);
      const reason = await screen.findByTestId("wizard-structured-reason");
      expect(
        within(reason)
          .queryAllByRole("button")
          .map((b) => b.textContent),
      ).toEqual(canFix && button ? [button] : []);
      expect(reason.textContent?.includes("terminal app's Settings")).toBe(canFix && a.kind === "custom");
      cleanup();
    }
  });

  it("Change in Settings closes the wizard on the allowed Agents field", async () => {
    vi.mocked(fetchProfileAgents).mockResolvedValueOnce([agent("claude", { acp_allowed: false })]);
    const { onClose } = renderWizard(undefined, "default", true);
    fireEvent.click(await screen.findByRole("button", { name: "Change in Settings" }));
    expect(onClose).toHaveBeenCalled();
    expect(onOpenSettingsTab).toHaveBeenCalledWith("defaults", "acp.allowed_agents");
  });

  it("shows the install command with Copy, without its trailing note", async () => {
    vi.mocked(fetchProfileAgents).mockResolvedValueOnce([
      agent("claude", {
        acp_create_ready: false,
        acp_install_command: "npm i -g acp-claude (then `claude acp`)",
      }),
    ]);
    renderWizard(undefined, "default", true);
    const toggle = await screen.findByRole("button", { name: "Show install command" });
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    expect(screen.queryByTestId("wizard-structured-install-command")).toBeNull();
    fireEvent.click(toggle);
    expect(screen.getByTestId("wizard-structured-install-command").textContent).toBe("npm i -g acp-claude");
    expect(screen.getByText("then `claude acp`")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Copy" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "Hide install command" }).getAttribute("aria-expanded")).toBe("true");
  });

  const missing = (name: string, overrides: Partial<AgentInfo> = {}) =>
    agent(name, {
      acp_create_ready: false,
      acp_install_command: `npm i -g acp-${name}`,
      ...overrides,
    });
  const installCommand = () => screen.queryByTestId("wizard-structured-install-command");
  const showInstall = async () => fireEvent.click(await screen.findByRole("button", { name: "Show install command" }));

  // A Profile switch closes its panel first, so its settings land with the form up.
  it("collapses the install command when the Profile's settings switch the Agent", async () => {
    vi.mocked(fetchProfiles).mockResolvedValueOnce([
      { name: "alpha", is_default: true },
      { name: "beta", is_default: false },
    ]);
    vi.mocked(fetchProfileAgents).mockResolvedValue([missing("claude"), missing("aider")]);
    let answerBeta!: (settings: Awaited<ReturnType<typeof fetchSettings>>) => void;
    onTestFinished(() => void vi.mocked(fetchSettings).mockReset().mockResolvedValue({}));
    vi.mocked(fetchSettings).mockImplementation((profile) =>
      profile === "beta"
        ? new Promise((resolve) => (answerBeta = resolve))
        : Promise.resolve({ session: { default_tool: "claude" } } as never),
    );
    renderWizard({ path: "/tmp/proj" }, "alpha", true);
    fireEvent.click(await screen.findByText("Profile"));
    fireEvent.click(screen.getByRole("radio", { name: /beta/ }));
    await showInstall();
    expect(installCommand()?.textContent).toBe("npm i -g acp-claude");
    await act(async () => answerBeta({ session: { default_tool: "aider" } } as never));
    await screen.findByText(/^aider's ACP adapter isn't installed/);
    expect(installCommand(), "claude's open disclosure carried over to aider").toBeNull();
  });

  it("asks for the selected project's readiness, which counts its repository hooks", async () => {
    // Only an answer for the project counts the repository hook that installs the adapter.
    vi.mocked(fetchProfileAgents).mockImplementation(async (_profile, project) => [
      agent("claude", { acp_installed: false, acp_create_ready: project?.path === "/tmp/proj" }),
    ]);
    renderWizard();
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalled());
    expect(fetchProfileAgents).toHaveBeenCalledWith("default", {
      path: "/tmp/proj",
      scratch: false,
    });
    expect(payload()).toMatchObject({ view: "structured" });
    expect(screen.queryByTestId("wizard-structured-reason")).toBeNull();
  });

  it("keeps Structured view selectable while the new project's readiness is pending", async () => {
    vi.mocked(fetchRecentProjects).mockResolvedValueOnce({
      projects: [
        {
          path: "/tmp/proj",
          display_name: "proj",
          tool: "claude",
          last_used_at: "2026-01-01T00:00:00Z",
        },
        {
          path: "/tmp/other",
          display_name: "other",
          tool: "claude",
          last_used_at: "2026-01-01T00:00:00Z",
        },
      ],
    });
    let answerOther!: (agents: AgentInfo[]) => void;
    vi.mocked(fetchProfileAgents).mockImplementation((_profile, project) =>
      project?.path === "/tmp/other" ? new Promise((resolve) => (answerOther = resolve)) : Promise.resolve(noAdapter),
    );
    renderWizard();
    await waitFor(() => expect(viewSwitch().disabled).toBe(true));
    fireEvent.click(screen.getByTestId("wizard-project-row"));
    fireEvent.click((await screen.findByText("/tmp/other")).closest("button")!);
    // /tmp/proj's answer isn't /tmp/other's, before the fetch starts and while it is held.
    expect(fetchProfileAgents).not.toHaveBeenCalledWith("default", {
      path: "/tmp/other",
      scratch: false,
    });
    expect(viewSwitch().disabled).toBe(false);
    await waitFor(() =>
      expect(fetchProfileAgents).toHaveBeenCalledWith("default", {
        path: "/tmp/other",
        scratch: false,
      }),
    );
    expect(viewSwitch().disabled).toBe(false);
    await act(async () => answerOther(noAdapter));
    expect(viewSwitch().disabled).toBe(true);
  });

  it("asks a scratch create's readiness without a project path", async () => {
    renderWizard({ scratch: true, tool: "claude" });
    await waitFor(() => expect(fetchProfileAgents).toHaveBeenCalledWith("default", { path: "", scratch: true }));
  });

  it("creates a terminal session when the adapter is missing", async () => {
    vi.mocked(fetchProfileAgents).mockResolvedValueOnce(noAdapter);
    renderWizard();
    await waitFor(() => expect(viewSwitch().disabled).toBe(true));
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalled());
    expect(payload()).toMatchObject({ view: "terminal" });
  });

  it("shows the Daemon's message when it refuses a missing adapter", async () => {
    const message = "ACP adapter `claude-agent-acp` is not installed or not on $PATH. Install: npm install -g x";
    createSession.mockResolvedValueOnce({
      ok: false,
      error: message,
      failure: { code: "acp_adapter_missing", message, stage: null, reference: null },
    });
    renderWizard();
    await launch();
    expect(await screen.findByText(message)).toBeTruthy();
  });

  it.each([
    [{ scratch: true }, "not for scratch sessions"],
    [{ path: "/tmp/plain" }, "not a git repository"],
  ])("disables the worktree switch with a reason: %o", async (prefill, reason) => {
    renderWizard(prefill);
    await waitFor(() => expect(screen.getByTestId("wizard-worktree-row").textContent).toContain(reason));
    expect((screen.getByRole("switch", { name: "Create a worktree" }) as HTMLButtonElement).disabled).toBe(true);
  });

  it.each([
    ["on", { path: "/tmp/proj", tool: "claude", worktreeEnabled: true }, null, "new branch"],
    ["off", { path: "/tmp/proj", tool: "claude", worktreeEnabled: false }, null, "run in the repo folder"],
    ["not a git repository", { path: "/tmp/plain" }, null, "not a git repository"],
    ["scratch", { scratch: true }, null, "not for scratch sessions"],
    ["host-only", { path: "/tmp/proj", tool: "hostx" }, [agent("hostx", { host_only: true })], "runs on the host only"],
  ] as const)("explains worktrees from the row when it is %s", async (_state, prefill, agents, summary) => {
    if (agents) vi.mocked(fetchProfileAgents).mockResolvedValueOnce([...agents]);
    const { onClose } = renderWizard({ ...prefill });
    const row = screen.getByTestId("wizard-worktree-row");
    await waitFor(() => expect(row.textContent).toContain(summary));
    fireEvent.click(within(row).getByRole("button", { name: "What's a worktree?" }));
    const dialog = await screen.findByRole("dialog", { name: "What's a worktree?" });
    const link = within(dialog).getByRole("link", { name: "Worktree settings ›" });
    expect(link.getAttribute("href")).toBe("/settings/worktrees");
    // A Ctrl-click is left to the browser, which opens a new tab.
    fireEvent.click(link, { ctrlKey: true });
    expect(onOpenSettingsTab).not.toHaveBeenCalled();
    fireEvent.click(link);
    expect(onClose).toHaveBeenCalledOnce();
    expect(onOpenSettingsTab).toHaveBeenCalledExactlyOnceWith("worktrees");
  });

  // A blocked switch left on shows on, matching the create payload, and can be turned off.
  it.each([
    [[agent("hostx", { host_only: true })], "Run in a safe container", "hostx runs on the host only"],
    [undefined, "Run in a safe container", "Docker is not running"],
    [[agent("hostx", { host_only: true })], "Create a worktree", "hostx runs on the host only"],
  ])("a blocked switch left on shows on and turns off: %#", async (agents, name, reason) => {
    if (agents) vi.mocked(fetchProfileAgents).mockResolvedValueOnce(agents);
    const tool = agents ? "hostx" : "claude";
    renderWizard({ path: "/tmp/proj", tool, sandboxEnabled: true, worktreeEnabled: true });
    const toggle = () => screen.getByRole("switch", { name }) as HTMLButtonElement;
    await waitFor(() => expect(toggle().closest("div")!.textContent).toContain(reason));
    expect(toggle().getAttribute("aria-checked")).toBe("true");
    fireEvent.click(toggle());
    await waitFor(() => expect(toggle().disabled).toBe(true));
    expect(toggle().getAttribute("aria-checked")).toBe("false");
  });

  it("opens the project picker from its row, and returns to the form on a pick", async () => {
    renderWizard({});
    fireEvent.click(screen.getByTestId("wizard-project-row"));
    fireEvent.click((await screen.findByText("/tmp/proj")).closest("button")!);
    // The exact names browser locators use, so the label's flex item can't add a space before the colon.
    expect(screen.getByRole("button", { name: "Project: proj" })).toBe(screen.getByTestId("wizard-project-row"));
    expect(screen.getByTestId("wizard-project-row").title).toBe("/tmp/proj");
    // Two labelled rows, Project before Agent, not chips of one choice.
    const agent = screen.getByTestId("wizard-agent-row");
    expect(screen.getByRole("button", { name: "Agent: claude" })).toBe(agent);
    expect(
      screen.getByTestId("wizard-project-row").compareDocumentPosition(agent) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
  });

  describe("profile", () => {
    const PROFILES = [
      { name: "default", is_default: true, description: "Stock setup" },
      { name: "work", is_default: false },
    ];

    it("picks a profile in its panel and applies its defaults", async () => {
      vi.mocked(fetchProfiles).mockResolvedValue(PROFILES);
      renderWizard();
      fireEvent.click(await screen.findByText("Profile"));
      fireEvent.click(screen.getByRole("radio", { name: /work/ }));
      await waitFor(() => expect(fetchSettings).toHaveBeenCalledWith("work"));
      // Groups are per profile.
      await waitFor(() => expect(fetchGroups).toHaveBeenLastCalledWith("work"));
      await launch();
      await waitFor(() => expect(createSession).toHaveBeenCalled());
      expect(payload()).toMatchObject({ profile: "work" });
    });

    // #4086: a view toggled while the settings response is pending is newer than the response.
    it("keeps a view toggled while the profile response is pending", async () => {
      vi.mocked(fetchProfiles).mockResolvedValue(PROFILES);
      const terminal = { acp: { structured_view: "terminal" } } as never;
      let release!: (v: never) => void;
      vi.mocked(fetchSettings)
        .mockResolvedValueOnce(terminal)
        .mockReturnValueOnce(new Promise((r) => (release = r)));
      renderWizard();
      const view = () => screen.getByRole("radio", { name: "Structured view" });
      await screen.findByRole("radio", { name: "Structured view" });
      await waitFor(() => expect(view().getAttribute("aria-checked")).toBe("false"));
      fireEvent.click(await screen.findByText("Profile"));
      fireEvent.click(screen.getByRole("radio", { name: /work/ }));
      await waitFor(() => expect(fetchSettings).toHaveBeenCalledWith("work"));
      fireEvent.click(view());
      expect(view().getAttribute("aria-checked")).toBe("true");
      release(terminal);
      await launch();
      await waitFor(() => expect(createSession).toHaveBeenCalled());
      expect(view().getAttribute("aria-checked")).toBe("true");
      expect(payload()).toMatchObject({ profile: "work", view: "structured" });
    });

    it("keeps a workspace choice made while the profile response is pending", async () => {
      vi.mocked(fetchProfiles).mockResolvedValue(PROFILES);
      const worktrees = { worktree: { enabled: true } } as never;
      let release!: (v: never) => void;
      vi.mocked(fetchSettings)
        .mockResolvedValueOnce(worktrees)
        .mockReturnValueOnce(new Promise((r) => (release = r)));
      renderWizard();
      await waitFor(() =>
        expect(screen.getByRole("switch", { name: "Create a worktree" }).getAttribute("aria-checked")).toBe("true"),
      );
      fireEvent.click(await screen.findByText("Profile"));
      fireEvent.click(screen.getByRole("radio", { name: /work/ }));
      await waitFor(() => expect(fetchSettings).toHaveBeenCalledWith("work"));
      fireEvent.click(screen.getByRole("button", { name: "Configure worktree" }));
      fireEvent.click(await screen.findByRole("switch", { name: "Workspace directory" }));
      fireEvent.click(screen.getByRole("button", { name: "Back" }));
      await act(async () => release(worktrees));
      await launch();
      await waitFor(() => expect(createSession).toHaveBeenCalled());
      expect(payload()).toMatchObject({ profile: "work", workspace: true });
    });

    it("resets a view set before the profile was picked", async () => {
      vi.mocked(fetchProfiles).mockResolvedValue(PROFILES);
      const confirmSpy = vi.spyOn(window, "confirm").mockReturnValue(true);
      try {
        vi.mocked(fetchSettings)
          .mockResolvedValueOnce({} as never)
          .mockResolvedValueOnce({ acp: { structured_view: "terminal" } } as never);
        renderWizard();
        fireEvent.click(await screen.findByRole("radio", { name: "Terminal view" }));
        fireEvent.click(await screen.findByText("Profile"));
        fireEvent.click(screen.getByRole("radio", { name: /work/ }));
        await launch();
        await waitFor(() => expect(createSession).toHaveBeenCalled());
        expect(payload()).toMatchObject({ profile: "work", view: "terminal" });
      } finally {
        confirmSpy.mockRestore();
      }
    });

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

describe("SessionWizard under StrictMode", () => {
  // The app root renders in StrictMode, whose dev setup/cleanup/setup must not leave the
  // wizard thinking it was closed.
  it("completes an ordinary Launch in the foreground", async () => {
    const onCreated = vi.fn();
    const onCreatedInBackground = vi.fn();
    render(
      <StrictMode>
        <SessionWizard
          onOpenSettingsTab={onOpenSettingsTab}
          servedProfile="default"
          onClose={vi.fn()}
          onCreated={onCreated}
          onCreatedInBackground={onCreatedInBackground}
          prefill={{ path: "/tmp/proj", tool: "claude" }}
        />
      </StrictMode>,
    );
    await launch();
    await waitFor(() => expect(onCreated).toHaveBeenCalledWith({ id: "s1" }));
    expect(onCreatedInBackground).not.toHaveBeenCalled();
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

  it("opens the Session on the first progress answer that names it, a long-poll", async () => {
    const pending = deferred();
    createSession.mockReturnValueOnce(pending.promise);
    vi.mocked(fetchCreateProgress).mockResolvedValueOnce({
      stage: "preparing",
      hook: null,
      output: [],
      session_id: "s1",
    });
    const { onCreatedInBackground } = renderWizard();
    await launch();
    await waitFor(() => expect(onOpenCreating).toHaveBeenCalledWith("s1"));
    expect(vi.mocked(fetchCreateProgress).mock.calls).toEqual([[payload().idempotency_key, true]]);
    pending.resolve({ ok: true, session: { id: "s1" } });
    await waitFor(() => expect(onCreatedInBackground).toHaveBeenCalled());
  });

  it("keeps polling once the form closes, the opened Session's only poller", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    onTestFinished(() => vi.useRealTimers());
    const pending = deferred();
    createSession.mockReturnValueOnce(pending.promise);
    const { unmount } = render(
      <SessionWizard
        onOpenSettingsTab={onOpenSettingsTab}
        servedProfile="default"
        onClose={vi.fn()}
        onCreated={vi.fn()}
        onOpenCreating={onOpenCreating}
        prefill={{ path: "/tmp/proj", tool: "claude" }}
      />,
    );
    await launch();
    await sessionOpens();
    unmount();
    const polled = vi.mocked(fetchCreateProgress).mock.calls.length;
    vi.mocked(fetchCreateProgress).mockResolvedValue({
      stage: "running_hooks",
      hook: "npm ci",
      output: ["added 3"],
    });
    // Three and a half intervals: one poller makes three requests, two would make six.
    await vi.advanceTimersByTimeAsync(700 * 3.5);
    expect(vi.mocked(fetchCreateProgress).mock.calls.length - polled).toBe(3);
    expect(creatingSession("s1")?.progress?.output).toEqual(["added 3"]);
    pending.resolve({ ok: true, session: { id: "s1" } });
    await waitFor(() => expect(creatingSession("s1")).toBeUndefined());
    vi.mocked(fetchCreateProgress).mockResolvedValue(null);
  });

  it("slows to the poll rate once the progress route keeps failing", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const created = deferred();
    onTestFinished(async () => {
      vi.useRealTimers();
      created.resolve({ ok: true, session: { id: "s1" } });
      await waitFor(() => expect(creatingSession("s1")).toBeUndefined());
    });
    createSession.mockReturnValueOnce(created.promise);
    renderWizard();
    await launch();
    await waitFor(() => expect(fetchCreateProgress).toHaveBeenCalled());
    const before = vi.mocked(fetchCreateProgress).mock.calls.length;
    await vi.advanceTimersByTimeAsync(7_000);
    // About 10 quick retries, then one per 700ms; at 100ms throughout it would be about 70.
    expect(vi.mocked(fetchCreateProgress).mock.calls.length - before).toBeLessThan(25);
    // Slower, not stopped: a later answer that names the Session still opens it.
    await sessionOpens();
  });

  it("a naming answer that lands after the create settled opens nothing", async () => {
    const created = deferred();
    const named = deferred();
    createSession.mockReturnValueOnce(created.promise);
    vi.mocked(fetchCreateProgress).mockReturnValueOnce(named.promise as never);
    const { onCreated } = renderWizard();
    await launch();
    await waitFor(() => expect(fetchCreateProgress).toHaveBeenCalled());
    await act(async () => {
      created.resolve({ ok: true, session: { id: "s1" } });
      named.resolve({ stage: "preparing", hook: null, output: [], session_id: "s1" });
    });
    await waitFor(() => expect(onCreated).toHaveBeenCalledWith({ id: "s1" }));
    expect(onOpenCreating).not.toHaveBeenCalled();
    expect(creatingSession("s1")).toBeUndefined();
  });

  it("retries a dropped request with the same idempotency key", async () => {
    createSession
      .mockResolvedValueOnce({ ok: false, error: "Network error", network: true })
      .mockResolvedValueOnce({ ok: true, session: { id: "s1" } });
    const { onCreated } = renderWizard();
    await launch();
    await waitFor(() => expect(onCreated).toHaveBeenCalledWith({ id: "s1" }), { timeout: 3000 });
    expect(createSession).toHaveBeenCalledTimes(2);
    expect(payload(1).idempotency_key).toBe(payload(0).idempotency_key);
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

  it("giving up on an opened Session's create lets that Session's view ask the Daemon", async () => {
    createSession.mockResolvedValue(LOST);
    renderWizard();
    await launch();
    await sessionOpens();
    expect(creatingSession("s1")).toBeDefined();

    vi.setSystemTime(Date.now() + DAY_MS + 1_000);
    await vi.advanceTimersByTimeAsync(10_000);
    await waitFor(() => expect(toastError).toHaveBeenCalledWith(expect.stringMatching(/Gave up waiting/)));
    expect(creatingSession("s1")).toBeUndefined();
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

  it("sends the first attempt plain and names its daemon run on every retry", async () => {
    renderWizard();
    await loseEveryResponse();
    await waitFor(() => expect(screen.getByText(/may still be created/)).toBeTruthy());
    expect(payload(0).retry_origin).toBeUndefined();
    const retries = createSession.mock.calls.slice(1).map(([body]) => body.retry_origin);
    expect(retries.length).toBeGreaterThan(0);
    expect(new Set(retries)).toEqual(new Set(["boot-1"]));

    // Launch resumes the same attempt, so it is a retry too.
    createSession.mockResolvedValue({ ok: true, session: { id: "s1" } });
    await launch();
    await waitFor(() => expect(payload(createSession.mock.calls.length - 1).retry_origin).toBe("boot-1"));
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

  it("an adopted create that succeeds leaves the open form's draft", async () => {
    const { key } = await launchInBackgroundAndClose();
    const draft = JSON.stringify([["initialPrompt", "newer"]]);
    localStorage.setItem("aoe-new-session-draft", draft);
    const onCreated = vi.fn();
    render(<SessionWizard servedProfile="default" onClose={vi.fn()} onCreated={onCreated} />);
    await waitFor(() => expect(screen.getByText(/may still be created/)).toBeTruthy());

    createSession.mockResolvedValue({ ok: true, session: { id: "s1" } });
    await launch();
    await waitFor(() => expect(onCreated).toHaveBeenCalledWith({ id: "s1" }));
    expect(payload(createSession.mock.calls.length - 1).idempotency_key).toBe(key);
    expect(localStorage.getItem("aoe-new-session-draft")).toBe(draft);
  });

  it("the app-level owner reconciles a closed wizard's create once the server answers", async () => {
    const onCreatedByOwner = vi.fn();
    startPendingCreates({ onCreated: onCreatedByOwner, onFailed: vi.fn(), onUnknown: vi.fn() });
    const { key } = await launchInBackgroundAndClose();

    createSession.mockResolvedValue({ ok: true, session: { id: "s1" } });
    await vi.advanceTimersByTimeAsync(60_000);
    await waitFor(() => expect(onCreatedByOwner).toHaveBeenCalledWith({ id: "s1" }, expect.anything()));
    expect(payload(createSession.mock.calls.length - 1).idempotency_key).toBe(key);
    // Resolved, so a later wizard starts a fresh request.
    renderWizard();
    expect(screen.queryByText(/may still be created/)).toBeNull();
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

  it("an adopted create refused in the background toasts plainly, since there is no form to reopen", async () => {
    await launchInBackgroundAndClose();
    const action = vi.fn();
    toastBus.handler = { ...toastBus.handler!, action };
    let finish!: (r: unknown) => void;
    createSession.mockReturnValue(new Promise((r) => (finish = r)));
    render(
      <SessionWizard
        onOpenSettingsTab={onOpenSettingsTab}
        servedProfile="default"
        onClose={vi.fn()}
        onCreated={vi.fn()}
        onOpenCreating={onOpenCreating}
        onCreatedInBackground={vi.fn()}
        onReopenFailure={vi.fn()}
        prefill={{ path: "/tmp/other", tool: "claude" }}
      />,
    );
    await waitFor(() => expect(screen.getByText(/may still be created/)).toBeTruthy());
    await launch();
    await sessionOpens();
    await act(async () => finish(REFUSED));
    await waitFor(() => expect(toastError).toHaveBeenCalledWith("Session was not created: boom"));
    expect(action).not.toHaveBeenCalled();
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
    expect(payload().profile).toBeUndefined();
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

  it("waits for served registry scope instead of guessing the machine default", async () => {
    vi.mocked(fetchProfiles).mockResolvedValueOnce(profiles as never);
    vi.mocked(fetchSettings).mockResolvedValue({});
    const view = render(
      <SessionWizard onOpenSettingsTab={onOpenSettingsTab} onClose={() => {}} onCreated={() => {}} />,
    );
    fireEvent.click(screen.getByTestId("wizard-project-row"));
    await waitFor(() => expect(fetchProfiles).toHaveBeenCalled());
    expect(fetchSettings).not.toHaveBeenCalled();
    expect(fetchProjects).not.toHaveBeenCalled();
    view.rerender(
      <SessionWizard
        onOpenSettingsTab={onOpenSettingsTab}
        servedProfile="Alpha"
        onClose={() => {}}
        onCreated={() => {}}
      />,
    );
    await waitFor(() => expect(fetchSettings).toHaveBeenCalledWith("Alpha"));
    await waitFor(() => expect(fetchProjects).toHaveBeenCalledWith({ profile: "Alpha" }));
  });

  it("recovers a single served profile after an initial failure without reseeding dirty choices", async () => {
    vi.mocked(fetchProfiles).mockResolvedValueOnce([{ name: "Alpha", is_default: false }] as never);
    vi.mocked(fetchSettings).mockImplementation(async (profile) => settings(profile!));
    let publish!: (profile: string) => void;
    let attempts = 0;
    const retry = vi.fn(async () => {
      if (++attempts > 1) publish("Alpha");
    });
    function Harness() {
      const [served, setServed] = useState<string>();
      publish = setServed;
      return (
        <SessionWizard
          onOpenSettingsTab={onOpenSettingsTab}
          servedProfile={served}
          onRetryServedProfile={retry}
          prefill={{ path: "/tmp/proj", tool: "claude" }}
          onClose={() => {}}
          onCreated={() => {}}
        />
      );
    }
    render(<Harness />);
    const retryButton = await screen.findByRole("button", { name: "Retry server profile" });
    await waitFor(() => expect(retryButton.hasAttribute("disabled")).toBe(false));
    expect(screen.getByText(/Launch session/).closest("button")!.disabled).toBe(true);
    expect(fetchSettings).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("switch", { name: "Yolo mode" }));
    fireEvent.click(retryButton);
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalled());
    expect(payload()).toMatchObject({ yolo_mode: true });
    expect(payload().profile).toBeUndefined();
    expect(fetchProjects).toHaveBeenCalledWith({ profile: "Alpha" });
    expect(vi.mocked(fetchSettings).mock.calls.some(([profile]) => profile === "Main")).toBe(false);
  });

  it.each([false, true])(
    "resolves Server default after explicit Beta and preserves newer view edits (%s)",
    async (editWhilePending) => {
      const confirmSpy = vi.spyOn(window, "confirm").mockReturnValue(true);
      try {
        vi.mocked(fetchProfiles).mockResolvedValueOnce(profiles as never);
        const pending = Promise.withResolvers<SettingsResponse | null>();
        vi.mocked(fetchSettings).mockImplementation(async (profile) =>
          profile === "Alpha" ? pending.promise : settings(profile!),
        );
        let publish!: (profile: string) => void;
        const retry = async () => publish("Alpha");
        function Harness() {
          const [served, setServed] = useState<string>();
          publish = setServed;
          return (
            <SessionWizard
              onOpenSettingsTab={onOpenSettingsTab}
              servedProfile={served}
              onRetryServedProfile={retry}
              prefill={{ path: "/tmp/proj", tool: "claude", profile: "Beta", yoloMode: true }}
              onClose={() => {}}
              onCreated={() => {}}
            />
          );
        }
        render(<Harness />);
        const structured = () => screen.getByRole("radio", { name: "Structured view" });
        await waitFor(() => expect(structured().getAttribute("aria-checked")).toBe("false"));
        fireEvent.click(structured());
        await screen.findByText("Profile");
        open("Profile");
        fireEvent.click(screen.getByRole("radio", { name: /Server default/ }));
        await waitFor(() => expect(fetchSettings).toHaveBeenCalledWith("Alpha"));
        if (editWhilePending) {
          fireEvent.click(screen.getByRole("radio", { name: "Terminal view" }));
          fireEvent.click(structured());
        }
        await act(async () => pending.resolve(settings("Alpha")));
        await launch();
        await waitFor(() => expect(createSession).toHaveBeenCalled());
        expect(payload()).toMatchObject({
          yolo_mode: false,
          view: editWhilePending ? "structured" : "terminal",
        });
        expect(payload().profile).toBeUndefined();
        expect(confirmSpy).toHaveBeenCalledTimes(1);
      } finally {
        confirmSpy.mockRestore();
      }
    },
  );
});
// #4517: only a sandboxed launch has to wait on the Docker probe.
describe("SessionWizard Docker readiness", () => {
  const launchButton = () => screen.getByText(/Launch session/).closest("button") as HTMLButtonElement;
  const pendingProbe = () => {
    let answer!: (v: DockerStatusResponse) => void;
    vi.mocked(fetchDockerStatus).mockReturnValueOnce(new Promise((r) => (answer = r)));
    return (available: boolean) => answer({ available, runtime: "docker", runtime_name: "Docker" });
  };

  it("a reopened sandboxed hook failure holds both resends for the probe", async () => {
    const answer = pendingProbe();
    const restore = {
      data: { ...initialData, path: "/tmp/proj", tool: "claude", sandboxEnabled: true },
      failure: { code: "hook_failed", stage: "running_hooks", message: "exit 1", reference: null },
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
    const action = (id: string) => screen.getByTestId(`create-failure-${id}`) as HTMLButtonElement;
    await waitFor(() => expect(screen.getByTestId("wizard-agent-row").textContent).toContain("claude"));
    await act(async () => {});
    expect([action("try_again").disabled, action("create_without_setup").disabled]).toEqual([true, true]);
    answer(true);
    await waitFor(() => expect(action("create_without_setup").disabled).toBe(false));
    expect(action("try_again").disabled).toBe(false);
  });

  it("enables Launch without waiting for Docker when the sandbox is off", async () => {
    pendingProbe();
    renderWizard();
    await waitFor(() => expect(launchButton().disabled).toBe(false));
  });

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

  it("re-holds Launch when a profile switch turns the sandbox on while the probe is pending", async () => {
    const answer = pendingProbe();
    vi.mocked(fetchProfiles).mockResolvedValue([
      { name: "default", is_default: true },
      { name: "work", is_default: false },
    ]);
    vi.mocked(fetchSettings).mockImplementation((async (profile?: string) =>
      profile === "work" ? { sandbox: { enabled_by_default: true } } : {}) as never);
    renderWizard();
    await waitFor(() => expect(launchButton().disabled).toBe(false));

    fireEvent.click(await screen.findByText("Profile"));
    fireEvent.click(screen.getByRole("radio", { name: /work/ }));
    const sandbox = () => screen.getByRole("switch", { name: "Run in a safe container" });
    await waitFor(() => expect(sandbox().getAttribute("aria-checked")).toBe("true"));
    expect(launchButton().disabled).toBe(true);

    answer(true);
    await waitFor(() => expect(launchButton().disabled).toBe(false));
  });
});

describe("SessionWizard Group field", () => {
  it("never offers one profile's Groups under another while its list loads", async () => {
    vi.mocked(fetchProfiles).mockResolvedValue([
      { name: "default", is_default: true },
      { name: "work", is_default: false },
    ]);
    vi.mocked(fetchGroups).mockResolvedValueOnce([{ path: "home-group", session_count: 1 }]);
    renderWizard();
    const field = await screen.findByRole("combobox", { name: "Group" });
    fireEvent.focus(field);
    await screen.findByRole("option", { name: "home-group · 1 session" });
    fireEvent.blur(field);
    let release: (groups: { path: string; session_count: number }[]) => void = () => {};
    vi.mocked(fetchGroups).mockReturnValueOnce(new Promise((resolve) => (release = resolve)));
    fireEvent.click(await screen.findByText("Profile"));
    fireEvent.click(screen.getByRole("radio", { name: /work/ }));
    await waitFor(() => expect(fetchGroups).toHaveBeenLastCalledWith("work"));
    const again = await screen.findByRole("combobox", { name: "Group" });
    fireEvent.focus(again);
    expect(screen.queryByRole("option", { name: /home-group/ })).toBeNull();
    await act(async () => release([{ path: "work-group", session_count: 2 }]));
    await screen.findByRole("option", { name: "work-group · 2 sessions" });
  });

  it("refetches Groups when the served profile changes, dropping the old list first", async () => {
    vi.mocked(fetchGroups).mockResolvedValueOnce([{ path: "alpha-group", session_count: 1 }]);
    const props = {
      onClose: () => {},
      onCreated: () => {},
      prefill: { path: "/tmp/proj", tool: "claude" },
    };
    const view = render(<SessionWizard onOpenSettingsTab={onOpenSettingsTab} servedProfile="Alpha" {...props} />);
    const field = await screen.findByRole("combobox", { name: "Group" });
    fireEvent.focus(field);
    await screen.findByRole("option", { name: "alpha-group · 1 session" });
    fireEvent.blur(field);
    let release: (groups: { path: string; session_count: number }[]) => void = () => {};
    vi.mocked(fetchGroups).mockReturnValueOnce(new Promise((resolve) => (release = resolve)));
    const calls = vi.mocked(fetchGroups).mock.calls.length;
    view.rerender(<SessionWizard onOpenSettingsTab={onOpenSettingsTab} servedProfile="Beta" {...props} />);
    await waitFor(() => expect(vi.mocked(fetchGroups).mock.calls.length).toBe(calls + 1));
    fireEvent.focus(field);
    expect(screen.queryByRole("option", { name: /alpha-group/ })).toBeNull();
    await act(async () => release([{ path: "beta-group", session_count: 2 }]));
    await screen.findByRole("option", { name: "beta-group · 2 sessions" });
  });

  it("launches with the typed group while its list is open", async () => {
    vi.mocked(fetchGroups).mockResolvedValue([{ path: "client/api", session_count: 2 }]);
    renderWizard();
    const field = await screen.findByRole("combobox", { name: "Group" });
    fireEvent.focus(field);
    fireEvent.change(field, { target: { value: "client/new" } });
    expect(field.getAttribute("aria-expanded")).toBe("true");
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload()).toMatchObject({ group: "client/new" });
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

  it("states what each value does", async () => {
    renderWizard();
    await waitFor(() => expect(yoloRow()).toContain("asks before running commands"));
    expect(yolo().disabled).toBe(false);
    fireEvent.click(yolo());
    expect(yoloRow()).toContain("skips permission prompts");
  });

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

  it("keeps a profile's Yolo mode default for an agent that can turn it off", async () => {
    vi.mocked(fetchProfileAgents).mockResolvedValue([
      agent("claude"),
      agent("pi", { always_yolo: true, acp_capable: false }),
    ]);
    vi.mocked(fetchSettings).mockResolvedValueOnce({
      session: { yolo_mode_default: true },
      sandbox: {},
    } as never);
    renderWizard({ path: "/tmp/proj", tool: "pi" });
    await waitFor(() => expect(yoloRow()).toContain("always on for pi"));
    pickAgent("claude");
    await waitFor(() => expect(yoloRow()).toContain("skips permission prompts"));
    expect(yolo().getAttribute("aria-checked")).toBe("true");
  });

  it("locks on for a custom agent with its own adapter only in the view that runs its always-Yolo base", async () => {
    // A structured session runs own-pi's adapter; a terminal one runs the Pi CLI it detects as.
    const ownPi = agent("own-pi", { kind: "custom", always_yolo: true, acp_always_yolo: false });
    vi.mocked(fetchProfileAgents).mockResolvedValue([agent("claude"), ownPi]);
    vi.mocked(fetchSettings).mockResolvedValueOnce({
      session: { yolo_mode_default: false },
      sandbox: {},
    } as never);
    renderWizard({ path: "/tmp/proj", tool: "own-pi" });
    await waitFor(() => expect(yoloRow()).toContain("asks before running commands"));
    expect(yolo().disabled).toBe(false);
    fireEvent.click(screen.getByRole("radio", { name: "Terminal view" }));
    await waitFor(() => expect(yoloRow()).toContain("always on for own-pi"));
    expect(yolo().disabled).toBe(true);
    fireEvent.click(screen.getByRole("radio", { name: "Structured view" }));
    await waitFor(() => expect(yoloRow()).toContain("asks before running commands"));
  });

  const AGENTS = [agent("claude"), agent("pi", { always_yolo: true, acp_capable: false })];
  const launchButton = () => screen.getByText(/Launch session/).closest("button") as HTMLButtonElement;

  it("reads a custom agent's Yolo mode from the profile it creates in", async () => {
    vi.mocked(fetchProfiles).mockResolvedValueOnce([
      { name: "alpha", is_default: true },
      { name: "beta", is_default: false },
    ]);
    // Alpha's `wrapper` runs Pi and Beta's runs Claude. Beta's first answer is held.
    const wrapper = (always_yolo: boolean) => [
      agent("claude"),
      agent("wrapper", {
        kind: "custom",
        always_yolo,
        acp_always_yolo: always_yolo,
        display_name: always_yolo ? "Pi wrapper" : "Claude wrapper",
      }),
    ];
    let answerBeta: (agents: AgentInfo[]) => void = () => {};
    let betaCalls = 0;
    vi.mocked(fetchProfileAgents).mockImplementation((profile) => {
      if (profile !== "beta") return Promise.resolve(wrapper(true));
      return betaCalls++ === 0 ? new Promise((resolve) => (answerBeta = resolve)) : Promise.resolve(wrapper(false));
    });
    const pickProfile = async (name: string) => {
      fireEvent.click(await screen.findByText("Profile"));
      fireEvent.click(screen.getByRole("radio", { name: new RegExp(name) }));
    };
    renderWizard({ path: "/tmp/proj", tool: "wrapper" }, "alpha");
    await waitFor(() => expect(yoloRow()).toContain("always on for wrapper"));

    await pickProfile("beta");
    await waitFor(() => expect(yoloRow()).toContain("checking the agent…"));
    expect(launchButton().disabled).toBe(true);
    await pickProfile("alpha");
    await waitFor(() => expect(yoloRow()).toContain("always on for wrapper"));
    // Beta's late answer is for a profile no longer selected.
    await act(async () => answerBeta(wrapper(false)));
    expect(yoloRow()).toContain("always on for wrapper");

    await pickProfile("beta");
    await waitFor(() => expect(yoloRow()).toContain("asks before running commands"));
    expect(yolo().disabled).toBe(false);
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload()).toMatchObject({ profile: "beta", tool: "wrapper", yolo_mode: false });
    // The app-wide names stay the served profile's; read before the hook's own load answers.
    expect(renderHook(() => useAgentDisplayNames()).result.current("wrapper")).toBe("Pi wrapper");
  });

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

  it("retries a failed agent list, keeping Launch off until it loads", async () => {
    vi.mocked(fetchProfileAgents).mockResolvedValueOnce(null).mockResolvedValue(AGENTS);
    renderWizard({ path: "/tmp/proj", tool: "pi" });
    await screen.findByText(/Couldn't load the agent list/);
    expect(yoloRow()).toContain("checking the agent…");
    expect(launchButton().disabled).toBe(true);
    await waitFor(() => expect(yoloRow()).toContain("always on for pi"), { timeout: 3000 });
    expect(fetchProfileAgents).toHaveBeenCalledTimes(2);
    expect(screen.queryByText(/Couldn't load the agent list/)).toBeNull();
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload()).toMatchObject({ tool: "pi", yolo_mode: false });
  });

  it("stops retrying a profile the Daemon doesn't have, and loads the next one chosen", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      vi.mocked(fetchProfiles).mockResolvedValueOnce([
        { name: "gone", is_default: true },
        { name: "beta", is_default: false },
      ]);
      vi.mocked(fetchProfileAgents).mockImplementation((profile) =>
        Promise.resolve(profile === "gone" ? "profile_not_found" : AGENTS),
      );
      renderWizard({ path: "/tmp/proj", tool: "pi" }, "gone");
      await screen.findByText('The profile "gone" no longer exists. Choose another profile to launch.');
      expect(launchButton().disabled).toBe(true);
      await act(async () => vi.advanceTimersByTimeAsync(60_000));
      expect(vi.mocked(fetchProfileAgents).mock.calls.filter(([p]) => p === "gone")).toHaveLength(1);

      fireEvent.click(await screen.findByText("Profile"));
      fireEvent.click(screen.getByRole("radio", { name: /beta/ }));
      await waitFor(() => expect(yoloRow()).toContain("always on for pi"));
      expect(screen.queryByText(/no longer exists/)).toBeNull();
      await waitFor(() => expect(launchButton().disabled).toBe(false));
    } finally {
      vi.useRealTimers();
    }
  });

  it("offers the Profile row for a deleted served Profile with one Profile left", async () => {
    vi.mocked(fetchProfiles).mockResolvedValue([{ name: "default", is_default: true }]);
    vi.mocked(fetchProfileAgents).mockImplementation((profile) =>
      Promise.resolve(profile === "gone" ? "profile_not_found" : AGENTS),
    );
    keepFolded();
    renderWizard({ path: "/tmp/proj", tool: "pi" }, "gone");
    await screen.findByText(/The profile "gone" no longer exists/);
    const profileRow = await screen.findByRole("button", { name: /^Profile:/ });
    const toggle = screen.getByTestId("wizard-more-options");
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    expect(toggle.textContent).toBe("More options");
    fireEvent.click(profileRow);
    fireEvent.click(await screen.findByRole("radio", { name: /^default/ }));
    fireEvent.click(await screen.findByTestId("wizard-more-options"));
    await waitFor(() => expect(yoloRow()).toContain("always on for pi"));
    expect(screen.queryByText(/no longer exists/)).toBeNull();
    await waitFor(() => expect(launchButton().disabled).toBe(false));
  });

  it("keeps the Profile row hidden for one Profile while its agent list fails", async () => {
    vi.mocked(fetchProfiles).mockResolvedValue([{ name: "default", is_default: true }]);
    vi.mocked(fetchProfileAgents).mockResolvedValue(null);
    renderWizard({ path: "/tmp/proj", tool: "pi" });
    await screen.findByText(/Couldn't load the agent list/);
    expect(screen.queryByText("Profile")).toBeNull();
  });

  it("names a deleted Profile even when its project lookup failed too", async () => {
    vi.mocked(fetchProfileAgents).mockResolvedValue("profile_not_found");
    vi.mocked(fetchProjects).mockResolvedValue(null);
    renderWizard({ path: "/tmp/proj", tool: "pi" }, "gone");
    await waitFor(() => expect(fetchProjects).toHaveBeenCalledWith({ profile: "gone" }));
    await act(async () => {});
    expect(screen.getByText('The profile "gone" no longer exists. Choose another profile to launch.')).toBeTruthy();
    expect(screen.queryByText(/Could not load this project's settings/)).toBeNull();
  });

  it("drops the last Profile's agents when the next one's list fails", async () => {
    vi.mocked(fetchProfiles).mockResolvedValueOnce([
      { name: "alpha", is_default: true },
      { name: "beta", is_default: false },
    ]);
    vi.mocked(fetchProfileAgents).mockImplementation((profile) =>
      Promise.resolve(profile === "alpha" ? [agent("claude"), agent("aider")] : null),
    );
    const agentButton = () => screen.queryByRole("button", { name: /^aider/ });
    renderWizard({ path: "/tmp/proj", tool: "claude" }, "alpha");
    await waitFor(() => expect(yoloRow()).toContain("asks before running commands"));
    fireEvent.click(screen.getByTestId("wizard-agent-row"));
    expect(agentButton()).not.toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Done" }));

    fireEvent.click(await screen.findByText("Profile"));
    fireEvent.click(screen.getByRole("radio", { name: /beta/ }));
    await screen.findByText(/Couldn't load the agent list/);
    fireEvent.click(screen.getByTestId("wizard-agent-row"));
    expect(agentButton()).toBeNull();
  });

  it("launches a name-only form without the agent list", async () => {
    // The retry never answers, so the list stays failed.
    vi.mocked(fetchProfileAgents)
      .mockResolvedValueOnce(null)
      .mockReturnValueOnce(new Promise(() => {}));
    render(
      <SessionWizard
        onOpenSettingsTab={onOpenSettingsTab}
        servedProfile="default"
        onClose={vi.fn()}
        onCreated={vi.fn()}
        nameOnly
      />,
    );
    await waitFor(() => expect(fetchProfileAgents).toHaveBeenCalled());
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(screen.queryByText(/Couldn't load the agent list/)).toBeNull();
  });
});

describe("SessionWizard Container runtime", () => {
  const down = (runtime: string, runtime_name: string) => () =>
    Promise.resolve({ available: false, runtime, runtime_name });
  it.each<[string, () => Promise<unknown>, string]>([
    ["Docker", down("docker", "Docker"), "Docker is not running"],
    ["Podman", down("podman", "Podman"), "Podman is not running"],
    ["Apple Container", down("apple_container", "Apple Container"), "Apple Container is not running"],
    // fetchDockerStatus never rejects: a failed request resolves to this fallback.
    [
      "a failed status request",
      () => Promise.resolve({ available: false, runtime: null, runtime_name: null }),
      "Container runtime is not running",
    ],
  ])("names %s when it isn't running, in the row and the launch error", async (_label, status, message) => {
    vi.mocked(fetchDockerStatus).mockImplementationOnce(status as never);
    renderWizard({ path: "/tmp/proj", tool: "claude", sandboxEnabled: true });
    await waitFor(() => expect(screen.getByTestId("wizard-sandbox-row").textContent).toContain(message));
    await launch();
    expect(await screen.findByText(`Sandbox unavailable: ${message}. Turn it off to launch.`)).toBeTruthy();
    expect(createSession).not.toHaveBeenCalled();
  });
});

describe("SessionWizard Sandbox image status", () => {
  afterEach(() => {
    vi.mocked(fetchDockerStatus)
      .mockReset()
      .mockResolvedValue({ available: false, runtime: "docker", runtime_name: "Docker" });
  });

  it("leads the row with the status of the Profile's image, checked fresh on open", async () => {
    vi.mocked(fetchDockerStatus).mockResolvedValue({
      available: true,
      runtime: "docker",
      runtime_name: "Docker",
    });
    vi.mocked(fetchSettings).mockResolvedValueOnce({
      sandbox: { enabled_by_default: true, default_image: "ghcr.io/x/sb:1" },
    } as never);
    vi.mocked(fetchSandboxImageStatus).mockResolvedValueOnce({
      image: "ghcr.io/x/sb:1",
      state: "available",
      remote_digest: "sha256:b",
      pull: { state: "idle" },
    } as never);
    renderWizard();
    const row = screen.getByTestId("wizard-sandbox-row");
    await waitFor(() => expect(row.textContent).toContain("Update available · ghcr.io/x/sb:1"));
    expect(vi.mocked(fetchSandboxImageStatus).mock.calls).toEqual([
      ["ghcr.io/x/sb:1", { fresh: true, profile: "default" }],
    ]);

    fireEvent.click(screen.getByRole("switch", { name: "Run in a safe container" }));
    expect(row.textContent).toContain("run on the host");
    expect(row.textContent).not.toContain("Update available");
  });

  it("asks for the served profile's automatic image when no image is set", async () => {
    vi.mocked(fetchDockerStatus).mockResolvedValue({
      available: true,
      runtime: "docker",
      runtime_name: "Docker",
    });
    vi.mocked(fetchSettings).mockResolvedValueOnce({
      sandbox: { enabled_by_default: true },
    } as never);
    vi.mocked(fetchSandboxImageStatus).mockResolvedValueOnce({
      image: "ghcr.io/x/sb:2",
      state: "current",
      pull: { state: "idle" },
    } as never);
    renderWizard();
    await waitFor(() => expect(vi.mocked(fetchSandboxImageStatus)).toHaveBeenCalled());
    expect(vi.mocked(fetchSandboxImageStatus).mock.calls[0]).toEqual([undefined, { fresh: true, profile: "default" }]);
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
    vi.mocked(fetchSettings).mockResolvedValue({ sandbox: { default_image: IMAGE } } as never);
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

  describe("while the image downloads", () => {
    const RUNNING = {
      ...UPDATE,
      state: "current",
      pull: { state: "running", phase: "downloading", layers_done: 3, layers_known: 7 },
    };
    const choice = (name: string) => screen.findByRole("radio", { name: new RegExp(`^${name}`) });

    it("offers Wait, by default, and Launch joins the download and says it waits", async () => {
      const started = vi.fn();
      window.addEventListener(SANDBOX_IMAGE_PULL_STARTED_EVENT, started);
      onTestFinished(() => window.removeEventListener(SANDBOX_IMAGE_PULL_STARTED_EVENT, started));
      let resolve!: (v: unknown) => void;
      createSession.mockReturnValueOnce(new Promise((r) => (resolve = r)));
      vi.mocked(fetchCreateProgress).mockResolvedValue({
        stage: "pulling_image",
        hook: null,
        output: [],
      });
      onTestFinished(() => {
        resolve({ ok: true, session: { id: "s1" } });
        vi.mocked(fetchCreateProgress).mockResolvedValue(null);
      });
      open(RUNNING);
      const group = await screen.findByRole("radiogroup", { name: "Sandbox image" });
      expect(group.textContent).toContain(
        "An update is downloading (3 of 7 layers). This Session starts on the new image when it finishes.",
      );
      expect(((await choice("Wait for the update")) as HTMLInputElement).checked).toBe(true);
      expect(screen.queryByRole("checkbox", { name: "Pull latest image first" })).toBeNull();
      await launch();
      await waitFor(() => expect(createSession).toHaveBeenCalledOnce());
      expect(payload(0).pull_latest_image).toBe(true);
      expect(started).toHaveBeenCalledOnce();
      await sessionOpens();
      expect(creatingSession("s1")?.waitingForUpdate).toBe(true);
    });

    it("says a resend pulls on its own once the download it would have joined has ended", async () => {
      vi.useFakeTimers({ shouldAdvanceTime: true });
      // The last create stays out until the test ends, then settles so its poller and Creating entry go.
      let settleLast: (result: object) => void = () => {};
      onTestFinished(async () => {
        vi.useRealTimers();
        vi.mocked(fetchCreateProgress).mockResolvedValue(null);
        settleLast({ ok: false, error: "test over" });
        await waitFor(() => expect(creatingSession("s1")).toBeUndefined());
      });
      let current: object = RUNNING;
      open(RUNNING);
      vi.mocked(fetchSandboxImageStatus).mockImplementation(async (image) =>
        image === IMAGE ? (current as never) : null,
      );
      await choice("Wait for the update");
      // Every response to the first send is lost, so its outcome is unknown.
      createSession.mockResolvedValue({
        ok: false,
        error: "Network error: offline",
        network: true,
      });
      await launch();
      await vi.advanceTimersByTimeAsync(60_000);
      await waitFor(() => expect(screen.getByText(/may still be created/)).toBeTruthy());
      // The download ends before the user resends.
      current = { ...UPDATE, state: "current", pull: { state: "done" } };
      await vi.advanceTimersByTimeAsync(RUNNING_RECHECK_MS * 2);
      createSession.mockReturnValue(new Promise((resolve) => (settleLast = resolve)));
      vi.mocked(fetchCreateProgress).mockResolvedValue({
        stage: "pulling_image",
        hook: null,
        output: [],
      });
      const sent = createSession.mock.calls.length;
      await launch();
      await waitFor(() => expect(createSession).toHaveBeenCalledTimes(sent + 1));
      expect(payload(sent).pull_latest_image).toBe(true);
      await sessionOpens();
      expect(creatingSession("s1")?.waitingForUpdate).toBe(false);
    });

    it("says a network retry pulls on its own once the download it would have joined has ended", async () => {
      vi.useFakeTimers({ shouldAdvanceTime: true });
      // The last create stays out until the test ends, then settles so its poller and Creating entry go.
      let settleLast: (result: object) => void = () => {};
      onTestFinished(async () => {
        vi.useRealTimers();
        vi.mocked(fetchCreateProgress).mockResolvedValue(null);
        settleLast({ ok: false, error: "test over" });
        await waitFor(() => expect(creatingSession("s1")).toBeUndefined());
      });
      let current: object = RUNNING;
      open(RUNNING);
      vi.mocked(fetchSandboxImageStatus).mockImplementation(async (image) =>
        image === IMAGE ? (current as never) : null,
      );
      await choice("Wait for the update");
      let loseFirst: (result: object) => void = () => {};
      createSession.mockImplementationOnce(() => new Promise((resolve) => (loseFirst = resolve)));
      createSession.mockReturnValue(new Promise((resolve) => (settleLast = resolve)));
      vi.mocked(fetchCreateProgress).mockResolvedValue({
        stage: "pulling_image",
        hook: null,
        output: [],
      });
      await launch();
      await waitFor(() => expect(createSession).toHaveBeenCalledOnce());
      // The download ends while the first send is out, and then its answer is lost.
      current = { ...UPDATE, state: "current", pull: { state: "done" } };
      await vi.advanceTimersByTimeAsync(RUNNING_RECHECK_MS * 2);
      loseFirst({ ok: false, error: "Network error: offline", network: true });
      await vi.advanceTimersByTimeAsync(2_000);
      await waitFor(() => expect(createSession).toHaveBeenCalledTimes(2));
      await sessionOpens();
      expect(creatingSession("s1")?.waitingForUpdate).toBe(false);
    });

    it("Start now launches on the current image without joining", async () => {
      const started = vi.fn();
      window.addEventListener(SANDBOX_IMAGE_PULL_STARTED_EVENT, started);
      onTestFinished(() => window.removeEventListener(SANDBOX_IMAGE_PULL_STARTED_EVENT, started));
      open(RUNNING);
      fireEvent.click(await choice("Start now on the current image"));
      await launch();
      await waitFor(() => expect(createSession).toHaveBeenCalledOnce());
      expect(payload(0).pull_latest_image).toBeUndefined();
      expect(started).not.toHaveBeenCalled();
    });
  });

  it("shows no image option at all when the image is current and nothing downloads", async () => {
    open({ ...UPDATE, state: "current" });
    const row = screen.getByTestId("wizard-sandbox-row");
    await waitFor(() => expect(row.textContent).toContain(IMAGE));
    expect(screen.queryByTestId("wizard-pull-latest")).toBeNull();
    expect(screen.queryByTestId("wizard-wait-for-update")).toBeNull();
  });

  it("unchecking it launches with the current image", async () => {
    open(UPDATE);
    fireEvent.click(await box());
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledOnce());
    expect(payload(0).pull_latest_image).toBeUndefined();
  });

  it("is not offered in Terminal view", async () => {
    open(UPDATE);
    await box();
    fireEvent.click(screen.getByRole("radio", { name: "Terminal view" }));
    expect(screen.queryByRole("checkbox", { name: "Pull latest image first" })).toBeNull();
    expect(screen.getByTestId("wizard-sandbox-row").textContent).toContain("Update available");
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledOnce());
    expect(payload(0).pull_latest_image).toBeUndefined();
  });

  it("when the Daemon won't pull, it is disabled and shows the command to run instead", async () => {
    open({ ...UPDATE, pull_blocked: "disabled" });
    const input = await box();
    expect(input.disabled).toBe(true);
    expect(input.checked).toBe(false);
    const hint = screen.getByTestId("wizard-pull-latest");
    expect(hint.textContent).toContain(`docker pull ${IMAGE}`);
    expect(hint.textContent).toContain("Run this on the Daemon's machine, then reopen this dialog.");
    expect(screen.getByRole("button", { name: `Copy docker pull ${IMAGE}` })).toBeTruthy();
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledOnce());
    expect(payload(0).pull_latest_image).toBeUndefined();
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

  it("a hooks refusal that ends the wait answer unnamed keeps the form open with the question", async () => {
    let refuse!: (r: unknown) => void;
    createSession.mockReturnValueOnce(new Promise((r) => (refuse = r)));
    let answer!: (p: unknown) => void;
    vi.mocked(fetchCreateProgress).mockReturnValueOnce(new Promise((r) => (answer = r)));
    renderWizard({ path: "/tmp/proj", tool: "claude" });
    await launch();
    await waitFor(() => expect(fetchCreateProgress).toHaveBeenCalledWith(payload().idempotency_key, true));
    await act(async () => {
      answer({ stage: "preparing", hook: null, output: [] });
      refuse(failure("agent_hooks_not_approved", "preparing", "not approved"));
    });
    const question = await screen.findByRole("group", { name: "Allow agent hooks to launch" });
    expect(question.getAttribute("data-testid")).toBe("create-failure");
    expect(onOpenCreating).not.toHaveBeenCalled();
  });

  it("Retry asks the Container runtime again and, still down, makes Launch without Sandbox the way forward", async () => {
    createSession.mockResolvedValueOnce(UNAVAILABLE);
    sandboxed();
    await launch();
    await screen.findByTestId("create-failure");
    await waitFor(() => expect(document.activeElement).toBe(box()));
    expect(screen.getByTestId("wizard-sandbox-row").textContent).toContain("couldn't start");
    vi.mocked(fetchDockerStatus).mockResolvedValueOnce({
      available: false,
      runtime: "docker",
      runtime_name: "Docker",
    });
    const checks = vi.mocked(fetchDockerStatus).mock.calls.length;

    fireEvent.click(screen.getByTestId("create-failure-retry_runtime"));
    await waitFor(() => expect(fetchDockerStatus).toHaveBeenCalledTimes(checks + 1));
    const actions = await waitFor(() => {
      const buttons = Array.from(box().querySelectorAll("button")).map((b) => b.textContent);
      expect(buttons[0]).toBe("Launch without Sandbox");
      return buttons;
    });
    expect(actions.slice(0, 2)).toEqual(["Launch without Sandbox", "Retry"]);
    expect(screen.getByTestId("wizard-sandbox-row").textContent).toContain("Docker is not running");
    expect(createSession).toHaveBeenCalledOnce();
  });

  it.each([
    ["on the first Retry", [true]],
    ["after a Retry that found it still down", [false, true]],
  ])("Retry resends under a new key once the Container runtime answers %s", async (_label, answers) => {
    createSession.mockResolvedValueOnce(UNAVAILABLE);
    sandboxed();
    await launch();
    for (const available of answers) {
      vi.mocked(fetchDockerStatus).mockResolvedValueOnce({
        available,
        runtime: "docker",
        runtime_name: "Docker",
      });
      const checks = vi.mocked(fetchDockerStatus).mock.calls.length;
      fireEvent.click(await screen.findByTestId("create-failure-retry_runtime"));
      await waitFor(() => expect(fetchDockerStatus).toHaveBeenCalledTimes(checks + 1));
    }
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(2));
    expect(payload(1).sandbox).toBe(payload(0).sandbox);
    expect(payload(1).idempotency_key).not.toBe(payload(0).idempotency_key);
  });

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

  it("turning the Sandbox off by hand takes down the box and the row's cue", async () => {
    createSession.mockResolvedValueOnce(UNAVAILABLE);
    sandboxed();
    await launch();
    await screen.findByTestId("create-failure");
    fireEvent.click(screen.getByRole("switch", { name: "Run in a safe container" }));
    expect(screen.queryByTestId("create-failure")).toBeNull();
    expect(screen.getByTestId("wizard-sandbox-row").textContent).not.toContain("couldn't start");
    expect(createSession).toHaveBeenCalledOnce();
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

  it("Launch without Sandbox turns the Sandbox off without sending when the host has no adapter for Structured view", async () => {
    vi.mocked(fetchProfileAgents).mockResolvedValueOnce([agent("claude", { acp_create_ready: false })]);
    createSession.mockResolvedValueOnce(
      failure("sandbox_image_pull_failed", "starting_container", "Couldn't pull the Sandbox image ghcr.io/x/y:1."),
    );
    sandboxed();
    await waitFor(() => expect(fetchProfileAgents).toHaveBeenCalled());
    await launch();
    await screen.findByTestId("create-failure");
    expect(payload(0).view).toBe("structured");
    fireEvent.click(screen.getByTestId("create-failure-launch_without_sandbox"));
    await act(async () => {});
    expect(createSession).toHaveBeenCalledOnce();
    expect(screen.queryByTestId("create-failure")).toBeNull();
    expect(screen.getByRole("switch", { name: "Run in a safe container" }).getAttribute("aria-checked")).toBe("false");
    expect(screen.getByTestId("wizard-structured-reason").textContent).toContain("ACP adapter isn't installed");
    await waitFor(() => expect(document.activeElement).toBe(screen.getByRole("radio", { name: "Terminal view" })));
  });

  it("a failed hook shows the message as sent and its last output, with no Sandbox action", async () => {
    let finish!: (r: unknown) => void;
    createSession.mockReturnValueOnce(new Promise((r) => (finish = r)));
    vi.mocked(fetchCreateProgress).mockResolvedValue({
      stage: "running_hooks",
      hook: null,
      output: ["npm ERR! 404"],
    });
    sandboxed();
    await launch();
    await waitFor(() => expect(fetchCreateProgress).toHaveBeenCalled(), { timeout: 3000 });
    await act(async () => {});
    await act(async () => finish(failure("hook_failed", "running_hooks", "An on_create hook exited with code 1.")));
    const shown = await screen.findByTestId("create-failure");
    expect(shown.textContent).toContain("An on_create hook exited with code 1.");
    expect(screen.getByTestId("create-failure-output").textContent).toContain("npm ERR! 404");
    expect(screen.queryByTestId("create-failure-launch_without_sandbox")).toBeNull();
    expect(screen.queryByTestId("create-failure-retry_runtime")).toBeNull();
  });

  it("a CityHall wizard offers only Try again after a failed hook, since the server won't skip setup", async () => {
    createSession.mockResolvedValueOnce(
      failure("hook_failed", "running_hooks", "An on_create hook exited with code 1."),
    );
    render(
      <SessionWizard
        onOpenSettingsTab={onOpenSettingsTab}
        servedProfile="default"
        onClose={vi.fn()}
        onCreated={vi.fn()}
        nameOnly
      />,
    );
    await launch();
    await screen.findByTestId("create-failure");
    expect(screen.getByTestId("create-failure-try_again")).toBeTruthy();
    expect(screen.queryByTestId("create-failure-create_without_setup")).toBeNull();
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

  it("Reopen keeps a Create without setup choice for Allow and launch", async () => {
    const toastAction = vi.fn();
    toastBus.handler = { push: vi.fn(), error: vi.fn(), info: vi.fn(), openLink: vi.fn(), action: toastAction };
    let finish!: (r: unknown) => void;
    createSession
      .mockResolvedValueOnce(failure("hook_failed", "running_hooks", "An on_create hook exited with code 1."))
      .mockReturnValueOnce(new Promise((r) => (finish = r)));
    const onReopenFailure = vi.fn();
    render(
      <SessionWizard
        servedProfile="default"
        onClose={vi.fn()}
        onCreated={vi.fn()}
        onOpenCreating={onOpenCreating}
        onCreatedInBackground={vi.fn()}
        onReopenFailure={onReopenFailure}
        prefill={{ path: "/tmp/proj", tool: "claude" }}
      />,
    );
    await launch();
    fireEvent.click(await screen.findByTestId("create-failure-create_without_setup"));
    await sessionOpens();
    await act(async () => finish(failure("agent_hooks_not_approved", "starting", "not approved")));
    await waitFor(() => expect(toastAction).toHaveBeenCalledOnce());
    toastBus.handler = null;
    toastAction.mock.calls[0]![2]();
    cleanup();
    const restore = onReopenFailure.mock.calls[0]![0];

    createSession.mockClear();
    createSession.mockResolvedValueOnce({ ok: true, session: { id: "s1" } });
    approveAgentHooks.mockResolvedValueOnce(null);
    render(<SessionWizard servedProfile="default" onClose={vi.fn()} onCreated={vi.fn()} restore={restore} />);
    fireEvent.click(await screen.findByTestId("create-failure-allow_hooks"));
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload().skip_on_create).toBe(true);
  });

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

  it("Reopen shows a hooks refusal that came after the form closed as the question", async () => {
    const { restore } = await backgroundFailure(failure("agent_hooks_not_approved", "starting", "not approved"));
    render(
      <SessionWizard
        onOpenSettingsTab={onOpenSettingsTab}
        servedProfile="default"
        onClose={vi.fn()}
        onCreated={vi.fn()}
        restore={restore}
      />,
    );
    expect(screen.getByRole("group", { name: "Allow agent hooks to launch" })).toBe(box());
    expect(screen.getByTestId("create-failure-allow_hooks")).toBeTruthy();
  });

  it("Reopen keeps the suggestion link of a create that failed in the background", async () => {
    const suggestion = { provider_id: "github", id: "issue-1" };
    const { restore } = await backgroundFailure(
      failure("validation_failed", null, "Title is too long."),
      "claude",
      undefined,
      { suggestion },
    );
    expect(restore.suggestion).toEqual(suggestion);
    createSession.mockClear();
    render(<SessionWizard servedProfile="default" onClose={vi.fn()} onCreated={vi.fn()} restore={restore} />);
    fireEvent.click(await screen.findByTestId("create-failure-try_again"));
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload()).toMatchObject({ suggestion });
  });

  it("Reopen keeps the issue text switch and sends it on retry", async () => {
    const { restore } = await backgroundFailure(
      failure("validation_failed", null, "Title is too long."),
      "claude",
      undefined,
      {
        source: {
          label: "GitHub",
          title: "Fix",
          url: "https://example.test/1",
          text: "issue body",
        },
      },
      () => fireEvent.click(screen.getByRole("switch", { name: "Add the issue text to the prompt" })),
    );
    createSession.mockClear();
    render(<SessionWizard servedProfile="default" onClose={vi.fn()} onCreated={vi.fn()} restore={restore} />);
    const toggle = await screen.findByRole("switch", { name: "Add the issue text to the prompt" });
    expect(toggle.getAttribute("aria-checked")).toBe("true");
    fireEvent.click(await screen.findByTestId("create-failure-try_again"));
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload()).toMatchObject({ issue_text: "issue body" });
  });

  it("Reopen keeps the suggestion link through a second background failure", async () => {
    const suggestion = { provider_id: "github", id: "issue-1" };
    const { restore } = await backgroundFailure(
      failure("validation_failed", null, "Title is too long."),
      "claude",
      undefined,
      {
        suggestion,
      },
    );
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
        servedProfile="default"
        onClose={vi.fn()}
        onCreated={vi.fn()}
        onOpenCreating={onOpenCreating}
        onCreatedInBackground={vi.fn()}
        onReopenFailure={onReopenFailure}
        restore={restore}
      />,
    );
    fireEvent.click(await screen.findByTestId("create-failure-try_again"));
    await sessionOpens();
    await act(async () => finish(failure("validation_failed", null, "Title is too long.")));
    await waitFor(() => expect(toastAction).toHaveBeenCalledOnce());
    toastBus.handler = null;
    toastAction.mock.calls[0]![2]();
    expect(onReopenFailure.mock.calls[0]![0].suggestion).toEqual(suggestion);
  });

  it("Reopen restores the form as sent, not an edit made while the create ran", async () => {
    const title = () => document.getElementById("wizard-title") as HTMLInputElement;
    const { restore } = await backgroundFailure(UNAVAILABLE, "claude", () => {
      fireEvent.change(title(), { target: { value: "edited while sending" } });
      expect(title().value).toBe("edited while sending");
    });
    expect(payload().title).toBeUndefined();
    expect(restore.data.title).toBe("");
  });

  // Try again sends the form as it stands, so it waits for the same loads as Launch.
  it.each(["a switched Profile's defaults", "a reopened custom Agent's metadata"])(
    "Try again waits for %s, then sends the resolved form",
    async (pending) => {
      const tryAgain = () => screen.getByTestId("create-failure-try_again") as HTMLButtonElement;
      const helper = agent("helper", { kind: "custom" });
      let release!: () => void;
      if (pending === "a switched Profile's defaults") {
        vi.mocked(fetchProfiles).mockResolvedValueOnce([
          { name: "default", is_default: true },
          { name: "work", is_default: false },
        ]);
        createSession.mockResolvedValueOnce(failure("create_failed", "preparing", "boom"));
        renderWizard();
        await launch();
        await screen.findByTestId("create-failure");
        let answer!: (v: never) => void;
        vi.mocked(fetchSettings).mockReturnValueOnce(new Promise((r) => (answer = r)));
        fireEvent.click(await screen.findByText("Profile"));
        fireEvent.click(screen.getByRole("radio", { name: /work/ }));
        await waitFor(() => expect(fetchSettings).toHaveBeenCalledWith("work"));
        release = () => answer({} as never);
      } else {
        vi.mocked(fetchProfileAgents).mockResolvedValueOnce([helper]);
        const { restore } = await backgroundFailure(failure("create_failed", "preparing", "boom"), "helper");
        expect(payload(0).view).toBe("structured");
        let answer!: (v: AgentInfo[]) => void;
        vi.mocked(fetchProfileAgents).mockReturnValueOnce(new Promise((r) => (answer = r)));
        render(
          <SessionWizard
            onOpenSettingsTab={onOpenSettingsTab}
            servedProfile="default"
            onClose={vi.fn()}
            onCreated={vi.fn()}
            restore={restore}
          />,
        );
        release = () => answer([helper]);
      }
      const sent = createSession.mock.calls.length;
      await waitFor(() => expect(tryAgain().disabled).toBe(true));
      fireEvent.click(tryAgain());
      await act(async () => {});
      expect(createSession).toHaveBeenCalledTimes(sent);

      await act(async () => release());
      await waitFor(() => expect(tryAgain().disabled).toBe(false));
      fireEvent.click(tryAgain());
      await waitFor(() => expect(createSession).toHaveBeenCalledTimes(sent + 1));
      expect(payload(sent)).toMatchObject(
        pending === "a switched Profile's defaults" ? { profile: "work" } : { tool: "helper", view: "structured" },
      );
    },
  );

  it.each([
    ["up", true, "Retry"],
    ["still down", false, "Launch without Sandbox"],
  ])(
    "Retry sends nothing when the form changed while it re-checked the runtime, which answered %s",
    async (_label, available, primary) => {
      createSession.mockResolvedValueOnce(UNAVAILABLE);
      sandboxed();
      await launch();
      let answer!: (v: DockerStatusResponse) => void;
      vi.mocked(fetchDockerStatus).mockReturnValueOnce(new Promise((r) => (answer = r)));
      fireEvent.click(await screen.findByTestId("create-failure-retry_runtime"));
      fireEvent.click(screen.getByRole("switch", { name: "Yolo mode" }));
      await act(async () => answer({ available, runtime: "docker", runtime_name: "Docker" }));
      await act(async () => {});
      expect(createSession).toHaveBeenCalledOnce();
      expect(box().querySelector("button")?.textContent).toBe(primary);
    },
  );

  // The wizard really unmounts on close, as in App, so only the background poll can see later output.
  describe("after the Session opens", () => {
    beforeEach(() => {
      vi.useFakeTimers({ shouldAdvanceTime: true });
    });
    afterEach(() => {
      vi.useRealTimers();
      toastBus.handler = null;
    });

    const toastAction = vi.fn();
    const launchAndBackground = async () => {
      toastAction.mockReset();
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
          onReopenFailure={onReopenFailure}
          prefill={{ path: "/tmp/proj", tool: "claude" }}
        />,
      );
      await launch();
      await sessionOpens();
      expect(screen.queryByTestId("session-wizard")).toBeNull();
      return {
        finish: (r: unknown) => act(async () => finish(r)),
        onReopenFailure,
        onCreatedInBackground,
      };
    };
    const polls = () => vi.mocked(fetchCreateProgress).mock.calls.length;

    it("Reopen shows the hook output printed after the wizard closed", async () => {
      vi.mocked(fetchCreateProgress).mockResolvedValue({
        stage: "running_hooks",
        hook: null,
        output: ["early"],
      });
      const { finish, onReopenFailure } = await launchAndBackground();
      const late = {
        stage: "running_hooks" as const,
        hook: null,
        output: ["early", "npm ERR! late"],
      };
      vi.mocked(fetchCreateProgress).mockResolvedValue(late);
      const before = polls();
      await vi.advanceTimersByTimeAsync(2_000);
      expect(polls()).toBeGreaterThan(before);
      await finish(failure("hook_failed", "running_hooks", "An on_create hook exited with code 1."));
      await waitFor(() => expect(toastAction).toHaveBeenCalledOnce());
      toastAction.mock.calls[0]![2]();
      const restore = onReopenFailure.mock.calls[0]![0];
      expect(restore.progress).toEqual(late);

      render(
        <SessionWizard
          onOpenSettingsTab={onOpenSettingsTab}
          servedProfile="default"
          onClose={vi.fn()}
          onCreated={vi.fn()}
          restore={restore}
        />,
      );
      expect(screen.getByTestId("create-failure-output").textContent).toContain("npm ERR! late");
    });

    it("waits for each poll's answer before sending the next, and keeps the latest snapshot", async () => {
      const { finish, onReopenFailure } = await launchAndBackground();
      const answers: ((p: unknown) => void)[] = [];
      vi.mocked(fetchCreateProgress).mockImplementation(() => new Promise((r) => answers.push(r)));
      await vi.advanceTimersByTimeAsync(5_000);
      // A stalled answer holds the poll: nothing piles up behind it.
      const stalled = answers.length;
      expect(stalled).toBeGreaterThanOrEqual(1);
      await vi.advanceTimersByTimeAsync(5_000);
      expect(answers.length).toBe(stalled);
      const snapshot = (line: string) => ({ stage: "running_hooks", hook: null, output: [line] });
      await act(async () => answers.at(-1)!(snapshot("older")));
      await vi.advanceTimersByTimeAsync(1_000);
      expect(answers.length).toBe(stalled + 1);
      await act(async () => answers.at(-1)!(snapshot("newer")));
      await finish(failure("hook_failed", "running_hooks", "An on_create hook exited with code 1."));
      await waitFor(() => expect(toastAction).toHaveBeenCalledOnce());
      toastAction.mock.calls[0]![2]();
      expect(onReopenFailure.mock.calls[0]![0].progress.output).toEqual(["newer"]);
    });

    it.each([
      ["succeeds", { ok: true, session: { id: "s1" } }],
      ["fails", failure("create_failed", "preparing", "boom")],
    ])("stops polling once the create %s", async (outcome, result) => {
      const { finish, onCreatedInBackground } = await launchAndBackground();
      const before = polls();
      await vi.advanceTimersByTimeAsync(2_000);
      expect(polls()).toBeGreaterThan(before);
      await finish(result);
      if (outcome === "succeeds") await waitFor(() => expect(onCreatedInBackground).toHaveBeenCalled());
      else await waitFor(() => expect(toastAction).toHaveBeenCalledOnce());
      const settled = polls();
      await vi.advanceTimersByTimeAsync(10_000);
      expect(polls()).toBe(settled);
    });

    it("polls through a missed read, and hands the create to the Session's view after a run of misses", async () => {
      await launchAndBackground();
      const snapshot = (line: string) => ({ stage: "running_hooks" as const, hook: null, output: [line] });
      const entry = () => creatingSession(onOpenCreating.mock.calls.at(-1)![0]);
      vi.mocked(fetchCreateProgress).mockResolvedValueOnce(null).mockResolvedValue(snapshot("after a blip"));
      await vi.advanceTimersByTimeAsync(3_000);
      expect(entry()?.progress?.output).toEqual(["after a blip"]);

      vi.mocked(fetchCreateProgress).mockResolvedValue(null);
      await vi.advanceTimersByTimeAsync(10_000);
      expect(entry()).toBeUndefined();
      const handedOff = polls();
      await vi.advanceTimersByTimeAsync(10_000);
      expect(polls()).toBe(handedOff);
    });

    it("never polls when closed without a create", async () => {
      const view = render(
        <SessionWizard
          onOpenSettingsTab={onOpenSettingsTab}
          servedProfile="default"
          onClose={() => view.unmount()}
          onCreated={vi.fn()}
          prefill={{ path: "/tmp/proj", tool: "claude" }}
        />,
      );
      fireEvent.click(screen.getByRole("button", { name: "Close" }));
      expect(screen.queryByTestId("session-wizard")).toBeNull();
      await vi.advanceTimersByTimeAsync(10_000);
      expect(fetchCreateProgress).not.toHaveBeenCalled();
    });
  });

  it("a restored failure still says why its actions wait while the agent list fails", async () => {
    vi.mocked(fetchProfileAgents).mockResolvedValue(null);
    const restore = {
      data: { ...initialData, path: "/tmp/proj", tool: "claude" },
      failure: failure("create_failed", "preparing", "boom").failure,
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
    expect(box().textContent).toContain("boom");
    expect(await screen.findByText(/Couldn't load the agent list/)).toBeTruthy();
  });

  it("a runtime check that answers late can't overwrite Retry's newer one", async () => {
    let mount!: (v: DockerStatusResponse) => void;
    vi.mocked(fetchDockerStatus)
      .mockReturnValueOnce(new Promise((r) => (mount = r)))
      .mockResolvedValueOnce({ available: true, runtime: "docker", runtime_name: "Docker" });
    vi.mocked(fetchVolumeIgnoresPreview).mockResolvedValue(null);
    createSession.mockResolvedValueOnce(UNAVAILABLE);
    const restore = {
      data: { ...initialData, path: "/tmp/proj", tool: "claude", sandboxEnabled: true },
      failure: UNAVAILABLE.failure,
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
    fireEvent.click(await screen.findByTestId("create-failure-retry_runtime"));
    await waitFor(() => expect(createSession).toHaveBeenCalledOnce());
    await act(async () => mount({ available: false, runtime: "docker", runtime_name: "Docker" }));
    expect(screen.getByTestId("wizard-sandbox-row").textContent).not.toContain("is not running");
  });

  it("a Retry that finds the runtime back up offers Retry again even when the form changed", async () => {
    createSession.mockResolvedValueOnce(UNAVAILABLE);
    sandboxed();
    await launch();
    vi.mocked(fetchDockerStatus).mockResolvedValueOnce({
      available: false,
      runtime: "docker",
      runtime_name: "Docker",
    });
    fireEvent.click(await screen.findByTestId("create-failure-retry_runtime"));
    await waitFor(() => expect(box().querySelector("button")?.textContent).toBe("Launch without Sandbox"));
    let answer!: (v: DockerStatusResponse) => void;
    vi.mocked(fetchDockerStatus).mockReturnValueOnce(new Promise((r) => (answer = r)));
    fireEvent.click(screen.getByTestId("create-failure-retry_runtime"));
    fireEvent.click(screen.getByRole("switch", { name: "Yolo mode" }));
    await act(async () => answer({ available: true, runtime: "docker", runtime_name: "Docker" }));
    await act(async () => {});
    expect(createSession).toHaveBeenCalledOnce();
    expect(box().querySelector("button")?.textContent).toBe("Retry");
  });
});

describe("SessionWizard View row", () => {
  const radio = (name: string) => screen.getByRole("radio", { name }) as HTMLButtonElement;
  const selected = () => (radio("Structured view").getAttribute("aria-checked") === "true" ? "structured" : "terminal");
  const pickAgent = (name: string) => {
    fireEvent.click(screen.getByTestId("wizard-agent-row"));
    fireEvent.click(screen.getByRole("button", { name: new RegExp(`^${name}`) }));
    fireEvent.click(screen.getByRole("button", { name: "Done" }));
  };
  const AGENTS = [agent("claude"), agent("aider", { acp_capable: false })];

  it.each([
    ["Structured view", "structured"],
    ["Terminal view", "terminal"],
  ])("gives %s back after an agent that can't run Structured view", async (choice, expected) => {
    vi.mocked(fetchProfileAgents).mockResolvedValue(AGENTS);
    renderWizard();
    await waitFor(() => expect(radio("Structured view").disabled).toBe(false));
    fireEvent.click(radio(choice));
    pickAgent("aider");
    await waitFor(() => expect(radio("Structured view").disabled).toBe(true));
    expect(selected()).toBe("terminal");
    pickAgent("claude");
    await waitFor(() => expect(radio("Structured view").disabled).toBe(false));
    expect(selected()).toBe(expected);
  });

  it.each([
    ["clicking Terminal view", () => fireEvent.click(radio("Terminal view"))],
    ["an arrow key", () => fireEvent.keyDown(radio("Terminal view"), { key: "ArrowLeft" })],
  ])("re-picking the forced Terminal view by %s keeps Structured view for later", async (_label, repick) => {
    vi.mocked(fetchProfileAgents).mockResolvedValue(AGENTS);
    renderWizard();
    await waitFor(() => expect(selected()).toBe("structured"));
    pickAgent("aider");
    await waitFor(() => expect(radio("Structured view").disabled).toBe(true));
    repick();
    pickAgent("claude");
    await waitFor(() => expect(radio("Structured view").disabled).toBe(false));
    expect(selected()).toBe("structured");
  });

  it("the bundled agent runs Structured even after Terminal view was chosen, and launches Structured", async () => {
    vi.mocked(fetchProfileAgents).mockResolvedValue([...AGENTS, agent("aoe-agent", { structured_only: true })]);
    renderWizard();
    await waitFor(() => expect(selected()).toBe("structured"));
    fireEvent.click(radio("Terminal view"));
    expect(selected()).toBe("terminal");
    pickAgent("aoe-agent");
    await waitFor(() => expect(radio("Terminal view").disabled).toBe(true));
    expect(selected()).toBe("structured");
    expect(screen.getByTestId("wizard-view-row").textContent).toContain("Structured view only");
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledOnce());
    expect(payload().tool).toBe("aoe-agent");
    expect(payload().view).toBe("structured");
  });

  it("arrow keys move the selection and skip a disabled option", async () => {
    vi.mocked(fetchProfileAgents).mockResolvedValue(AGENTS);
    renderWizard();
    await waitFor(() => expect(selected()).toBe("structured"));
    expect(radio("Structured view").tabIndex).toBe(0);
    expect(radio("Terminal view").tabIndex).toBe(-1);
    radio("Structured view").focus();
    fireEvent.keyDown(radio("Structured view"), { key: "ArrowRight" });
    expect(selected()).toBe("terminal");
    expect(document.activeElement).toBe(radio("Terminal view"));
    fireEvent.keyDown(radio("Terminal view"), { key: "ArrowLeft" });
    expect(selected()).toBe("structured");

    pickAgent("aider");
    await waitFor(() => expect(radio("Structured view").disabled).toBe(true));
    fireEvent.keyDown(radio("Terminal view"), { key: "ArrowLeft" });
    expect(selected()).toBe("terminal");
  });
});

describe("SessionWizard initial prompt", () => {
  it("seeds the field from the prefill and sends edits as initial_prompt", async () => {
    renderWizard({ path: "/tmp/proj", tool: "claude", initialPrompt: "draft" });
    const field = screen.getByLabelText("First message") as HTMLTextAreaElement;
    expect(field.value).toBe("draft");
    fireEvent.change(field, { target: { value: "edited" } });
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload()).toMatchObject({ initial_prompt: "edited" });
  });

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

  it("asks for a project for an unresolved suggestion instead of restoring the last project", async () => {
    localStorage.setItem("aoe-new-session-last-project", "/other/last");
    const prepared = {
      title: "Fix it",
      initial_prompt: "do it",
      project: null,
    } as unknown as SuggestionPrepared;
    renderWizard(toWizardPrefill(prepared, { label: "GitHub", title: "Fix it", url: "" }));
    expect(screen.getByRole("button", { name: "Project: Choose a project" })).toBe(
      screen.getByTestId("wizard-project-row"),
    );
    expect((screen.getByLabelText("First message") as HTMLTextAreaElement).value).toBe("do it");
  });

  it.each([
    ["keeps a failed create's prompt in Terminal view when its form sent it there", "fix it", true, "fix it"],
    ["keeps a plain Structured form's First message out of Terminal view", "fix it", false, null],
    ["shows no prompt for a failed plain Terminal view create", "", false, null],
  ])("a reopened form %s", async (_label, prompt, promptShown, shown) => {
    const failure = {
      code: "create_failed",
      stage: "preparing",
      message: "boom",
      reference: null,
    } as const;
    const data = {
      ...initialData,
      path: "/tmp/proj",
      tool: "claude",
      initialPrompt: prompt,
      useStructuredView: false,
    };
    render(
      <SessionWizard
        servedProfile="default"
        onClose={vi.fn()}
        onCreated={vi.fn()}
        restore={{ data, failure, promptShown }}
      />,
    );
    await waitFor(() => expect(fetchProfileAgents).toHaveBeenCalled());
    await act(async () => {});
    expect((screen.queryByLabelText("First message") as HTMLTextAreaElement | null)?.value ?? null).toBe(shown);
  });
});

describe("SessionWizard First message", () => {
  const field = () => screen.queryByLabelText("First message") as HTMLTextAreaElement | null;
  const type = (text: string) => fireEvent.change(field()!, { target: { value: text } });
  const view = (name: string) => fireEvent.click(screen.getByRole("radio", { name }));
  const pickAgent = (name: string) => {
    fireEvent.click(screen.getByTestId("wizard-agent-row"));
    fireEvent.click(screen.getByRole("button", { name: new RegExp(`^${name}`) }));
    fireEvent.click(screen.getByRole("button", { name: "Done" }));
  };

  it.each<[string, () => void, boolean, string | undefined]>([
    ["sends nothing when left empty", () => {}, true, undefined],
    ["sends what was typed in Structured view", () => type("fix the test"), true, "fix the test"],
    [
      "hides in Terminal view and sends nothing",
      () => {
        type("fix the test");
        view("Terminal view");
      },
      false,
      undefined,
    ],
    [
      "hides for an agent without Structured view and sends nothing",
      () => {
        type("fix the test");
        pickAgent("aider");
      },
      false,
      undefined,
    ],
    [
      "keeps typed text through a trip to Terminal view",
      () => {
        type("fix the test");
        view("Terminal view");
        view("Structured view");
      },
      true,
      "fix the test",
    ],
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
});

describe("SessionWizard suggestion link", () => {
  it("keeps the prefill it opened with when a later one arrives", async () => {
    const props = { servedProfile: "default", onClose: vi.fn(), onCreated: vi.fn() };
    const { rerender } = render(<SessionWizard {...props} prefill={{ path: "/tmp/proj", tool: "claude" }} />);
    rerender(
      <SessionWizard
        {...props}
        prefill={{
          path: "/tmp/other",
          tool: "claude",
          suggestion: { provider_id: "github", id: "issue-1" },
        }}
      />,
    );
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload().suggestion).toBeUndefined();
  });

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
  it("says why the Start that led here failed", async () => {
    renderWizard({
      path: "/tmp/proj",
      tool: "claude",
      source: {
        label: "GitHub",
        title: "Fix",
        url: "",
        failure: { reason: "branch exists", hint: "Pick another branch name." },
      },
    });
    expect((await screen.findByTestId("wizard-source-failure")).textContent).toBe(
      "Couldn't start: branch exists. Pick another branch name.",
    );
  });

  it("opens in the view the preset names", async () => {
    const prepared = {
      title: "t",
      initial_prompt: "p",
      project: null,
      view: "terminal",
    } as unknown as SuggestionPrepared;
    expect(toWizardPrefill(prepared, { label: "G", title: "t", url: "" }).useStructuredView).toBe(false);
    expect(
      toWizardPrefill({ ...prepared, view: "structured" }, { label: "G", title: "t", url: "" }).useStructuredView,
    ).toBe(true);
  });

  it("prefills an agent only when a saved preset chose it", async () => {
    const prepared = {
      title: "t",
      initial_prompt: "p",
      project: null,
      tool: "claude",
      customized: false,
    } as SuggestionPrepared;
    const source = { label: "G", title: "t", url: "" };
    // The prepared tool is only the profile fallback here, so a project picked later may replace it.
    expect(toWizardPrefill(prepared, source).tool).toBeUndefined();
    expect(toWizardPrefill({ ...prepared, customized: true }, source).tool).toBe("claude");
  });

  it("keeps the preset's worktree over the profile default", async () => {
    const prepared = {
      title: "t",
      initial_prompt: "p",
      project: null,
      worktree: true,
    } as unknown as SuggestionPrepared;
    expect(toWizardPrefill(prepared, { label: "G", title: "t", url: "" }).useWorktree).toBe(true);
    vi.mocked(fetchSettings).mockResolvedValue({ worktree: { enabled: false } } as never);
    renderWizard({ path: "/tmp/proj", tool: "claude", useWorktree: true });
    await waitFor(() => expect(fetchSettings).toHaveBeenCalled());
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalled());
    expect(payload()).toMatchObject({ worktree_enabled: true });
  });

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

  it("drops the preset's worktree when the profile changes", async () => {
    vi.mocked(fetchProfiles).mockResolvedValue([
      { name: "default", is_default: true },
      { name: "work", is_default: false },
    ] as never);
    vi.mocked(fetchSettings).mockResolvedValue({ worktree: { enabled: false } } as never);
    renderWizard({ path: "/tmp/proj", tool: "claude", useWorktree: true });
    await waitFor(() => expect(fetchSettings).toHaveBeenCalled());
    fireEvent.click(await screen.findByText("Profile"));
    fireEvent.click(await screen.findByRole("radio", { name: /work/ }));
    await waitFor(() => expect(fetchSettings).toHaveBeenCalledWith("work"));
    await waitFor(() =>
      expect(screen.getByRole("switch", { name: "Create a worktree" }).getAttribute("aria-checked")).toBe("false"),
    );
  });

  const source = { label: "GitHub", title: "Fix lifecycle", url: "https://example.test/issues/1" };

  it("shows the From strip and seeds the title", async () => {
    renderWizard({ path: "/tmp/proj", tool: "claude", title: "Review RFC 4562", source });
    const strip = screen.getByTestId("wizard-source");
    expect(strip.textContent).toContain("GitHub");
    expect(strip.textContent).toContain("Fix lifecycle");
    expect(strip.textContent).toContain("issue text not included");
    expect(strip.querySelector("a")?.getAttribute("href")).toBe(source.url);
    expect((screen.getByLabelText("Title") as HTMLInputElement).value).toBe("Review RFC 4562");
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(payload()).toMatchObject({ title: "Review RFC 4562" });
  });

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

  it("offers Edit preset only for a suggestion prefill", () => {
    const onEditPreset = vi.fn();
    const template = { providerId: "gh", criterion: "review-requested" };
    const mount = (prefill: WizardPrefill) =>
      render(
        <SessionWizard
          servedProfile="default"
          onClose={vi.fn()}
          onCreated={vi.fn()}
          prefill={prefill}
          onEditPreset={onEditPreset}
        />,
      );
    mount({ path: "/tmp/proj", tool: "claude", initialPrompt: "/aoe-review", source, template });
    expect(screen.getByTestId("wizard-template").textContent).toContain("review-requested");
    fireEvent.click(screen.getByRole("button", { name: "Edit preset" }));
    expect(onEditPreset).toHaveBeenCalledWith(template);
    cleanup();
    mount({ path: "/tmp/proj", tool: "claude", initialPrompt: "draft", source });
    expect(screen.queryByTestId("wizard-template")).toBeNull();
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
  const unfolded = () => toggle().getAttribute("aria-expanded") === "true";
  beforeEach(() => keepFolded());

  it("opens folded every time, even after the user unfolded it", async () => {
    renderWizard();
    expect(unfolded()).toBe(false);
    expect(screen.queryByRole("switch", { name: "Yolo mode" })).toBeNull();
    expect(screen.queryByLabelText("Title")).toBeNull();
    fireEvent.click(toggle());
    await screen.findByRole("switch", { name: "Yolo mode" });
    cleanup();

    renderWizard();
    expect(unfolded()).toBe(false);
    expect(screen.queryByRole("switch", { name: "Yolo mode" })).toBeNull();
  });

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

  it("folded, the bundled agent chosen after Terminal view reads and launches as Structured", async () => {
    vi.mocked(fetchProfileAgents).mockResolvedValue([agent("claude"), agent("aoe-agent", { structured_only: true })]);
    renderWizard();
    fireEvent.click(toggle());
    fireEvent.click(await screen.findByRole("radio", { name: "Terminal view" }));
    fireEvent.click(toggle());
    expect(toggle().textContent).toContain("terminal view");
    expect(screen.queryByLabelText("First message")).toBeNull();
    fireEvent.click(screen.getByTestId("wizard-agent-row"));
    fireEvent.click(screen.getByRole("button", { name: /^aoe-agent/ }));
    fireEvent.click(screen.getByRole("button", { name: "Done" }));
    await waitFor(() => expect(screen.queryByLabelText("First message")).not.toBeNull());
    expect(toggle().textContent).not.toContain("terminal view");
    fireEvent.change(screen.getByLabelText("First message"), { target: { value: "hello" } });
    await launch();
    await waitFor(() => expect(createSession).toHaveBeenCalledOnce());
    expect(payload()).toMatchObject({ tool: "aoe-agent", view: "structured", initial_prompt: "hello" });
  });

  it("names a picked Profile, and edits to its defaults, on its row and not in the folded summary", async () => {
    vi.mocked(fetchProfiles).mockResolvedValueOnce([
      { name: "default", is_default: true },
      { name: "work", is_default: false },
    ]);
    renderWizard({ path: "/tmp/proj", tool: "claude", profile: "work" });
    await screen.findByRole("button", { name: "Profile: work" });
    expect(unfolded()).toBe(false);
    expect(toggle().textContent).not.toContain("profile");
    fireEvent.click(toggle());
    fireEvent.click(screen.getByRole("switch", { name: "Yolo mode" }));
    expect(screen.getByRole("button", { name: "Profile: work (custom)" })).toBeTruthy();
  });

  it.each([
    [1, "work", ["Project: proj", "Agent: claude"]],
    [2, "work", ["Project: proj", "Profile: Server default (work)", "Agent: claude"]],
    [2, "", ["Project: proj", "Profile: Server default", "Agent: claude"]],
  ])("with %i Profile(s) and served Profile %j, the folded form lists %j", async (count, served, rows) => {
    vi.mocked(fetchProfiles).mockResolvedValueOnce(
      [
        { name: "default", is_default: true },
        { name: "work", is_default: false },
      ].slice(0, count),
    );
    renderWizard({ path: "/tmp/proj", tool: "claude" }, served);
    await waitFor(() => expect(fetchProfiles).toHaveBeenCalled());
    await act(async () => {});
    expect(unfolded()).toBe(false);
    expect(screen.getAllByRole("button", { name: /^(Project|Profile|Agent):/ })).toEqual(
      rows.map((name) => screen.getByRole("button", { name })),
    );
  });

  it.each<[string, WizardPrefill, boolean]>([
    ["a plain project", { path: "/tmp/proj", tool: "claude" }, false],
    ["a title", { path: "/tmp/proj", tool: "claude", title: "Fix it" }, false],
    ["Yolo mode", { path: "/tmp/proj", tool: "claude", yoloMode: true }, true],
    ["a preset's sandbox", { path: "/tmp/proj", tool: "claude", useSandbox: true }, true],
    ["a preset's worktree", { path: "/tmp/proj", tool: "claude", useWorktree: true }, true],
    ["a group", { path: "/tmp/proj", tool: "claude", group: "work" }, true],
    ["Terminal view", { path: "/tmp/proj", tool: "claude", useStructuredView: false }, true],
  ])("unfolds for a prefill with %s: %s", (_label, prefill, expected) => {
    renderWizard(prefill);
    expect(unfolded()).toBe(expected);
  });

  it("unfolds when a create failure blames the sandbox", async () => {
    vi.mocked(fetchDockerStatus).mockResolvedValueOnce({
      available: true,
      runtime: "docker",
      runtime_name: "Docker",
    });
    createSession.mockResolvedValueOnce({
      ok: false,
      error: "Docker isn't running",
      failure: {
        code: "sandbox_unavailable",
        stage: "starting_container",
        message: "Docker isn't running",
      },
    });
    renderWizard();
    expect(unfolded()).toBe(false);
    await launch();
    await screen.findByTestId("create-failure");
    expect(unfolded()).toBe(true);
    expect(screen.getByTestId("wizard-sandbox-row")).toBeTruthy();
  });
});
