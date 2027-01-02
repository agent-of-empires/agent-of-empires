// @vitest-environment jsdom
//
// Wizard remembers the project (or Scratch) of the last launched session across opens,
// the same per-browser way it remembers the last tool and instruction.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, screen, waitFor } from "@testing-library/react";

import { SessionWizard, type WizardPrefill } from "../SessionWizard";
import { keepFolded, renderUnfolded as render } from "./renderUnfolded";
import { fetchVolumeIgnoresPreview } from "../../../lib/api";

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
  fetchCreateOrigin: vi.fn().mockResolvedValue({ bootId: "boot-1" }),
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
    // With an empty agent list the form keeps the remembered agent, the only one it has.
    localStorage.setItem("aoe-acp-last-tool", "claude");
    keepFolded();
    createSession.mockResolvedValue({ ok: true, session: { id: "s1" } });
    fetchSettings.mockResolvedValue({ acp: { structured_view: "structured" } });
    fetchProfiles.mockResolvedValue([]);
    fetchIsGitRepo.mockResolvedValue(true);
    fetchRecentProjects.mockResolvedValue(RECENTS);
    fetchProjects.mockResolvedValue([]);
    fetchProfileAgents.mockResolvedValue([]);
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

    it("restores the hold with a plain draft that Terminal view cannot send", async () => {
      localStorage.setItem(DRAFT_KEY, JSON.stringify([["initialPrompt", "keep me"]]));
      fetchSettings.mockResolvedValue({ acp: { structured_view: "auto" } });
      const { getByText } = renderWizard();
      await waitFor(() => expect(screen.getByTestId("wizard-prompt-held")).toBeTruthy());
      expect(message().value).toBe("keep me");
      await clickLaunch(getByText);
      await waitFor(() =>
        expect(screen.getByTestId("session-wizard").textContent).toContain(
          "Copy it and clear First message to launch without it",
        ),
      );
      expect(createSession).not.toHaveBeenCalled();
      fireEvent.click(screen.getByRole("button", { name: "Discard message" }));
      await waitFor(() => expect(screen.queryByLabelText("First message")).toBeNull());
      await clickLaunch(getByText);
      await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
      expect(createSession.mock.calls[0][0].initial_prompt).toBeUndefined();
    });

    it("keeps the hold when a Command override is entered and erased on a reopened draft", async () => {
      localStorage.setItem(DRAFT_KEY, JSON.stringify([["initialPrompt", "keep me"]]));
      fetchSettings.mockResolvedValue({ acp: { structured_view: "structured" } });
      fetchProfileAgents.mockResolvedValue([{ ...structured[0], acp_create_ready: false }]);
      const { getByText } = renderWizard();
      await waitFor(() => expect(launchButton(getByText).disabled).toBe(false));
      expect(screen.getByTestId("wizard-prompt-held")).toBeTruthy();
      expect(message().value).toBe("keep me");

      fireEvent.click(screen.getByTestId("wizard-agent-row"));
      const override = screen.getByLabelText("Command override");
      fireEvent.change(override, { target: { value: "/usr/bin/claude" } });
      fireEvent.change(override, { target: { value: "" } });
      fireEvent.click(screen.getByRole("button", { name: "Done" }));
      expect(screen.getByTestId("wizard-prompt-held")).toBeTruthy();
      expect(message().value).toBe("keep me");

      await clickLaunch(getByText);
      await waitFor(() =>
        expect(screen.getByTestId("session-wizard").textContent).toContain(
          "Copy it and clear First message to launch without it",
        ),
      );
      expect(createSession).not.toHaveBeenCalled();
      fireEvent.click(screen.getByRole("button", { name: "Discard message" }));
      await waitFor(() => expect(screen.queryByLabelText("First message")).toBeNull());
      await clickLaunch(getByText);
      await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
      expect(createSession.mock.calls[0][0].initial_prompt).toBeUndefined();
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
    // The same press, still held: only a new one launches.
    fireEvent.keyDown(window, { key: "Enter", metaKey: true, repeat: true });
    // A started launch disables the button at once, and creates the session only later.
    expect(launchButton(getByText).disabled).toBe(false);
    await clickLaunch(getByText);

    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(createSession.mock.calls[0][0]).toMatchObject({
      path: "/tmp/remembered",
      sandbox: true,
      worktree_enabled: true,
    });
  });

  it("locks the sandbox on when the global config requires it, and says why", async () => {
    localStorage.setItem(PROJECT_KEY, "/tmp/remembered");
    fetchSettings.mockResolvedValue({ sandbox: { required: true, enabled_by_default: false } });
    const { getByText, getByRole } = renderWizard();

    fireEvent.click(getByText("More options"));
    const why = await waitFor(() => getByRole("button", { name: "Why is the Sandbox required?" }));
    expect(getByRole("switch", { name: "Run in a safe container" })).toHaveProperty("disabled", true);
    fireEvent.click(why);
    expect(getByText("sandbox.required")).toBeTruthy();

    await clickLaunch(getByText);
    await waitFor(() => expect(createSession).toHaveBeenCalledTimes(1));
    expect(createSession.mock.calls[0][0]).toMatchObject({ sandbox: true });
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
});
