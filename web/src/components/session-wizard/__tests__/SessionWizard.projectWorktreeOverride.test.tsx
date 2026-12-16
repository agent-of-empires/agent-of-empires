// @vitest-environment jsdom
//
// Paths the wizard opens on without a ProjectStep selection: the sidebar's "+" quick-create
// (`prefill.worktreeEnabled`) and the remembered last-used project.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, screen, waitFor } from "@testing-library/react";

import { fetchProfileAgents } from "../../../lib/api";
import { SessionWizard, type WizardPrefill } from "../SessionWizard";
import { renderUnfolded as render } from "./renderUnfolded";
import { agent } from "./fixtures";

async function clickLaunch(getByText: (m: RegExp) => HTMLElement) {
  const button = getByText(/Launch session/).closest("button") as HTMLButtonElement;
  await waitFor(() => expect(button.disabled).toBe(false));
  fireEvent.click(button);
}

const createSession = vi.fn();
const fetchSettings = vi.fn();
const fetchProjects = vi.fn();
const fetchDockerStatus = vi.fn();
const fetchProfiles = vi.fn();
const fetchRecentProjects = vi.fn();

vi.mock("../../../lib/api", () => ({
  fetchCreateProgress: vi.fn().mockResolvedValue(null),
  fetchCreateBootId: vi.fn().mockResolvedValue("boot-1"),
  fetchSettings: (...args: unknown[]) => fetchSettings(...args),
  fetchProfileAgents: vi.fn().mockResolvedValue([]),
  fetchIsGitRepo: vi.fn().mockResolvedValue(true),
  fetchGroups: vi.fn().mockResolvedValue([]),
  fetchProfiles: (...args: unknown[]) => fetchProfiles(...args),
  fetchVolumeIgnoresPreview: vi.fn().mockResolvedValue({ acknowledged: true, globs: [] }),
  fetchAgentExtensionOffer: vi.fn().mockResolvedValue({ ok: true, offer: null }),
  decideAgentExtension: vi.fn().mockResolvedValue({ ok: true }),
  markVolumeIgnoresGlobsAcknowledged: vi.fn().mockResolvedValue(undefined),
  fetchSessions: vi.fn().mockResolvedValue({ sessions: [] }),
  getHomePath: vi.fn().mockResolvedValue(null),
  browseFilesystem: vi.fn().mockResolvedValue({ entries: [], has_more: false, ok: false }),
  listImportableSessions: vi.fn().mockResolvedValue({ ok: true, sessions: [], truncated: false }),
  fetchProjects: (...args: unknown[]) => fetchProjects(...args),
  createSession: (...args: unknown[]) => createSession(...args),
  fetchDockerStatus: (...args: unknown[]) => fetchDockerStatus(...args),
  fetchSandboxImageStatus: vi.fn().mockResolvedValue(null),
  fetchRecentProjects: (...args: unknown[]) => fetchRecentProjects(...args),
}));

function renderWizard(prefill?: WizardPrefill) {
  return render(
    <SessionWizard
      onOpenSettingsTab={vi.fn()}
      servedProfile="default"
      onClose={() => {}}
      onCreated={() => {}}
      prefill={prefill}
    />,
  );
}

afterEach(() => {
  cleanup();
  localStorage.clear();
});

describe("SessionWizard prefill.worktreeEnabled (project override on quick-create)", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
    createSession.mockResolvedValue({ ok: true, session: { id: "s1" } });
    fetchProjects.mockResolvedValue([]);
    fetchDockerStatus.mockResolvedValue({
      available: false,
      runtime: "docker",
      runtime_name: "Docker",
    });
    fetchProfiles.mockResolvedValue([]);
    fetchRecentProjects.mockResolvedValue({ projects: [] });
  });

  it("applies the project's override even against a conflicting global default", async () => {
    // Conflicting values, so ignoring the override cannot pass by coincidence.
    let resolveSettings!: (settings: unknown) => void;
    fetchSettings.mockReturnValue(new Promise((resolve) => (resolveSettings = resolve)));
    const { getByText } = renderWizard({ path: "/repo/alpha", worktreeEnabled: false });

    await waitFor(() => expect(fetchSettings).toHaveBeenCalled());
    await act(async () => resolveSettings({ worktree: { enabled: true } }));
    await clickLaunch(getByText);

    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(createSession.mock.calls[0][0]).toMatchObject({
      path: "/repo/alpha",
      worktree_enabled: false,
    });
  });
});

describe("project agent on the remembered last-used path", () => {
  const project = (overrides?: Record<string, unknown>) => [
    {
      name: "alpha",
      path: "/repo/alpha",
      scope: "global",
      pinned: false,
      ...(overrides && { overrides }),
    },
  ];

  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
    localStorage.setItem("aoe-new-session-last-project", "/repo/alpha");
    createSession.mockResolvedValue({ ok: true, session: { id: "s1" } });
    fetchDockerStatus.mockResolvedValue({
      available: false,
      runtime: "docker",
      runtime_name: "Docker",
    });
    fetchProfiles.mockResolvedValue([]);
    fetchRecentProjects.mockResolvedValue({ projects: [] });
  });

  it("starts on the project's agent over the profile's default", async () => {
    vi.mocked(fetchProfileAgents).mockResolvedValue([agent("claude"), agent("codex")]);
    fetchSettings.mockResolvedValue({ session: { default_tool: "claude" } });
    fetchProjects.mockResolvedValue(project({ default_tool: "codex" }));
    const { getByText } = renderWizard();
    await waitFor(() => expect(fetchProjects).toHaveBeenCalled());
    await clickLaunch(getByText);

    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(createSession.mock.calls[0][0]).toMatchObject({ path: "/repo/alpha", tool: "codex" });
  });
});

describe("project sandbox override on the remembered last-used path", () => {
  const alpha = [
    {
      name: "alpha",
      path: "/repo/alpha",
      scope: "global",
      pinned: false,
      overrides: { sandbox_enabled: true },
    },
  ];

  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
    localStorage.setItem("aoe-new-session-last-project", "/repo/alpha");
    createSession.mockResolvedValue({ ok: true, session: { id: "s1" } });
    fetchSettings.mockResolvedValue({ sandbox: { enabled_by_default: false } });
    fetchProjects.mockResolvedValue(alpha);
    fetchProfiles.mockResolvedValue([]);
    fetchRecentProjects.mockResolvedValue({ projects: [] });
  });

  it("starts the session sandboxed when Docker is available", async () => {
    fetchDockerStatus.mockResolvedValue({ available: true });
    const { getByText } = renderWizard();
    await waitFor(() => expect(fetchProjects).toHaveBeenCalled());
    await clickLaunch(getByText);

    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(createSession.mock.calls[0][0]).toMatchObject({ path: "/repo/alpha", sandbox: true });
  });

  describe("when the project registry cannot be loaded", () => {
    const recent = (...paths: string[]) => ({
      projects: paths.map((path) => ({
        path,
        display_name: path.split("/").pop(),
        last_used_at: null,
        tool: "claude",
      })),
    });
    const UNRESOLVED = /Could not load this project's settings/;

    beforeEach(() => {
      fetchDockerStatus.mockResolvedValue({ available: true });
    });

    it("holds Launch after a failed initial lookup until the project is selected again", async () => {
      fetchProjects.mockResolvedValueOnce(null).mockResolvedValue(alpha);
      fetchRecentProjects.mockResolvedValue(recent("/repo/alpha"));
      const { getByText, findByText } = renderWizard();
      await findByText(UNRESOLVED);
      expect((getByText(/Launch session/).closest("button") as HTMLButtonElement).disabled).toBe(true);
      expect(createSession).not.toHaveBeenCalled();

      fireEvent.click(await screen.findByTestId("wizard-project-row"));
      fireEvent.click((await findByText("/repo/alpha")).closest("button")!);
      await clickLaunch(getByText);

      await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
      expect(createSession.mock.calls[0][0]).toMatchObject({ path: "/repo/alpha", sandbox: true });
    });

    it("does not carry the previous project's override to another project whose lookup failed", async () => {
      fetchProjects.mockResolvedValueOnce(alpha).mockResolvedValue(null);
      fetchRecentProjects.mockResolvedValue(recent("/repo/beta"));
      const { getByText, findByText } = renderWizard();
      await waitFor(() => expect(fetchProjects).toHaveBeenCalledTimes(1));
      const launchButton = () => getByText(/Launch session/).closest("button") as HTMLButtonElement;
      await waitFor(() => expect(launchButton().disabled).toBe(false));

      fireEvent.click(await screen.findByTestId("wizard-project-row"));
      fireEvent.click((await findByText("/repo/beta")).closest("button")!);

      await findByText(UNRESOLVED);
      expect(launchButton().disabled).toBe(true);
      expect(createSession).not.toHaveBeenCalled();
    });
  });

  it("re-reads the project's overrides for the profile picked in the wizard", async () => {
    fetchDockerStatus.mockResolvedValue({ available: true });
    fetchProfiles.mockResolvedValue([
      { name: "a", is_default: true },
      { name: "b", is_default: false },
    ]);
    // The same project is registered per profile: off for the served profile "a", on for "b".
    fetchProjects.mockImplementation(({ profile }: { profile: string }) =>
      Promise.resolve([
        {
          name: "alpha",
          path: "/repo/alpha",
          scope: "profile",
          pinned: false,
          overrides: { sandbox_enabled: profile === "b" },
        },
      ]),
    );
    const { getByText, getByRole, findByText } = renderWizard();
    await waitFor(() => expect(fetchProjects).toHaveBeenCalledWith({ profile: "default" }));

    fireEvent.click(await findByText("Profile"));
    fireEvent.click(getByRole("radio", { name: /b/ }));
    await waitFor(() => expect(fetchProjects).toHaveBeenCalledWith({ profile: "b" }));
    await waitFor(() => expect(fetchSettings).toHaveBeenCalledWith("b"));
    await clickLaunch(getByText);

    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(createSession.mock.calls[0][0]).toMatchObject({
      path: "/repo/alpha",
      profile: "b",
      sandbox: true,
    });
  });

  describe("switching profile in the wizard", () => {
    const registry = (sandbox: boolean) => [
      {
        name: "alpha",
        path: "/repo/alpha",
        scope: "profile",
        pinned: false,
        overrides: { sandbox_enabled: sandbox },
      },
    ];
    const deferred = () => {
      let resolve!: (value: unknown) => void;
      const promise = new Promise((r) => (resolve = r));
      return { promise, resolve };
    };
    const pickProfile = async (findByText: (m: string) => Promise<HTMLElement>, name: RegExp) => {
      fireEvent.click(await findByText("Profile"));
      fireEvent.click(screen.getByRole("radio", { name }));
    };

    beforeEach(() => {
      fetchDockerStatus.mockResolvedValue({ available: true });
      fetchProfiles.mockResolvedValue([
        { name: "a", is_default: true },
        { name: "b", is_default: false },
        { name: "c", is_default: false },
      ]);
    });

    it("holds Launch until the picked profile's overrides have landed", async () => {
      const b = deferred();
      fetchProjects.mockImplementation(({ profile }: { profile: string }) =>
        profile === "b" ? b.promise : Promise.resolve(registry(false)),
      );
      const { getByText, findByText } = renderWizard();
      await waitFor(() => expect(fetchProjects).toHaveBeenCalledWith({ profile: "default" }));
      const launchButton = () => getByText(/Launch session/).closest("button") as HTMLButtonElement;
      await waitFor(() => expect(launchButton().disabled).toBe(false));

      await pickProfile(findByText, /^b/);
      await waitFor(() => expect(launchButton().disabled).toBe(true));

      await act(async () => b.resolve(registry(true)));
      await clickLaunch(getByText);
      await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
      expect(createSession.mock.calls[0][0]).toMatchObject({ profile: "b", sandbox: true });
    });

    it.each([
      ["Run in a safe container", "sandbox"],
      ["Create a worktree", "worktree_enabled"],
    ])("keeps a manual %s choice made while the profile's defaults are pending", async (label, field) => {
      const b = deferred();
      fetchProjects.mockImplementation(({ profile }: { profile: string }) =>
        profile === "b" ? b.promise : Promise.resolve([]),
      );
      fetchSettings.mockImplementation((profile: string) =>
        Promise.resolve({
          worktree: { enabled: profile === "b" },
          sandbox: { enabled_by_default: profile === "b" },
        }),
      );
      const { getByText, findByText } = renderWizard();
      await waitFor(() => expect(getByText(/Launch session/).closest("button")!.disabled).toBe(false));
      await pickProfile(findByText, /^b/);
      await waitFor(() => expect(fetchProjects).toHaveBeenCalledWith({ profile: "b" }));
      // Returning to the old value is still a deliberate edit, not permission to seed it later.
      fireEvent.click(screen.getByRole("switch", { name: label }));
      fireEvent.click(screen.getByRole("switch", { name: label }));
      await act(async () => b.resolve([]));
      await clickLaunch(getByText);
      await waitFor(() => expect(createSession).toHaveBeenCalledOnce());
      expect(createSession.mock.calls[0][0]).toMatchObject({ profile: "b", [field]: false });
    });

    it("ignores the response of a profile that was superseded before it answered", async () => {
      const b = deferred();
      const c = deferred();
      fetchProjects.mockImplementation(({ profile }: { profile: string }) =>
        profile === "b" ? b.promise : profile === "c" ? c.promise : Promise.resolve(registry(false)),
      );
      const { getByText, findByText } = renderWizard();
      await waitFor(() => expect(fetchProjects).toHaveBeenCalledWith({ profile: "default" }));

      await pickProfile(findByText, /^b/);
      await waitFor(() => expect(fetchProjects).toHaveBeenCalledWith({ profile: "b" }));
      await pickProfile(findByText, /^c/);
      await waitFor(() => expect(fetchProjects).toHaveBeenCalledWith({ profile: "c" }));
      await act(async () => c.resolve(registry(true)));
      await act(async () => b.resolve(registry(false)));
      await clickLaunch(getByText);

      await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
      expect(createSession.mock.calls[0][0]).toMatchObject({ profile: "c", sandbox: true });
    });

    it("keeps the previous profile whole when the new profile's project request fails", async () => {
      // Off for the served profile, and the failed profile would sandbox by default: a mix of the two
      // (profile b with a's off override) must never be submitted.
      fetchProjects.mockImplementation(({ profile }: { profile: string }) =>
        Promise.resolve(profile === "b" ? null : registry(false)),
      );
      fetchSettings.mockImplementation((profile?: string) =>
        Promise.resolve({ sandbox: { enabled_by_default: profile === "b" } }),
      );
      const { getByText, findByText } = renderWizard();
      await waitFor(() => expect(fetchProjects).toHaveBeenCalledWith({ profile: "default" }));

      await pickProfile(findByText, /^b/);
      await findByText(/Could not load project settings for profile b/);
      await clickLaunch(getByText);

      await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
      const body = createSession.mock.calls[0][0];
      expect(body).toMatchObject({ sandbox: false });
      expect(body.profile).not.toBe("b");
    });
  });
});
