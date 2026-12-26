// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { DiffFileList } from "../DiffFileList";
import type { RepoBase, RichDiffFile } from "../../../lib/types";

const mock = vi.hoisted(() => ({
  fetchBranches: vi.fn(),
  setSessionDiffBase: vi.fn(),
  sessionDiffRawFileUrl: (id: string, path: string, repo?: string) => `${id}:${repo ?? ""}:${path}`,
}));
vi.mock("../../../lib/api", () => mock);
const openInNewTab = vi.hoisted(() => vi.fn());
vi.mock("../../../lib/openInNewTab", () => ({ openInNewTab }));

const file = (over: Partial<RichDiffFile> & { path: string }): RichDiffFile => ({
  old_path: null,
  status: "modified",
  additions: 1,
  deletions: 0,
  ...over,
});

function renderList(props: Partial<React.ComponentProps<typeof DiffFileList>> = {}) {
  const onSelectFile = vi.fn();
  const utils = render(
    <DiffFileList
      files={[]}
      perRepoBases={[{ base_branch: "main" }]}
      warning={null}
      selectedPath={null}
      selectedRepoName={undefined}
      loading={false}
      onSelectFile={onSelectFile}
      {...props}
    />,
  );
  return { onSelectFile, ...utils };
}

const setSettings = (s: object) => window.localStorage.setItem("aoe-web-settings", JSON.stringify(s));
const settings = () => JSON.parse(window.localStorage.getItem("aoe-web-settings") ?? "{}");
const row = (text: string) => screen.getByText(text).closest("button")!;
const expanded = (text: string) => row(text).getAttribute("aria-expanded");

beforeEach(() => {
  window.localStorage.clear();
  mock.fetchBranches.mockReset();
  mock.setSessionDiffBase.mockReset().mockResolvedValue({});
  openInNewTab.mockReset().mockResolvedValue({ ok: true });
  Element.prototype.scrollIntoView = vi.fn();
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  window.localStorage.clear();
});

describe("tree view", () => {
  const files = [file({ path: "src/app/foo.rs" }), file({ path: "src/app/bar.rs" }), file({ path: "top.rs" })];

  it("renders dirs and leaves, collapses with persistence, and selects leaves", () => {
    const { onSelectFile } = renderList({ files, selectedPath: "top.rs" });
    expect(expanded("src")).toBe("true");
    expect(row("top.rs").className).toContain("bg-surface-850");
    fireEvent.click(row("src"));
    expect(screen.queryByText("app")).toBeNull();
    expect(screen.queryByText("foo.rs")).toBeNull();
    expect(expanded("src")).toBe("false");
    expect(settings().collapsedDiffDirs).toContain("src");
    fireEvent.click(row("src"));
    expect(screen.getByText("foo.rs")).toBeTruthy();
    fireEvent.click(row("top.rs"));
    expect(onSelectFile).toHaveBeenCalledWith("top.rs", undefined);
  });

  it("opens a one-repo workspace's file with its repo from the keyboard too", () => {
    const { onSelectFile } = renderList({
      files: [file({ path: "src/a.rs", repo_name: "api" })],
      perRepoBases: [{ repo_name: "api", base_branch: "main", repo_path: "/ws/api" }],
    });
    const list = row("src").closest<HTMLElement>('[tabindex="0"]')!;
    fireEvent.keyDown(list, { key: "ArrowDown" });
    fireEvent.keyDown(list, { key: "ArrowDown" });
    fireEvent.keyDown(list, { key: "Enter" });
    expect(onSelectFile).toHaveBeenCalledWith("src/a.rs", "api");
  });
});

describe("open file", () => {
  const menuItems = () => screen.getAllByRole("menuitem").map((b) => b.textContent);

  it("opens a shared path from the repo whose row was right-clicked", () => {
    setSettings({ diffViewMode: "flat" });
    renderList({
      files: [file({ path: "same.txt", repo_name: "api" }), file({ path: "same.txt", repo_name: "web" })],
      perRepoBases: [
        { repo_name: "api", base_branch: "main" },
        { repo_name: "web", base_branch: "main" },
      ],
      sessionId: "s1",
    });
    fireEvent.contextMenu(screen.getAllByText("same.txt")[1]!);
    expect(menuItems()).toEqual(["Open file", "Copy relative path"]);
    fireEvent.click(screen.getByText("Open file"));
    expect(openInNewTab).toHaveBeenCalledWith("s1:web:same.txt", "same.txt");
  });
});

describe("multi-repo groups", () => {
  const perRepoBases: RepoBase[] = [
    { repo_name: "api", base_branch: "main", repo_path: "/ws/api" },
    { repo_name: "web", base_branch: "develop", repo_path: "/ws/web" },
    { repo_name: "empty", base_branch: "trunk", repo_path: "/ws/empty" },
  ];
  const files = [
    file({ path: "src/handler.rs", repo_name: "api", additions: 5, deletions: 1 }),
    file({ path: "index.ts", repo_name: "web" }),
  ];

  it("gives each repo a base picker scoped to its own worktree", async () => {
    mock.fetchBranches.mockResolvedValue([{ name: "epic/checkout", is_current: false }]);
    const onBaseBranchChanged = vi.fn();
    renderList({ files, perRepoBases, sessionId: "s1", onBaseBranchChanged });
    const pickers = screen.getAllByRole("button", { name: /Change diff base/ });
    expect(pickers).toHaveLength(3);
    fireEvent.click(pickers[1]!);
    await vi.waitFor(() => expect(mock.fetchBranches).toHaveBeenCalledWith("/ws/web", true));
    fireEvent.mouseDown(await screen.findByText("epic/checkout"));
    await vi.waitFor(() => expect(mock.setSessionDiffBase).toHaveBeenCalledWith("s1", "epic/checkout", "web"));
    expect(mock.setSessionDiffBase).toHaveBeenCalledTimes(1);
    await vi.waitFor(() => expect(onBaseBranchChanged).toHaveBeenCalled());
  });

  it("scopes a one-repo workspace's single picker to that repo's worktree and override", async () => {
    mock.fetchBranches.mockResolvedValue([]);
    renderList({
      perRepoBases: [{ repo_name: "api", base_branch: "develop", base_override: "develop", repo_path: "/ws/api" }],
      sessionId: "s1",
      repoPath: "/ws",
      baseBranchOverride: null,
    });
    expect(screen.queryByText(/repos$/)).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: /Change diff base/ }));
    await vi.waitFor(() => expect(mock.fetchBranches).toHaveBeenCalledWith("/ws/api", true));
    fireEvent.click(await screen.findByText(/Reset to auto-detected/));
    await vi.waitFor(() => expect(mock.setSessionDiffBase).toHaveBeenCalledWith("s1", null, "api"));
  });
});
