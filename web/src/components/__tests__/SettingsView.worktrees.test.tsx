// @vitest-environment jsdom
// Settings › New Sessions › Worktrees: the worktree rows with a live path preview, the two session rows the page
// shows, and the worktree Advanced fold; Defaults stops drawing those session rows.

import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { SettingsView } from "../SettingsView";
import * as api from "../../lib/api";
import { resetSettingsStore, useProfileSettings } from "../../lib/settingsStore";
import { previewWorktreePath } from "../../lib/worktreePathPreview";

const PROFILES = [{ name: "main", is_default: true }];

const row = (section: string, field: string, label: string, widget: Record<string, unknown>, extra = {}) => ({
  section,
  field,
  label,
  widget,
  category: section,
  description: "",
  web_write: { policy: "allow" },
  profile_overridable: true,
  validation: { rule: "none" },
  advanced: false,
  ...extra,
});
const here = { web_tab: "worktrees" };
const advanced = { advanced: true };
const toggle = { kind: "toggle" };

// The real shapes, as GET /api/settings/schema serves them.
const SCHEMA = [
  row("worktree", "enabled", "Use a worktree for new Sessions", toggle),
  row(
    "worktree",
    "path_template",
    "Where worktrees go",
    { kind: "text" },
    {
      summary: "{repo-name} and {branch} are filled in. Relative paths start from the repository.",
    },
  ),
  row("worktree", "bare_repo_path_template", "Where worktrees go for a bare repository", { kind: "text" }, advanced),
  row("worktree", "auto_cleanup", "Remove the worktree with the Session", toggle),
  row("worktree", "delete_branch_on_cleanup", "Delete the branch too", toggle, advanced),
  row("worktree", "workspace_path_template", "Where multi-repo workspaces go", { kind: "text" }, advanced),
  row("worktree", "workspace_by_default", "Workspace by Default", toggle, advanced),
  row("worktree", "init_submodules", "Set up submodules", toggle, advanced),
  row("worktree", "default_base_branch", "Base branch for new worktrees", { kind: "optional_text" }, advanced),
  row("session", "smart_rename", "Smart Session Rename", toggle),
  row("session", "pre_trust_agent_folders", 'Skip the Agent\'s "trust this folder?" prompt', toggle, here),
  row("session", "tie_workdir_to_name", "Name the worktree folder after the Session title", toggle, here),
];
const ROWS = [
  "Use a worktree for new Sessions",
  "Where worktrees go",
  "Remove the worktree with the Session",
  'Skip the Agent\'s "trust this folder?" prompt',
  "Name the worktree folder after the Session title",
];
const MOVED = ROWS.slice(3);
// Every advanced worktree row, in registry order (worktree_folds_its_bare_repository_workspace_and_submodule_rows).
const FOLDED = [
  "Where worktrees go for a bare repository",
  "Delete the branch too",
  "Where multi-repo workspaces go",
  "Workspace by Default",
  "Set up submodules",
  "Base branch for new worktrees",
];

vi.mock("../../lib/api", () => ({
  fetchDevices: vi.fn(() => Promise.resolve(null)),
  fetchThemes: vi.fn(() => Promise.resolve([])),
  fetchSuggestions: vi.fn(() => Promise.resolve(null)),
  fetchProfiles: vi.fn(() => Promise.resolve(PROFILES)),
  fetchPlugins: vi.fn(() => Promise.resolve(null)),
  fetchSettings: vi.fn(),
  getSettingsSchema: vi.fn(() => Promise.resolve(SCHEMA)),
  updateSettings: vi.fn(() => Promise.resolve("committed" as const)),
  updateProfileSettings: vi.fn(() => Promise.resolve("committed" as const)),
  setDefaultProfile: vi.fn(() => Promise.resolve(true)),
  fetchAgents: vi.fn(() => Promise.resolve([])),
  fetchAcpOptionCatalog: vi.fn(() => Promise.resolve({ version: 1, agents: {} })),
}));

beforeEach(() => {
  resetSettingsStore();
  vi.clearAllMocks();
  vi.mocked(api.fetchSettings).mockResolvedValue({
    worktree: {
      enabled: true,
      path_template: "../{repo-name}-worktrees/{branch}",
      auto_cleanup: true,
      bare_repo_path_template: "./{branch}",
      delete_branch_on_cleanup: false,
      workspace_path_template: "../{repo-name}-workspaces/{branch}",
      workspace_by_default: false,
      init_submodules: true,
      default_base_branch: null,
    },
    session: { smart_rename: true, pre_trust_agent_folders: false, tie_workdir_to_name: true },
  } as never);
});

function renderTab(tab: string) {
  return render(<SettingsView onClose={() => {}} tab={tab} onSelectTab={() => {}} onServerAboutRefresh={() => {}} />);
}

const labelsInOrder = (labels: string[]) =>
  labels.map((l) => screen.getByText(l)).every((el, i, all) => i === 0 || all[i - 1]!.compareDocumentPosition(el) & 4);
const pathInput = () => screen.getByRole("textbox", { name: "Where worktrees go" }) as HTMLInputElement;
// Found from the row, not from the input, so the check below proves the input points at it.
const preview = () => document.querySelector('[data-settings-field="worktree.path_template"] [id$="-note"]')!;

describe("Worktrees", () => {
  it("draws the worktree rows, then the two session rows, then a closed Advanced fold", async () => {
    renderTab("worktrees");
    await screen.findByText("Name the worktree folder after the Session title");
    expect(labelsInOrder(ROWS)).toBe(true);
    const fold = screen.getByRole("button", { name: /Advanced/ });
    expect(fold.getAttribute("aria-expanded")).toBe("false");
    expect(fold.textContent).toContain("Bare repositories, workspaces, submodules");
    for (const label of FOLDED) expect(screen.queryByText(label)).toBeNull();
    // Defaults' own rows stay there.
    expect(screen.queryByText("Smart Session Rename")).toBeNull();
    fireEvent.click(fold);
    expect(labelsInOrder([MOVED.at(-1)!, ...FOLDED])).toBe(true);
  });

  it("previews where a worktree lands, follows typing before a save, and describes the field", async () => {
    renderTab("worktrees");
    await screen.findByText("Where worktrees go");
    const input = pathInput();
    expect(preview().textContent).toBe("For my-app on fix-login → ../my-app-worktrees/fix-login");
    expect(input.getAttribute("aria-describedby")!.split(" ")).toContain(preview().id);

    fireEvent.focus(input);
    fireEvent.change(input, { target: { value: "~/wt/{branch}" } });
    expect(preview().textContent).toBe("For my-app on fix-login → ~/wt/fix-login");
    fireEvent.change(input, { target: { value: "~/wt/{repo-name}/{branch}-{session-id}/$HOME" } });
    expect(preview().textContent).toBe(
      "For my-app on fix-login in Session 1a2b3c4d → ~/wt/my-app/fix-login-1a2b3c4d/$HOME",
    );

    fireEvent.blur(input);
    await waitFor(() =>
      expect(api.updateSettings).toHaveBeenCalledWith(
        { worktree: { path_template: "~/wt/{repo-name}/{branch}-{session-id}/$HOME" } },
        "main",
      ),
    );
    // Saves go out in order, so one made while typing would have been sent before this one.
    expect(api.updateSettings).toHaveBeenCalledTimes(1);
  });

  it("rolls the preview back with the field when the save is rejected", async () => {
    renderTab("worktrees");
    await screen.findByText("Where worktrees go");
    vi.mocked(api.updateSettings).mockResolvedValueOnce("rejected" as never);
    fireEvent.focus(pathInput());
    fireEvent.change(pathInput(), { target: { value: "~/wt/{branch}" } });
    fireEvent.blur(pathInput());
    await waitFor(() => expect(api.fetchSettings).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(pathInput().value).toBe("../{repo-name}-worktrees/{branch}"));
    expect(preview().textContent).toBe("For my-app on fix-login → ../my-app-worktrees/fix-login");
  });

  it.each([
    ["it is focused again", "~/wt/{branch}", () => fireEvent.blur(pathInput()), () => fireEvent.focus(pathInput())],
    [
      "typing goes on after Enter",
      "~/wt/more/{branch}",
      () => fireEvent.keyDown(pathInput(), { key: "Enter" }),
      () => fireEvent.change(pathInput(), { target: { value: "~/wt/more/{branch}" } }),
    ],
  ])(
    "keeps the preview on the field's text when %s before a rejected save settles",
    async (_when, shown, save, resume) => {
      // Shows the store's saved value, so the test can wait for the rollback the focused field hides.
      function SavedPath() {
        const settings = useProfileSettings("main").settings as { worktree?: { path_template?: string } } | null;
        return <span data-testid="saved-path">{settings?.worktree?.path_template}</span>;
      }
      render(
        <>
          <SettingsView onClose={() => {}} tab="worktrees" onSelectTab={() => {}} onServerAboutRefresh={() => {}} />
          <SavedPath />
        </>,
      );
      await screen.findByText("Where worktrees go");
      let settle!: (outcome: "rejected") => void;
      vi.mocked(api.updateSettings).mockImplementationOnce(() => new Promise((r) => (settle = r)));
      fireEvent.focus(pathInput());
      fireEvent.change(pathInput(), { target: { value: "~/wt/{branch}" } });
      save();
      await waitFor(() => expect(api.updateSettings).toHaveBeenCalledTimes(1));
      resume();
      settle("rejected");
      await waitFor(() =>
        expect(screen.getByTestId("saved-path").textContent).toBe("../{repo-name}-worktrees/{branch}"),
      );
      expect(pathInput().value).toBe(shown);
      expect(preview().textContent).toBe(`For my-app on fix-login → ${previewWorktreePath(shown)}`);
    },
  );

  it("keeps the preview on the text the field shows after Enter, and on what is typed next", async () => {
    renderTab("worktrees");
    await screen.findByText("Where worktrees go");
    fireEvent.focus(pathInput());
    fireEvent.change(pathInput(), { target: { value: "~/a/{branch}" } });
    fireEvent.keyDown(pathInput(), { key: "Enter" });
    await waitFor(() => expect(api.updateSettings).toHaveBeenCalledTimes(1));
    expect(preview().textContent).toBe(`For my-app on fix-login → ${previewWorktreePath(pathInput().value)}`);
    fireEvent.change(pathInput(), { target: { value: "~/b/{branch}" } });
    expect(pathInput().value).toBe("~/b/{branch}");
    expect(preview().textContent).toBe("For my-app on fix-login → ~/b/fix-login");
  });

  it("saves a session row from this page to the session section", async () => {
    renderTab("worktrees");
    const toggleRow = await screen.findByRole("switch", { name: MOVED[1] });
    fireEvent.click(toggleRow);
    await waitFor(() =>
      expect(api.updateSettings).toHaveBeenCalledWith({ session: { tie_workdir_to_name: false } }, "main"),
    );
  });

  it("leaves the two rows off Defaults", async () => {
    renderTab("defaults");
    await screen.findByText("Smart Session Rename");
    for (const label of MOVED) expect(screen.queryByText(label)).toBeNull();
    const defaults = screen.getByText("Smart Session Rename").closest("[data-settings-section]")!;
    expect(within(defaults as HTMLElement).queryByText(/worktree folder/)).toBeNull();
  });
});
