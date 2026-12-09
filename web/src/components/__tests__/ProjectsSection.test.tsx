// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";

import { ProjectsSection } from "../ProjectsSection";
import { SidebarCompactContext } from "../../lib/sidebarCompact";
import { MARK_MEANING, meaningText } from "../../lib/sidebarMarks";
import type { ProjectInfo, RepoGroup } from "../../lib/types";

afterEach(cleanup);

function emptyProject(repoPath: string, over: Partial<RepoGroup> = {}): RepoGroup {
  const name = repoPath.split("/").pop() ?? repoPath;
  const registration: ProjectInfo = { name, path: repoPath, scope: "global" };
  return {
    id: repoPath,
    repoPath,
    displayName: name,
    remoteOwner: null,
    workspaces: [],
    status: "idle",
    collapsed: false,
    registeredProjects: [registration],
    ...over,
  };
}

function renderSection(props: Partial<Parameters<typeof ProjectsSection>[0]> = {}) {
  const handlers = {
    onCreateSession: vi.fn(),
    onAddProject: vi.fn(),
    onEditProject: vi.fn(),
    onRemoveProject: vi.fn(),
  };
  render(
    <ProjectsSection projects={[emptyProject("/work/alpha")]} query="" offline={false} {...handlers} {...props} />,
  );
  return handlers;
}

function longPress(release: (row: HTMLElement) => void) {
  vi.useFakeTimers();
  try {
    renderSection();
    const row = screen.getByTestId("sidebar-project-row");
    fireEvent.touchStart(row, { touches: [{ clientX: 10, clientY: 10 }] });
    release(row);
    act(() => {
      vi.advanceTimersByTime(500);
    });
    return screen.queryByTestId("sidebar-project-context-menu");
  } finally {
    vi.useRealTimers();
    cleanup();
  }
}

describe("ProjectsSection", () => {
  it("renders the row with its base branch, adds a project, and starts a session", () => {
    const h = renderSection({
      projects: [
        emptyProject("/work/alpha", {
          registeredProjects: [{ name: "alpha", path: "/work/alpha", scope: "global", default_base_branch: "develop" }],
        }),
      ],
    });
    expect(screen.getByText("alpha")).toBeTruthy();
    expect(screen.getByText(/develop/)).toBeTruthy();
    fireEvent.click(screen.getByTestId("sidebar-projects-add"));
    expect(h.onAddProject).toHaveBeenCalled();
    fireEvent.click(screen.getByTitle("New session in alpha"));
    expect(h.onCreateSession).toHaveBeenCalledWith("/work/alpha");
  });

  it("explains the row's marker with the shared tooltip, not a native title", () => {
    const pinned: ProjectInfo = { name: "alpha", path: "/work/alpha", scope: "global", pinned: true };
    // (registrations, marker, meaning); a pinned Project is listed here when the grouping draws no ◆ header (#5065).
    const cases: [ProjectInfo[] | undefined, string, (typeof MARK_MEANING)[keyof typeof MARK_MEANING]][] = [
      [undefined, "◇", MARK_MEANING.project],
      [[pinned], "◆", MARK_MEANING.pinnedProject],
    ];
    for (const [registeredProjects, marker, meaning] of cases) {
      renderSection({
        projects: [emptyProject("/work/alpha", registeredProjects ? { registeredProjects } : {})],
      });
      const mark = screen.getByText(marker);
      expect(mark.hasAttribute("title"), marker).toBe(false);
      fireEvent.mouseEnter(mark.parentElement!);
      expect(screen.getByRole("tooltip").textContent, marker).toBe(meaningText(meaning));
      cleanup();
    }
  });

  it("hides add and disables create for read-only viewers", () => {
    const h = renderSection({ readOnly: true });
    expect(screen.queryByTestId("sidebar-projects-add")).toBeNull();
    expect(screen.getByTestId("sidebar-project-row").getAttribute("aria-keyshortcuts")).toBeNull();
    fireEvent.click(screen.getByTitle("New session in alpha"));
    expect(h.onCreateSession).not.toHaveBeenCalled();
  });

  it("opens the context menu on right-click and fires edit / remove", () => {
    const h = renderSection();
    // Its popup is not a menu (no menu role or arrow keys), so the row names its shortcut, as the group header does.
    expect(screen.getByTestId("sidebar-project-row").getAttribute("aria-haspopup")).toBeNull();
    expect(screen.getByTestId("sidebar-project-row").getAttribute("aria-keyshortcuts")).toBe("Shift+F10");
    fireEvent.contextMenu(screen.getByTestId("sidebar-project-row"));
    fireEvent.click(screen.getByTestId("sidebar-project-context-menu-edit"));
    expect(h.onEditProject).toHaveBeenCalledWith(expect.objectContaining({ path: "/work/alpha" }));

    fireEvent.keyDown(screen.getByTestId("sidebar-project-row"), { key: "F10", shiftKey: true });
    fireEvent.click(screen.getByTestId("sidebar-project-context-menu-remove"));
    expect(h.onRemoveProject).toHaveBeenCalledWith(expect.objectContaining({ repoPath: "/work/alpha" }));
  });

  it("opens the context menu on a long-press unless the gesture ends or moves first", () => {
    expect(longPress(() => {})).not.toBeNull();
    // Well past LONG_PRESS_SLOP_PX (8px): a deliberate drag, not a jittery hold.
    expect(longPress((row) => fireEvent.touchMove(row, { touches: [{ clientX: 100, clientY: 100 }] }))).toBeNull();
    expect(longPress((row) => fireEvent.touchEnd(row, { touches: [] }))).toBeNull();
    expect(longPress((row) => fireEvent.touchCancel(row))).toBeNull();
  });

  it("caps the context menu with the dynamic viewport so its tail scrolls on iOS (#2870)", () => {
    renderSection();
    fireEvent.contextMenu(screen.getByTestId("sidebar-project-row"));
    const menu = screen.getByTestId("sidebar-project-context-menu");
    // `100vh` overshoots iOS Safari's visible viewport (dynamic toolbar), so the menu would never exceed its own
    // max-height and overflow-y-auto would never engage.
    expect(menu.style.maxHeight).toContain("dvh");
    expect(menu.className).toContain("overflow-y-auto");
  });

  it("names what it lists, counts the rows only while folded, and stays short in the rail", () => {
    const spans = () =>
      Array.from(screen.getByTestId("sidebar-projects-toggle").querySelectorAll("span"), (span) => span.textContent);
    for (const paths of [["/work/alpha"], ["/work/alpha", "/work/beta"]]) {
      renderSection({ projects: paths.map((p) => emptyProject(p)) });
      expect(spans()).toEqual(["Projects, no sessions"]);
      expect(screen.queryAllByTestId("sidebar-project-row")).toHaveLength(paths.length);
      fireEvent.click(screen.getByTestId("sidebar-projects-toggle"));
      expect(spans()).toEqual(["Projects, no sessions", `(${paths.length})`]);
      expect(screen.queryAllByTestId("sidebar-project-row")).toHaveLength(0);
      cleanup();
      localStorage.clear();
    }
    render(
      <SidebarCompactContext.Provider value={true}>
        <ProjectsSection
          projects={[emptyProject("/work/alpha")]}
          query=""
          offline={false}
          onCreateSession={vi.fn()}
          onAddProject={vi.fn()}
          onEditProject={vi.fn()}
          onRemoveProject={vi.fn()}
        />
      </SidebarCompactContext.Provider>,
    );
    const label = screen.getByTestId("sidebar-projects-toggle").querySelector("span[title]")!;
    expect([label.textContent, label.getAttribute("title")]).toEqual(["Projects", "Projects, no sessions"]);
  });

  // #5065: a grouping without repository headers lists every Project, so the label drops "no sessions".
  it("labels the section by whether the grouping draws repository headers; compact stays Projects", () => {
    // (draws repository headers, compact, label, title)
    const cases: [boolean, boolean, string, string][] = [
      [true, false, "Projects, no sessions", "Projects, no sessions"],
      [false, false, "Projects", "Projects"],
      [true, true, "Projects", "Projects, no sessions"],
      [false, true, "Projects", "Projects"],
    ];
    for (const [drawsRepoHeaders, compact, text, title] of cases) {
      render(
        <SidebarCompactContext.Provider value={compact}>
          <ProjectsSection
            projects={[emptyProject("/work/alpha")]}
            query=""
            offline={false}
            drawsRepoHeaders={drawsRepoHeaders}
            onCreateSession={vi.fn()}
            onAddProject={vi.fn()}
            onEditProject={vi.fn()}
            onRemoveProject={vi.fn()}
          />
        </SidebarCompactContext.Provider>,
      );
      const label = screen.getByTestId("sidebar-projects-toggle").querySelector("span[title]")!;
      expect([label.textContent, label.getAttribute("title")], `${drawsRepoHeaders} ${compact}`).toEqual([text, title]);
      cleanup();
    }
  });

  it("renders nothing without registered Projects, even where it could add one", () => {
    for (const readOnly of [false, true]) {
      renderSection({ projects: [], readOnly });
      expect(screen.queryByTestId("sidebar-projects-section"), String(readOnly)).toBeNull();
      cleanup();
    }
  });

  it("drops the header once it lists nothing: every Project shown above, or none the filter matches", () => {
    for (const [projects, query] of [
      [[], ""],
      [[emptyProject("/work/web-shop")], "alpha"],
    ] as [RepoGroup[], string][]) {
      renderSection({ projects, query });
      expect(screen.queryByTestId("sidebar-projects-section"), query).toBeNull();
      cleanup();
    }
  });
});
