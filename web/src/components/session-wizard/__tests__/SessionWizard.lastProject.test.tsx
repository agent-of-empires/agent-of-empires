// @vitest-environment jsdom
//
// Wizard remembers the project (or Scratch) of the last launched session across opens,
// the same per-browser way it remembers the last tool and instruction.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, screen, waitFor } from "@testing-library/react";

import { SessionWizard, type WizardPrefill } from "../SessionWizard";
import { keepFolded, renderUnfolded as render, unfoldOnRender } from "./renderUnfolded";
import { fetchCreateProgress, fetchVolumeIgnoresPreview } from "../../../lib/api";

/** Launch is gated until the wizard's profile defaults have settled, the
 *  way a real click is; wait for it the same way. */
async function clickLaunch(getByText: (m: RegExp) => HTMLElement) {
  const button = getByText(/Launch session/).closest("button") as HTMLButtonElement;
  await waitFor(() => expect(button.disabled).toBe(false));
  fireEvent.click(button);
}

const createSession = vi.fn();
const fetchSettings = vi.fn();
const fetchProfiles = vi.fn();
const fetchIsGitRepo = vi.fn().mockResolvedValue(true);
const fetchRecentProjects = vi.fn();
const fetchProjects = vi.fn();
const fetchProfileAgents = vi.fn();

vi.mock("../../../lib/api", () => ({
  CREATE_OUTCOME_UNKNOWN: "create_outcome_unknown",
  fetchCreateProgress: vi.fn().mockResolvedValue(null),
  fetchCreateBootId: vi.fn().mockResolvedValue("boot-1"),
  fetchSettings: (...args: unknown[]) => fetchSettings(...args),
  fetchProfileAgents: (...args: unknown[]) => fetchProfileAgents(...args),
  fetchIsGitRepo: (...args: unknown[]) => fetchIsGitRepo(...args),
  fetchGroups: vi.fn().mockResolvedValue([]),
  fetchDockerStatus: vi.fn().mockResolvedValue({ available: true }),
  fetchSandboxImageStatus: vi.fn().mockResolvedValue(null),
  fetchProfiles: (...args: unknown[]) => fetchProfiles(...args),
  fetchVolumeIgnoresPreview: vi.fn().mockResolvedValue({ acknowledged: true, globs: [] }),
  fetchAgentExtensionOffer: vi.fn().mockResolvedValue({ ok: true, offer: null }),
  decideAgentExtension: vi.fn().mockResolvedValue({ ok: true }),
  markVolumeIgnoresGlobsAcknowledged: vi.fn().mockResolvedValue(undefined),
  fetchSessions: vi.fn().mockResolvedValue({ sessions: [] }),
  fetchRecentProjects: (...args: unknown[]) => fetchRecentProjects(...args),
  fetchProjects: (...args: unknown[]) => fetchProjects(...args),
  createSession: (...args: unknown[]) => createSession(...args),
}));

const PROJECT_KEY = "aoe-new-session-last-project";

afterEach(() => {
  cleanup();
  localStorage.clear();
});

const RECENTS = {
  projects: [
    {
      path: "/tmp/proj",
      display_name: "proj",
      tool: "claude",
      last_used_at: "2026-01-01T00:00:00Z",
    },
  ],
};

function renderWizard(prefill?: WizardPrefill, nameOnly = false) {
  return render(
    <SessionWizard
      onOpenSettingsTab={vi.fn()}
      servedProfile="default"
      onClose={() => {}}
      onCreated={() => {}}
      prefill={prefill}
      nameOnly={nameOnly}
    />,
  );
}

function launchButton(getByText: (m: RegExp) => HTMLElement): HTMLButtonElement {
  return getByText(/Launch session/).closest("button") as HTMLButtonElement;
}

describe("SessionWizard last-project memory", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
    keepFolded();
    createSession.mockResolvedValue({ ok: true, session: { id: "s1" } });
    fetchSettings.mockResolvedValue({});
    fetchProfiles.mockResolvedValue([]);
    fetchIsGitRepo.mockResolvedValue(true);
    fetchRecentProjects.mockResolvedValue(RECENTS);
    fetchProjects.mockResolvedValue([]);
    fetchProfileAgents.mockResolvedValue([]);
  });

  const project = (path: string) => ({
    name: path.split("/").pop(),
    path,
    scope: "global",
    pinned: false,
  });
  it.each<[string, string | null, string[], string]>([
    ["picks the only registered project when nothing is remembered", null, ["/src/app"], "Project: app"],
    ["leaves the choice open with two projects", null, ["/src/app", "/src/api"], "Project: Choose a project"],
    ["keeps a remembered Scratch over the only project", "scratch", ["/src/app"], "Project: Scratch"],
    ["keeps the last launched project over the only project", "/tmp/remembered", ["/src/app"], "Project: remembered"],
  ])("%s", async (_label, stored, paths, row) => {
    if (stored) localStorage.setItem(PROJECT_KEY, stored);
    fetchProjects.mockResolvedValue(paths.map(project));
    const { getByTestId } = renderWizard();
    await waitFor(() => expect(fetchSettings).toHaveBeenCalled());
    await act(async () => {});
    expect(screen.getByRole("button", { name: row })).toBe(getByTestId("wizard-project-row"));
  });

  it("drops the only project of a profile switched away from while it was looked up", async () => {
    unfoldOnRender();
    fetchProfiles.mockResolvedValue([
      { name: "default", is_default: true },
      { name: "work", is_default: false },
    ]);
    let answer!: (projects: unknown) => void;
    fetchProjects.mockImplementation(({ profile }: { profile: string }) =>
      profile === "default" ? new Promise((r) => (answer = r)) : Promise.resolve([]),
    );
    const { getByTestId } = renderWizard();
    fireEvent.click(await screen.findByText("Profile"));
    fireEvent.click(screen.getByRole("radio", { name: /work/ }));
    await waitFor(() => expect(fetchSettings).toHaveBeenCalledWith("work"));
    await act(async () => answer([project("/src/app")]));
    expect(screen.getByRole("button", { name: "Project: Choose a project" })).toBe(getByTestId("wizard-project-row"));
  });

  it.each<[string, Record<string, unknown>, boolean]>([
    ["a custom agent", { kind: "custom" }, true],
    ["a built-in agent", { kind: "builtin" }, false],
  ])("the undeliverable-prompt note with %s", async (_label, agent, warns) => {
    fetchProfileAgents.mockResolvedValue([
      { name: "shell", display_name: "shell", installed: true, acp_capable: false, ...agent },
    ]);
    const { findByTestId, queryByTestId, getByText } = renderWizard({
      path: "/tmp/other",
      tool: "shell",
      initialPrompt: "fix the test",
    });
    if (warns) expect((await findByTestId("wizard-prompt-undeliverable")).textContent).toMatch(/custom agent/);
    else {
      // Launch waits for the agent list, so once it is enabled the list has been applied.
      await waitFor(() => expect(launchButton(getByText).disabled).toBe(false));
      expect(queryByTestId("wizard-prompt-undeliverable")).toBeNull();
    }
  });

  it("warns when only the Issue text would reach a custom agent", async () => {
    fetchProfileAgents.mockResolvedValue([
      { name: "shell", display_name: "shell", installed: true, acp_capable: false, kind: "custom" },
    ]);
    const { findByTestId, getByRole } = renderWizard({
      path: "/tmp/other",
      tool: "shell",
      source: { label: "GitHub", title: "Bug", url: "", text: "steps to reproduce" },
    });
    const toggle = await waitFor(() => getByRole("switch", { name: "Add the issue text to the prompt" }));
    fireEvent.click(toggle);
    expect((await findByTestId("wizard-prompt-undeliverable")).textContent).toMatch(/custom agent/);
  });

  const prefillCases: Array<{ name: string; stored: string | null; expectedPath: string }> = [
    { name: "a launch writes the path it used", stored: null, expectedPath: "/tmp/other" },
    {
      name: "a prefill path wins over the memory",
      stored: "/tmp/remembered",
      expectedPath: "/tmp/other",
    },
  ];
  for (const c of prefillCases) {
    it(c.name, async () => {
      if (c.stored) localStorage.setItem(PROJECT_KEY, c.stored);
      const { getByText } = renderWizard({ path: "/tmp/other", tool: "claude" });

      await clickLaunch(getByText);

      await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
      expect(createSession.mock.calls[0][0]).toMatchObject({ path: c.expectedPath });
      await waitFor(() => expect(localStorage.getItem(PROJECT_KEY)).toBe(c.expectedPath));
    });
  }

  it("remembers the project once the Daemon names the Session, and not again when the create answers", async () => {
    let finish!: (r: unknown) => void;
    createSession.mockReturnValueOnce(new Promise((r) => (finish = r)));
    vi.mocked(fetchCreateProgress).mockResolvedValueOnce({
      stage: "preparing",
      hook: null,
      output: [],
      session_id: "s1",
    });
    const opened = vi.fn();
    const { getByText } = render(
      <SessionWizard
        onOpenSettingsTab={vi.fn()}
        servedProfile="default"
        onClose={() => {}}
        onCreated={() => {}}
        onOpenCreating={opened}
        prefill={{ path: "/tmp/other", tool: "claude" }}
      />,
    );
    try {
      await clickLaunch(getByText);
      await waitFor(() => expect(opened).toHaveBeenCalledWith("s1"));
      expect(localStorage.getItem(PROJECT_KEY)).toBe("/tmp/other");
      // A later launch from another form is remembered before this create answers.
      localStorage.setItem(PROJECT_KEY, "/tmp/later");
    } finally {
      // Settled here, so its poll ends with the test rather than outliving it.
      await act(async () => finish({ ok: true, session: { id: "s1" } }));
    }
    expect(localStorage.getItem(PROJECT_KEY)).toBe("/tmp/later");
  });

  it("keeps the remembered project for a group-only prefill and sends the group", async () => {
    localStorage.setItem(PROJECT_KEY, "/tmp/remembered");
    const { getByText } = renderWizard({ group: "alpha" });

    await clickLaunch(getByText);

    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(createSession.mock.calls[0][0]).toMatchObject({
      path: "/tmp/remembered",
      group: "alpha",
    });
  });

  it("remembers a scratch launch, and a plain or group-only open preselects Scratch", async () => {
    localStorage.setItem(PROJECT_KEY, "/tmp/remembered");
    const first = renderWizard({ scratch: true });
    await clickLaunch(first.getByText);
    await waitFor(() => expect(localStorage.getItem(PROJECT_KEY)).toBe("scratch"));
    cleanup();

    for (const prefill of [undefined, { group: "alpha" }]) {
      createSession.mockClear();
      const { getByText, getByTestId } = renderWizard(prefill);
      expect(screen.getByRole("button", { name: "Project: Scratch" })).toBe(getByTestId("wizard-project-row"));
      await clickLaunch(getByText);
      await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
      expect(createSession.mock.calls[0][0]).toMatchObject({ path: "", scratch: true });
      cleanup();
    }
  });

  it.each<[string, WizardPrefill, string]>([
    ["a project prefill", { path: "/tmp/other", tool: "claude" }, "Project: other"],
    ["a prefill that asks for a project", { initialTab: "recent" }, "Project: Choose a project"],
  ])("a remembered Scratch yields to %s", (_label, prefill, row) => {
    localStorage.setItem(PROJECT_KEY, "scratch");
    const { getByTestId } = renderWizard(prefill);
    expect(screen.getByRole("button", { name: row })).toBe(getByTestId("wizard-project-row"));
  });

  it.each(["click", "shortcut"])(
    "with no project the row asks for one, and Launch (%s) opens the picker instead of sending",
    async (how) => {
      // Not an absolute path, so nothing is seeded.
      localStorage.setItem(PROJECT_KEY, "not a path");
      const { getByText, getByTestId, findByRole } = renderWizard();

      expect(screen.getByRole("button", { name: "Project: Choose a project" })).toBe(getByTestId("wizard-project-row"));
      expect(getByTestId("wizard-project-row").className).toContain("outline-brand-600");
      expect(fetchIsGitRepo).not.toHaveBeenCalled();
      const button = launchButton(getByText);
      expect(button.disabled).toBe(false);
      if (how === "click") fireEvent.click(button);
      else fireEvent.keyDown(window, { key: "Enter", metaKey: true });

      expect(await findByRole("heading", { name: "Project" })).toBeTruthy();
      expect(createSession).not.toHaveBeenCalled();
      fireEvent.click((await screen.findByText("/tmp/proj")).closest("button")!);
      expect(screen.getByRole("button", { name: "Project: proj" })).toBe(getByTestId("wizard-project-row"));
    },
  );

  describe("initial focus", () => {
    const matchMedia = window.matchMedia;
    beforeEach(() => {
      // A fine pointer, where fields focus themselves.
      window.matchMedia = vi.fn().mockReturnValue({ matches: true }) as never;
    });
    afterEach(() => {
      window.matchMedia = matchMedia;
    });

    const projectRow = () => screen.getByTestId("wizard-project-row");
    const labelled = (label: string) => () => screen.getByLabelText(label);
    const remember = () => localStorage.setItem(PROJECT_KEY, "/tmp/remembered");
    const structured = [{ name: "claude", display_name: "claude", installed: true, acp_capable: true }];
    it.each<[string, () => void, WizardPrefill | undefined, boolean, unknown[], () => HTMLElement]>([
      ["a remembered project, Terminal only", remember, undefined, false, [], projectRow],
      ["a remembered project, Structured", remember, undefined, false, structured, labelled("First message")],
      ["no project, Structured", () => {}, undefined, false, structured, projectRow],
      ["More options open", unfoldOnRender, undefined, false, [], projectRow],
      [
        "a suggestion's prompt",
        () => {},
        { path: "/tmp/other", initialPrompt: "do it" },
        false,
        [],
        labelled("First message"),
      ],
      ["a name-only form", () => {}, undefined, true, structured, labelled("Title")],
    ])("focuses the right control with %s", async (_label, setup, prefill, nameOnly, agents, target) => {
      setup();
      fetchProfileAgents.mockResolvedValue(agents);
      renderWizard(prefill, nameOnly);
      await waitFor(() => expect(fetchSettings).toHaveBeenCalled());
      await act(async () => {});
      expect(document.activeElement).toBe(target());
    });

    it("moves focus to the Agent row when a late project agent removes the focused First message", async () => {
      remember();
      fetchProfileAgents.mockResolvedValue([
        ...structured,
        { name: "shell", display_name: "shell", installed: true, acp_capable: false },
      ]);
      let answer!: (projects: unknown) => void;
      fetchProjects.mockReturnValue(new Promise((r) => (answer = r)));
      renderWizard();
      await waitFor(() => expect(document.activeElement).toBe(screen.getByLabelText("First message")));
      await act(async () => answer([{ ...project("/tmp/remembered"), overrides: { default_tool: "shell" } }]));
      expect(screen.queryByLabelText("First message")).toBeNull();
      expect(document.activeElement).toBe(screen.getByTestId("wizard-agent-row"));
    });
  });

  it("shows no terminal-view guess while a structured agent's list loads", async () => {
    localStorage.setItem(PROJECT_KEY, "/tmp/remembered");
    let resolveAgents!: (agents: unknown) => void;
    fetchProfileAgents.mockReturnValue(new Promise((resolve) => (resolveAgents = resolve)));
    const seen: string[] = [];
    const observer = new MutationObserver(() => {
      const fold = document.querySelector('[data-testid="wizard-more-options"]');
      if (fold) seen.push(fold.textContent ?? "");
    });
    observer.observe(document.body, { subtree: true, childList: true, characterData: true });
    renderWizard();
    await waitFor(() => expect(fetchSettings).toHaveBeenCalled());
    await act(async () => {});
    const message = screen.getByLabelText("First message") as HTMLTextAreaElement;
    expect(message.disabled).toBe(true);

    await act(async () =>
      resolveAgents([{ name: "claude", display_name: "claude", installed: true, acp_capable: true }]),
    );
    await waitFor(() => expect((screen.getByLabelText("First message") as HTMLTextAreaElement).disabled).toBe(false));
    observer.disconnect();
    expect(screen.getByLabelText("First message")).toBe(message);
    expect(seen.length).toBeGreaterThan(0);
    expect(seen.filter((text) => text.includes("terminal view"))).toEqual([]);
  });

  describe("draft", () => {
    const DRAFT_KEY = "aoe-new-session-draft";
    const structured = [{ name: "claude", display_name: "claude", installed: true, acp_capable: true }];
    const message = () => screen.getByLabelText("First message") as HTMLTextAreaElement;
    const yolo = () => screen.getByRole("switch", { name: "Yolo mode" });
    const ready = async () => {
      await waitFor(() => expect(message().disabled).toBe(false));
    };

    beforeEach(() => {
      localStorage.setItem(PROJECT_KEY, "/tmp/remembered");
      fetchProfileAgents.mockResolvedValue(structured);
    });

    it("a closed plain form comes back as left, and a launch clears it", async () => {
      renderWizard();
      await ready();
      fireEvent.change(message(), { target: { value: "fix the flaky test" } });
      fireEvent.click(screen.getByTestId("wizard-more-options"));
      fireEvent.click(yolo());
      cleanup();

      const { getByText } = renderWizard();
      await ready();
      expect(message().value).toBe("fix the flaky test");
      // Folded again, with the restored Yolo mode named beside the toggle.
      expect(screen.getByTestId("wizard-more-options").textContent).toContain("yolo");
      await clickLaunch(getByText);
      await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
      expect(createSession.mock.calls[0][0]).toMatchObject({
        initial_prompt: "fix the flaky test",
        yolo_mode: true,
      });
      await waitFor(() => expect(localStorage.getItem(DRAFT_KEY)).toBeNull());
    });

    it("a picked Profile comes back after the form is closed", async () => {
      fetchProfiles.mockResolvedValue([
        { name: "default", is_default: true },
        { name: "work", is_default: false },
      ]);
      renderWizard();
      fireEvent.click(await screen.findByRole("button", { name: "Profile: Server default (default)" }));
      fireEvent.click(screen.getByRole("radio", { name: /work/ }));
      await screen.findByRole("button", { name: "Profile: work" });
      cleanup();

      renderWizard();
      await screen.findByRole("button", { name: "Profile: work" });
    });

    it("a restored draft closed untouched leaves a newer draft saved by another tab", async () => {
      localStorage.setItem(DRAFT_KEY, JSON.stringify([["initialPrompt", "older"]]));
      const first = renderWizard();
      await ready();
      const newer = JSON.stringify([["initialPrompt", "newer"]]);
      localStorage.setItem(DRAFT_KEY, newer);
      first.unmount();
      expect(localStorage.getItem(DRAFT_KEY)).toBe(newer);
    });

    it("an edit made while the create runs is kept as the draft", async () => {
      let finish!: (r: unknown) => void;
      createSession.mockReturnValueOnce(new Promise((r) => (finish = r)));
      const { getByText } = renderWizard();
      await ready();
      fireEvent.change(message(), { target: { value: "sent" } });
      fireEvent.click(screen.getByTestId("wizard-more-options"));
      fireEvent.click(yolo());
      await clickLaunch(getByText);
      await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
      fireEvent.change(message(), { target: { value: "typed during the wait" } });
      await act(async () => finish({ ok: true, session: { id: "s1" } }));
      expect(createSession.mock.calls[0][0]).toMatchObject({ initial_prompt: "sent", yolo_mode: true });
      expect(JSON.parse(localStorage.getItem(DRAFT_KEY)!)).toEqual([["initialPrompt", "typed during the wait"]]);
    });

    it("an edit made while a create waits on the volume-ignores confirm is kept as the draft", async () => {
      vi.mocked(fetchVolumeIgnoresPreview).mockResolvedValueOnce({
        acknowledged: false,
        globs: [{ pattern: "**/bin", matched_paths: ["/tmp/proj/bin"] }],
      });
      createSession.mockResolvedValueOnce({ ok: true, session: { id: "s1" } });
      const { getByText } = renderWizard();
      await ready();
      fireEvent.change(message(), { target: { value: "sent" } });
      fireEvent.click(screen.getByTestId("wizard-more-options"));
      fireEvent.click(screen.getByRole("switch", { name: "Run in a safe container" }));
      await clickLaunch(getByText);
      await screen.findByTestId("volume-ignores-glob-dialog");
      fireEvent.change(message(), { target: { value: "typed while confirming" } });
      fireEvent.click(screen.getByTestId("volume-ignores-glob-proceed"));
      await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
      expect(createSession.mock.calls[0][0]).toMatchObject({ initial_prompt: "sent" });
      expect(JSON.parse(localStorage.getItem(DRAFT_KEY)!)).toEqual([["initialPrompt", "typed while confirming"]]);
    });

    it("a create that finishes after its form closed leaves a newer form's draft", async () => {
      let finish!: (r: unknown) => void;
      createSession.mockReturnValueOnce(new Promise((r) => (finish = r)));
      vi.mocked(fetchCreateProgress).mockResolvedValueOnce({
        stage: "preparing",
        hook: null,
        output: [],
        session_id: "s1",
      });
      const first = render(
        <SessionWizard
          onOpenSettingsTab={vi.fn()}
          servedProfile="default"
          onClose={() => {}}
          onCreated={() => {}}
          onOpenCreating={() => first.unmount()}
          onCreatedInBackground={vi.fn()}
        />,
      );
      await ready();
      fireEvent.change(message(), { target: { value: "first" } });
      await clickLaunch(first.getByText);
      await waitFor(() => expect(screen.queryByLabelText("First message")).toBeNull());

      renderWizard();
      await ready();
      fireEvent.change(message(), { target: { value: "newer" } });
      cleanup();
      await act(async () => finish({ ok: true, session: { id: "s1" } }));
      expect(JSON.parse(localStorage.getItem(DRAFT_KEY)!)).toEqual([["initialPrompt", "newer"]]);
    });

    it("a create that finishes after its form was closed by hand leaves a newer form's draft", async () => {
      let finish!: (r: unknown) => void;
      createSession.mockReturnValueOnce(new Promise((r) => (finish = r)));
      const first = renderWizard();
      await ready();
      fireEvent.change(message(), { target: { value: "first" } });
      await clickLaunch(first.getByText);
      await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
      first.unmount();

      renderWizard();
      await ready();
      fireEvent.change(message(), { target: { value: "newer" } });
      cleanup();
      await act(async () => finish({ ok: true, session: { id: "s1" } }));
      expect(JSON.parse(localStorage.getItem(DRAFT_KEY)!)).toEqual([["initialPrompt", "newer"]]);
    });

    it("keeps a drafted sandbox image over the profile's", async () => {
      localStorage.setItem(
        DRAFT_KEY,
        JSON.stringify([
          ["sandboxEnabled", true],
          ["sandboxImage", "custom:1"],
        ]),
      );
      fetchSettings.mockResolvedValue({ sandbox: { default_image: "profile:img" } });
      const { getByText } = renderWizard();
      await ready();
      await clickLaunch(getByText);
      await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
      expect(createSession.mock.calls[0][0]).toMatchObject({ sandbox_image: "custom:1" });
    });

    it("a draft that edited only Yolo opens on the profile's agent", async () => {
      localStorage.setItem(DRAFT_KEY, JSON.stringify([["yoloMode", true]]));
      fetchProfileAgents.mockResolvedValue([
        ...structured,
        { name: "codex", display_name: "codex", installed: true, acp_capable: true },
      ]);
      fetchSettings.mockResolvedValue({ session: { default_tool: "codex" } });
      const { getByText } = renderWizard();
      await ready();
      await clickLaunch(getByText);
      await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
      expect(createSession.mock.calls[0][0]).toMatchObject({ tool: "codex", yolo_mode: true });
    });

    it("a refused launch keeps it", async () => {
      createSession.mockResolvedValue({ ok: false, error: "nope" });
      const { getByText } = renderWizard();
      await ready();
      fireEvent.change(message(), { target: { value: "keep me" } });
      await clickLaunch(getByText);
      await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
      cleanup();
      expect(JSON.parse(localStorage.getItem(DRAFT_KEY)!)).toEqual([["initialPrompt", "keep me"]]);
    });

    it("a suggestion's form neither restores nor replaces it", async () => {
      const saved = JSON.stringify([["initialPrompt", "plain draft"]]);
      localStorage.setItem(DRAFT_KEY, saved);
      renderWizard({ path: "/tmp/other", initialPrompt: "from the suggestion" });
      await ready();
      expect(message().value).toBe("from the suggestion");
      fireEvent.change(message(), { target: { value: "edited suggestion" } });
      cleanup();
      expect(localStorage.getItem(DRAFT_KEY)).toBe(saved);
    });
  });

  it("never seeds the hidden path of a name-only (CityHall) wizard", async () => {
    localStorage.setItem(PROJECT_KEY, "/tmp/remembered");
    const { getByText } = renderWizard(undefined, true);

    await clickLaunch(getByText);

    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(createSession.mock.calls[0][0]).toMatchObject({ path: "" });
    expect(fetchIsGitRepo).not.toHaveBeenCalled();
  });

  it("shows the remembered selection even when the picker has no saved or recent rows", async () => {
    // The project row names the target Launch will use.
    fetchRecentProjects.mockResolvedValue({ projects: [] });
    localStorage.setItem(PROJECT_KEY, "/tmp/remembered");
    const { getByText, findByText } = renderWizard();

    await waitFor(() => expect(launchButton(getByText).disabled).toBe(false));
    expect(await findByText("remembered")).toBeTruthy();
  });

  it("holds Launch until the profile defaults have landed, then submits them", async () => {
    // A remembered path satisfies the submit gate at mount, before the chained
    // profiles/settings fetch resolves; a launch in that window would send
    // initialData's sandbox/worktree/yolo instead of the profile's. Reported
    // by review; reproduction adapted from it.
    localStorage.setItem(PROJECT_KEY, "/tmp/remembered");
    let resolveSettings!: (settings: unknown) => void;
    fetchSettings.mockReturnValue(new Promise((resolve) => (resolveSettings = resolve)));
    const { getByText } = renderWizard();

    await waitFor(() => expect(fetchSettings).toHaveBeenCalled());
    expect(launchButton(getByText).disabled).toBe(true);
    fireEvent.click(getByText(/Launch session/));
    fireEvent.keyDown(window, { key: "Enter", metaKey: true });
    expect(createSession).not.toHaveBeenCalled();

    await act(async () => resolveSettings({ sandbox: { enabled_by_default: true }, worktree: { enabled: true } }));
    await waitFor(() => expect(launchButton(getByText).disabled).toBe(false));
    await clickLaunch(getByText);

    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(createSession.mock.calls[0][0]).toMatchObject({
      path: "/tmp/remembered",
      sandbox: true,
      worktree_enabled: true,
    });
  });

  it("still fetches and applies settings when the profiles fetch fails", async () => {
    localStorage.setItem(PROJECT_KEY, "/tmp/remembered");
    fetchProfiles.mockRejectedValue(new Error("profiles down"));
    fetchSettings.mockResolvedValue({ sandbox: { enabled_by_default: true } });
    const { getByText } = renderWizard();

    await clickLaunch(getByText);

    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(createSession.mock.calls[0][0]).toMatchObject({
      path: "/tmp/remembered",
      sandbox: true,
    });
  });

  it("does not stay disabled when the settings fetch fails", async () => {
    localStorage.setItem(PROJECT_KEY, "/tmp/remembered");
    fetchSettings.mockRejectedValue(new Error("boom"));
    const { getByText } = renderWizard();

    await waitFor(() => expect(launchButton(getByText).disabled).toBe(false));
    await clickLaunch(getByText);

    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(createSession.mock.calls[0][0]).toMatchObject({ path: "/tmp/remembered" });
  });
});
