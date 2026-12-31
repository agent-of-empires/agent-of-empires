// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";

import { ProjectsSection } from "../ProjectsSection";
import type { ProjectInfo, RepoGroup } from "../../lib/types";

const OPEN = "aoe-projects-section-expanded";

beforeEach(() => localStorage.setItem(OPEN, "true"));
afterEach(() => {
  cleanup();
  localStorage.clear();
});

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

describe("ProjectsSection", () => {
  it("starts closed with a count, and a filter opens it without storing that", () => {
    localStorage.clear();
    renderSection();
    const toggle = screen.getByTestId("sidebar-projects-toggle");
    expect(toggle.textContent).toContain("(1)");
    expect(screen.queryByTestId("sidebar-project-row")).toBeNull();
    cleanup();

    renderSection({ query: "alp" });
    fireEvent.click(screen.getByTestId("sidebar-projects-toggle"));
    expect(screen.getByTestId("sidebar-project-row")).toBeTruthy();
    expect(localStorage.getItem(OPEN)).toBeNull();
  });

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
});
