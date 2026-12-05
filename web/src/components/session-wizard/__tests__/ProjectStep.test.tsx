// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

import { ProjectStep } from "../steps/ProjectStep";
import { initialData, type WizardData } from "../wizardReducer";
import type { AgentInfo, ImportableSession, ProjectInfo } from "../../../lib/types";
import type { RecentProjectEntry } from "../../../lib/api";
import { agent, mockSession } from "./fixtures";

vi.mock("../../../lib/platform", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/platform")>()),
  hasFinePointer: () => true,
}));

vi.mock("../../../lib/api", () => ({
  fetchSessions: vi.fn(),
  fetchRecentProjects: vi.fn(),
  fetchProjects: vi.fn(),
  getHomePath: vi.fn(),
  browseFilesystem: vi.fn(),
  listImportableSessions: vi.fn(),
}));

import {
  browseFilesystem,
  fetchProjects,
  fetchRecentProjects,
  fetchSessions,
  getHomePath,
  listImportableSessions,
} from "../../../lib/api";

beforeEach(() => {
  vi.mocked(fetchSessions).mockResolvedValue({
    sessions: [],
    workspace_ordering: [],
    cursor: { epoch: "boot", revision: 1n },
  });
  vi.mocked(fetchRecentProjects).mockResolvedValue({ projects: [] });
  vi.mocked(fetchProjects).mockResolvedValue([]);
  vi.mocked(getHomePath).mockResolvedValue(null);
  vi.mocked(browseFilesystem).mockResolvedValue({ ok: false, entries: [] } as never);
});

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

function renderStep(
  data: Partial<WizardData> = {},
  props: {
    initialTab?: "import";
    agents?: AgentInfo[];
    profile?: string;
    wizardOpener?: HTMLElement | null;
  } = {},
) {
  const onChange = vi.fn();
  const onPicked = vi.fn();
  const step = (d: Partial<WizardData>) => (
    <ProjectStep
      profile="default"
      profile={d.profile || "default"}
      data={{ ...initialData, ...d }}
      onChange={onChange}
      onPicked={onPicked}
      {...props}
    />
  );
  const { rerender } = render(step(data));
  return { onChange, onPicked, rerender: (d: Partial<WizardData>) => rerender(step(d)) };
}

const sessions = (...list: ReturnType<typeof mockSession>[]) =>
  vi.mocked(fetchSessions).mockResolvedValue({
    sessions: list,
    workspace_ordering: [],
    cursor: { epoch: "boot", revision: 1n },
  });
const savedProjects = (...paths: string[]) =>
  vi
    .mocked(fetchProjects)
    .mockResolvedValue(
      paths.map((path) => ({ name: path.split("/").pop()!, path, scope: "global", pinned: false }) as ProjectInfo),
    );
const recentEntries = (entries: Partial<RecentProjectEntry>[]) =>
  vi.mocked(fetchRecentProjects).mockResolvedValue({
    projects: entries.map((e) => ({
      path: "/repo/frontend",
      display_name: "frontend",
      tool: "claude",
      last_used_at: "2025-09-09T00:00:00+00:00",
      ...e,
    })),
  });
// The Recent tab button also reads "Recent"; section headers are <p>.
const header = (text: string) => screen.queryByText(text, { selector: "p" });

describe("initial focus", () => {
  const openerButton = () => {
    const button = document.createElement("button");
    document.body.append(button);
    return button;
  };

  it("focuses the search field once projects load when focus sits on the wizard's opener", async () => {
    savedProjects("/repo/one");
    const opener = openerButton();
    const loadingClose = openerButton();
    loadingClose.focus(); // the loading modal's Close held focus when the panel opened
    renderStep({}, { wizardOpener: opener });
    opener.focus(); // the swap restored focus to the opener
    await waitFor(() => expect(document.activeElement).toBe(screen.getByLabelText("Search projects")));
    opener.remove();
    loadingClose.remove();
  });

  it("leaves focus the user placed elsewhere alone", async () => {
    savedProjects("/repo/one");
    const opener = openerButton();
    const elsewhere = openerButton();
    opener.focus();
    renderStep({}, { wizardOpener: opener });
    elsewhere.focus(); // the user moves on before the projects arrive
    await screen.findByLabelText("Search projects");
    expect(document.activeElement).toBe(elsewhere);
    opener.remove();
    elsewhere.remove();
  });
});

describe("scratch", () => {
  it("clicking Recent with Scratch picked focuses the search field", async () => {
    savedProjects("/repo/one");
    renderStep({ scratch: true });
    const recent = await screen.findByRole("button", { name: "Recent" });
    recent.focus();
    fireEvent.click(recent);
    await waitFor(() => expect(document.activeElement).toBe(screen.getByLabelText("Search projects")));
  });

  it("picks a scratch folder in one click", async () => {
    const { onChange, onPicked } = renderStep();
    fireEvent.click(await screen.findByRole("button", { name: "Scratch" }));
    expect(onChange.mock.calls).toEqual([["scratch", true]]);
    expect(onPicked).toHaveBeenCalledTimes(1);
  });
});

describe("recent and saved projects", () => {
  it("shows a persisted project with no live session, and a live one only once", async () => {
    sessions(mockSession({ project_path: "/repo/live", last_accessed_at: "2025-09-10T00:00:00Z" }));
    recentEntries([{}, { path: "/repo/live", display_name: "live", last_used_at: "2025-01-01T00:00:00+00:00" }]);
    renderStep();
    expect(await screen.findByText("frontend")).toBeTruthy();
    expect(screen.getByText("0 sessions")).toBeTruthy();
    expect(screen.getAllByText("live")).toHaveLength(1);
    expect(screen.getByText("1 session")).toBeTruthy();
  });

  it("renders recents when the recent-projects fetch fails", async () => {
    sessions(mockSession({ project_path: "/repo/alpha" }));
    vi.mocked(fetchRecentProjects).mockResolvedValue(null);
    renderStep();
    expect((await screen.findAllByText("alpha")).length).toBeGreaterThan(0);
  });

  it("renders Saved and Recent sections, deduping a shared path into Saved", async () => {
    savedProjects("/repo/alpha", "/repo/dup");
    sessions(mockSession({ id: "b", project_path: "/repo/beta" }), mockSession({ id: "d", project_path: "/repo/dup" }));
    renderStep();
    expect(await screen.findByText("Projects", { selector: "p" })).toBeTruthy();
    expect(header("Recent")).toBeTruthy();
    expect(screen.getByText("/repo/alpha")).toBeTruthy();
    expect(screen.getByText("/repo/beta")).toBeTruthy();
    expect(screen.getAllByText("/repo/dup")).toHaveLength(1);
  });

  it.each([
    ["saved", () => savedProjects("/repo/alpha"), "/repo/alpha"],
    ["recent", () => sessions(mockSession({ project_path: "/repo/beta" })), "/repo/beta"],
  ])("selects a %s project's path on click", async (_, seed, path) => {
    seed();
    const { onChange, onPicked } = renderStep();
    fireEvent.click((await screen.findByText(path)).closest("button")!);
    expect(onChange).toHaveBeenCalledWith("path", path);
    expect(onPicked).toHaveBeenCalledTimes(1);
  });

  it("reports each selection's saved overrides, undefined when there are none", async () => {
    vi.mocked(fetchProjects).mockResolvedValue([
      {
        name: "alpha",
        path: "/repo/alpha",
        scope: "global",
        pinned: false,
        overrides: { worktree_enabled: true },
      },
      { name: "beta", path: "/repo/beta", scope: "global", pinned: false },
    ] as ProjectInfo[]);
    const onSelectSavedProject = vi.fn();
    render(
      <ProjectStep
        profile="default"
        data={initialData}
        onChange={vi.fn()}
        onSelectSavedProject={onSelectSavedProject}
      />,
    );
    fireEvent.click((await screen.findByText("/repo/alpha")).closest("button")!);
    fireEvent.click((await screen.findByText("/repo/beta")).closest("button")!);
    expect(onSelectSavedProject.mock.calls).toEqual([
      [{ worktree_enabled: true }, "/repo/alpha"],
      [undefined, "/repo/beta"],
    ]);
  });

  it("reports null, not undefined, when the registry could not be loaded", async () => {
    vi.mocked(fetchRecentProjects).mockResolvedValue({
      projects: [{ path: "/repo/alpha", display_name: "alpha", last_used_at: null, tool: "claude" }],
    } as Awaited<ReturnType<typeof fetchRecentProjects>>);
    vi.mocked(fetchProjects).mockResolvedValue(null);
    const onSelectSavedProject = vi.fn();
    render(
      <ProjectStep
        profile="default"
        data={initialData}
        onChange={vi.fn()}
        onSelectSavedProject={onSelectSavedProject}
      />,
    );
    expect((await screen.findByRole("alert")).textContent).toMatch(/^Projects could not be loaded\./);
    fireEvent.click((await screen.findByText("/repo/alpha")).closest("button")!);
    expect(onSelectSavedProject.mock.calls).toEqual([[null, "/repo/alpha"]]);
  });

  it("falls back to the Browse tab with nothing to pick", async () => {
    vi.mocked(fetchSessions).mockResolvedValue(null);
    renderStep();
    expect(await screen.findByRole("button", { name: "Browse", exact: true })).toBeTruthy();
    expect(header("Recent")).toBeNull();
  });
});

describe("project search", () => {
  const NAMES = ["alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "zebra"];
  beforeEach(() => {
    recentEntries(
      NAMES.map((name, i) => ({
        path: `/repo/${name}`,
        display_name: name,
        last_used_at: `2025-09-${String(20 - i).padStart(2, "0")}T00:00:00+00:00`,
      })),
    );
  });

  const search = async (value: string) =>
    fireEvent.change(await screen.findByLabelText("Search projects"), { target: { value } });

  it("caps recents with an empty query and searches the full list by name or path", async () => {
    renderStep();
    expect(await screen.findByText("foxtrot")).toBeTruthy();
    expect(screen.queryByText("golf")).toBeNull();
    await search("zeb");
    expect(await screen.findByText("zebra")).toBeTruthy();
    expect(screen.queryByText("alpha")).toBeNull();
    await search("/repo/golf");
    expect(await screen.findByText("golf")).toBeTruthy();
    await search("");
    expect(await screen.findByText("alpha")).toBeTruthy();
    expect(screen.queryByText("zebra")).toBeNull();
  });

  it("filters saved projects too", async () => {
    savedProjects("/repo/saved-yankee");
    renderStep();
    expect(await screen.findByText("saved-yankee")).toBeTruthy();
    await search("yank");
    expect(screen.queryByText("alpha")).toBeNull();
    await search("alpha");
    expect(await screen.findByText("alpha")).toBeTruthy();
    expect(screen.queryByText("saved-yankee")).toBeNull();
  });
});

describe("Import session tab", () => {
  const SESSIONS: ImportableSession[] = [
    {
      session_id: "713b",
      cwd: "/Users/me/alpha",
      title: "Fix the spinner bug",
      updated_at: "2023-11-14T22:13:20.000Z",
      cwd_exists: true,
    },
    {
      session_id: "dead",
      cwd: "/Users/me/gone",
      title: "Old work",
      updated_at: "2020-09-13T12:26:40.000Z",
      cwd_exists: false,
    },
  ];
  const CLAUDE = agent("claude", { acp_installed: true, acp_command: "claude-agent-acp" });
  const PI = agent("pi", { acp_installed: true, acp_command: "pi-acp" });
  const renderImport = (importAcpSessionId = "", agents = [CLAUDE]) =>
    renderStep({ importAcpSessionId }, { initialTab: "import", agents });
  const row = async (title: string) => (await screen.findByText(title)).closest("button") as HTMLButtonElement;
  const listed = (sessions: ImportableSession[], truncated = false) =>
    vi.mocked(listImportableSessions).mockResolvedValue({ ok: true, sessions, truncated });
  const agentSelect = () => screen.getByLabelText("Agent to import from") as HTMLSelectElement;

  beforeEach(() => {
    localStorage.clear();
    listed(SESSIONS);
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("hides missing-cwd sessions until toggled, then shows them disabled", async () => {
    renderImport();
    await screen.findByText("Fix the spinner bug");
    expect(screen.getByText("/Users/me/alpha")).toBeTruthy();
    expect(screen.queryByText("Old work")).toBeNull();
    fireEvent.click(screen.getByLabelText("Show sessions with missing directories"));
    expect((await row("Old work")).disabled).toBe(true);
  });

  it("selecting a session prefills a structured import for the chosen agent", async () => {
    const { onChange } = renderStep(
      {
        useWorktree: true,
        sandboxEnabled: true,
        extraRepoPaths: ["/previous/repo"],
        repoBases: { "/previous/repo": "main" },
        scratch: true,
        attachExisting: true,
        worktreeBranch: "old",
        baseBranch: "main",
      },
      { initialTab: "import", agents: [CLAUDE] },
    );
    fireEvent.click(await row("Fix the spinner bug"));
    expect(Object.fromEntries(onChange.mock.calls)).toMatchObject({
      importAcpSessionId: "713b",
      path: "/Users/me/alpha",
      tool: "claude",
      useStructuredView: true,
      useWorktree: false,
      extraRepoPaths: [],
      repoBases: {},
      sandboxEnabled: false,
      scratch: false,
      attachExisting: false,
      worktreeBranch: "",
      baseBranch: "",
    });
  });

  it("highlights the selected session and filters by title", async () => {
    renderImport("713b");
    expect((await row("Fix the spinner bug")).getAttribute("aria-pressed")).toBe("true");
    fireEvent.change(screen.getByLabelText("Filter sessions"), { target: { value: "zzznomatch" } });
    await waitFor(() => expect(screen.queryByText("Fix the spinner bug")).toBeNull());
  });

  it("imports through a plugin row only while the host owns the adapter", async () => {
    const OMP = agent("omp", {
      kind: "plugin",
      acp_installed: true,
      acp_command: "omp",
      acp_args: ["acp"],
    });
    renderImport("", [OMP]);
    await screen.findByText("Fix the spinner bug");
    expect(agentSelect().value).toBe("omp");
    expect(listImportableSessions).toHaveBeenLastCalledWith("omp", "default");
    cleanup();

    // A configured custom adapter is not a host-owned one, so it never imports.
    renderImport("", [{ ...OMP, kind: "custom" }]);
    await Promise.resolve();
    expect(screen.queryByText("Import session")).toBeNull();
  });

  it("is not offered without an installed ACP adapter", async () => {
    renderImport("", [{ ...CLAUDE, acp_installed: false }]);
    await Promise.resolve();
    expect(screen.queryByText("Import session")).toBeNull();
    expect(screen.queryByLabelText("Agent to import from")).toBeNull();
  });

  it("preselects claude, else the first agent, and remembers the last pick", async () => {
    renderImport("", [PI, CLAUDE]);
    await screen.findByText("Fix the spinner bug");
    expect(agentSelect().value).toBe("claude");
    expect(listImportableSessions).toHaveBeenLastCalledWith("claude", "default");

    fireEvent.change(agentSelect(), { target: { value: "pi" } });
    await waitFor(() => expect(listImportableSessions).toHaveBeenLastCalledWith("pi", "default"));
    cleanup();

    renderImport("", [PI, CLAUDE]);
    await screen.findByText("Fix the spinner bug");
    expect(agentSelect().value).toBe("pi");
    cleanup();

    localStorage.clear();
    renderImport("", [PI]);
    await screen.findByText("Fix the spinner bug");
    expect(agentSelect().value).toBe("pi");
  });

  it("lists from the selected profile and relists when it changes", async () => {
    const { rerender } = renderStep({ profile: "work" }, { initialTab: "import", agents: [CLAUDE] });
    await screen.findByText("Fix the spinner bug");
    expect(listImportableSessions).toHaveBeenLastCalledWith("claude", "work");
    rerender({ profile: "home" });
    await waitFor(() => expect(listImportableSessions).toHaveBeenLastCalledWith("claude", "home"));
  });

  it("uses the acknowledged served profile while the form keeps Server default implicit", async () => {
    const { onChange } = renderStep({}, { profile: "served", initialTab: "import", agents: [PI] });
    fireEvent.click(await row("Fix the spinner bug"));
    expect(listImportableSessions).toHaveBeenLastCalledWith("pi", "served");
    expect(fetchProjects).toHaveBeenLastCalledWith({ profile: "served" });
    expect(onChange).not.toHaveBeenCalledWith("profile", expect.anything());
    expect(onChange).toHaveBeenCalledWith("tool", "pi");
  });

  it("does not list native sessions while Server default is unresolved", async () => {
    renderStep({}, { profile: undefined, initialTab: "import", agents: [CLAUDE] });
    await screen.findByText("Resolve the server profile or select a profile to import a session.");
    expect(listImportableSessions).not.toHaveBeenCalled();
    expect(fetchProjects).not.toHaveBeenCalled();
  });

  it("reports partial returned counts independently of visible rows and only for truncated results", async () => {
    for (const sessions of [SESSIONS, []]) {
      for (const truncated of [true, false]) {
        listed(sessions, truncated);
        await act(async () => {
          renderImport();
        });
        const notice = screen.queryByRole("status");
        if (truncated) {
          expect(notice).not.toBeNull();
          expect(notice!.textContent).toMatch(/partial/i);
          expect(notice!.textContent).toMatch(/more sessions/i);
          expect(notice!.textContent?.match(/\d+/g)).toEqual([String(sessions.length)]);
          if (sessions.length > 0) {
            fireEvent.click(screen.getByLabelText("Show sessions with missing directories"));
            await row("Old work");
            expect(notice!.textContent?.match(/\d+/g)).toEqual(["2"]);
            fireEvent.change(screen.getByLabelText("Filter sessions"), {
              target: { value: "zzznomatch" },
            });
            expect(screen.getByRole("list", { name: "Importable sessions" }).querySelectorAll("button")).toHaveLength(
              0,
            );
            expect(notice!.textContent?.match(/\d+/g)).toEqual(["2"]);
          } else {
            expect(screen.queryByText(/no existing .+ sessions found/i)).toBeNull();
          }
        } else {
          expect(notice).toBeNull();
        }
        cleanup();
      }
    }
  });

  it("asks before importing a recent session or one with unknown activity", async () => {
    const recent = new Date(Date.now() - 60_000).toISOString();
    listed([
      {
        session_id: "recent",
        cwd: "/p",
        title: "Recent work",
        updated_at: recent,
        cwd_exists: true,
      },
      {
        session_id: "unknown",
        cwd: "/p",
        title: "Unknown work",
        updated_at: null,
        cwd_exists: true,
      },
    ]);
    const confirm = vi.spyOn(window, "confirm");
    for (const title of ["Recent work", "Unknown work"]) {
      cleanup();
      const { onChange } = renderImport();
      confirm.mockReturnValueOnce(false);
      fireEvent.click(await row(title));
      expect(onChange).not.toHaveBeenCalled();
      confirm.mockReturnValueOnce(true);
      fireEvent.click(await row(title));
      expect(Object.fromEntries(onChange.mock.calls)).toMatchObject({ path: "/p" });
    }
    expect(confirm.mock.calls.map(([message]) => message)).toEqual([
      expect.stringMatching(/^This session may still be open elsewhere\. /),
      expect.stringMatching(/^This session may still be open elsewhere\. /),
      expect.stringMatching(/^This session's last activity is unknown\. /),
      expect.stringMatching(/^This session's last activity is unknown\. /),
    ]);
  });
});
