import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { RepoBase, RichDiffFile } from "../../lib/types";
import { sessionDiffRawFileUrl } from "../../lib/api";
import { buildDiffTree } from "../../lib/diffTree";
import { useWebSettings } from "../../hooks/useWebSettings";
import { BasePicker } from "./BasePicker";
import { DiffScopePicker } from "./DiffScopePicker";
import { useDiffScopeContext } from "../../lib/diffScope";
import { FileContextMenu, type PathMenuState } from "./FileContextMenu";
import { Chevron, FlatList, LineCounts, TreeView } from "./DiffFileRows";
import { Centered } from "./viewerChrome";
import { CAPTION_INLINE } from "../../lib/surfaces";

interface Props {
  files: RichDiffFile[];
  /** One entry per repo whose diff was computed. */
  perRepoBases: RepoBase[];
  warning: string | null;
  selectedPath: string | null;
  selectedRepoName: string | undefined;
  loading: boolean;
  onSelectFile: (path: string, repoName?: string) => void;
  /** With `repoPath`, enables the base-branch picker. */
  sessionId?: string | null;
  repoPath?: string | null;
  baseBranchOverride?: string | null;
  /** Called after the base changes so the parent refetches the diff. */
  onBaseBranchChanged?: () => void;
}

type ViewMode = "flat" | "tree";

function toggleIn(set: Set<string>, key: string): Set<string> {
  const next = new Set(set);
  if (next.has(key)) next.delete(key);
  else next.add(key);
  return next;
}

const sum = (files: RichDiffFile[], key: "additions" | "deletions") => files.reduce((n, f) => n + f[key], 0);

const CHIP = "font-mono text-[10px] md:text-meta px-1.5 py-px rounded bg-surface-800 text-text-muted";

export function DiffFileList({
  files,
  perRepoBases,
  warning,
  selectedPath,
  selectedRepoName,
  loading,
  onSelectFile,
  sessionId,
  repoPath,
  baseBranchOverride,
  onBaseBranchChanged,
}: Props) {
  // The base branch only applies to the Branch comparison.
  const { scope } = useDiffScopeContext();
  const isMultiRepo = perRepoBases.length > 1;
  // A one-repo workspace's session path is the workspace dir, not its repo.
  const workspaceRepo = !isMultiRepo && perRepoBases[0]?.repo_name ? perRepoBases[0] : undefined;
  const singleBaseBranch = perRepoBases[0]?.base_branch ?? "main";
  const outsideRepository = !isMultiRepo && Boolean(perRepoBases[0]?.outside_repository);
  const [collapsedRepos, setCollapsedRepos] = useState<Set<string>>(() => new Set());
  const { settings, update } = useWebSettings();
  const viewMode = settings.diffViewMode;
  const [collapsedDirs, setCollapsedDirs] = useState<Set<string>>(() => new Set(settings.collapsedDiffDirs));
  const [focusedIndex, setFocusedIndex] = useState(-1);
  const [pathMenu, setPathMenu] = useState<PathMenuState | null>(null);
  const listRef = useRef<HTMLDivElement>(null);

  const treeNodes = useMemo(() => buildDiffTree(files, collapsedDirs), [files, collapsedDirs]);

  useEffect(() => {
    update({ collapsedDiffDirs: [...collapsedDirs] });
  }, [collapsedDirs, update]);

  const toggleDir = useCallback((dirPath: string) => setCollapsedDirs((prev) => toggleIn(prev, dirPath)), []);

  const itemCount = viewMode === "tree" ? treeNodes.length : files.length;
  const clampedFocusedIndex = focusedIndex >= itemCount ? -1 : focusedIndex;

  const moveFocus = (step: 1 | -1) =>
    setFocusedIndex((prev) => {
      const next = step > 0 ? (prev < itemCount - 1 ? prev + 1 : prev) : prev > 0 ? prev - 1 : 0;
      listRef.current?.querySelector(`[data-index="${next}"]`)?.scrollIntoView({ block: "nearest" });
      return next;
    });

  const handleKeyDown = (e: React.KeyboardEvent) => {
    if (itemCount === 0) return;
    const node = viewMode === "tree" ? treeNodes[clampedFocusedIndex] : undefined;
    switch (e.key) {
      case "ArrowDown":
      case "ArrowUp":
        e.preventDefault();
        moveFocus(e.key === "ArrowDown" ? 1 : -1);
        break;
      case "ArrowRight":
      case "ArrowLeft":
        // Right expands a collapsed dir, Left collapses an open one.
        if (node?.kind === "dir" && node.collapsed === (e.key === "ArrowRight")) {
          e.preventDefault();
          toggleDir(node.path);
        }
        break;
      case "Enter":
      case " ": {
        e.preventDefault();
        if (clampedFocusedIndex < 0) break;
        const flatFile = viewMode === "tree" ? undefined : files[clampedFocusedIndex];
        if (node?.kind === "dir") toggleDir(node.path);
        else if (node?.kind === "file") onSelectFile(node.file.path, node.file.repo_name);
        else if (flatFile) onSelectFile(flatFile.path, flatFile.repo_name);
        break;
      }
    }
  };

  const handleContextMenu = useCallback(
    (e: React.MouseEvent) => {
      const row = (e.target as HTMLElement).closest<HTMLElement>("[data-path]");
      const path = row?.getAttribute("data-path");
      if (!row || !path) return; // Not on a row: keep the native menu.
      e.preventDefault();
      // Only file rows carry a repo, since workspace repos can share a path.
      const repo = row.getAttribute("data-repo");
      const file = repo === null ? undefined : files.find((f) => f.path === path && (f.repo_name ?? "") === repo);
      const open =
        file && sessionId
          ? { url: sessionDiffRawFileUrl(sessionId, file.path, file.repo_name), disabled: file.status === "deleted" }
          : undefined;
      setPathMenu({ x: e.clientX, y: e.clientY, path, open });
    },
    [files, sessionId],
  );
  const closePathMenu = useCallback(() => setPathMenu(null), []);

  const listProps = { selectedPath, selectedRepoName, onSelectFile };

  let body;
  if (loading && files.length === 0) {
    body = <Centered className="h-full text-text-secondary">Loading files...</Centered>;
  } else if (isMultiRepo) {
    body = perRepoBases.map((repo) => (
      <RepoGroup
        key={repo.repo_name || "_default"}
        repo={repo}
        files={files.filter((f) => (f.repo_name ?? "") === (repo.repo_name ?? ""))}
        collapsed={collapsedRepos.has(repo.repo_name ?? "")}
        onToggle={() => setCollapsedRepos((prev) => toggleIn(prev, repo.repo_name ?? ""))}
        viewMode={viewMode}
        collapsedDirs={collapsedDirs}
        onToggleDir={toggleDir}
        sessionId={sessionId}
        onBaseBranchChanged={onBaseBranchChanged}
        {...listProps}
      />
    ));
  } else if (files.length === 0) {
    // Naming the base makes a clean tree read as checked, not broken.
    body = (
      <Centered className="h-full text-text-secondary">
        No changes vs <span className="font-mono ml-1">{singleBaseBranch}</span>
      </Centered>
    );
  } else if (viewMode === "tree") {
    body = (
      <TreeView
        nodes={treeNodes}
        onToggleDir={toggleDir}
        focusedIndex={clampedFocusedIndex}
        onFocusIndex={setFocusedIndex}
        {...listProps}
      />
    );
  } else {
    body = <FlatList files={files} focusedIndex={clampedFocusedIndex} onFocusIndex={setFocusedIndex} {...listProps} />;
  }

  if (outsideRepository) {
    return (
      <Centered className="h-full flex-col bg-surface-900 text-text-secondary">
        <p className="font-medium text-text-secondary">No diff</p>
        <p className="mt-1">
          The working directory (<span className="font-mono break-all">{perRepoBases[0]?.repo_path}</span>) isn't a git
          repository, so there's nothing to compare.
        </p>
      </Centered>
    );
  }

  return (
    <div className="flex flex-col h-full bg-surface-900 overflow-hidden" onContextMenu={handleContextMenu}>
      <FileContextMenu menu={pathMenu} onClose={closePathMenu} />
      <div className="px-3 py-2 border-b border-surface-700/50 shrink-0">
        <div className="flex items-center gap-2 flex-wrap">
          <span className={CAPTION_INLINE}>Changes</span>
          <DiffScopePicker />
          {scope !== "branch" ? null : isMultiRepo ? (
            <span className={CHIP}>{perRepoBases.length} repos</span>
          ) : sessionId && repoPath ? (
            <BasePicker
              sessionId={sessionId}
              repoPath={workspaceRepo?.repo_path ?? repoPath}
              repoName={workspaceRepo?.repo_name}
              currentBase={singleBaseBranch}
              hasOverride={Boolean(workspaceRepo ? workspaceRepo.base_override : baseBranchOverride)}
              onChanged={onBaseBranchChanged}
            />
          ) : (
            <span className={CHIP}>vs {singleBaseBranch}</span>
          )}
          {files.length > 0 && (
            <>
              <span className="font-mono text-[11px] md:text-meta text-text-muted">
                {files.length} file{files.length !== 1 ? "s" : ""}
              </span>
              <span className="font-mono text-[11px] md:text-meta">
                <span className="text-status-running">+{sum(files, "additions")}</span>{" "}
                <span className="text-status-error">-{sum(files, "deletions")}</span>
              </span>
              <button
                onClick={() => {
                  update({ diffViewMode: viewMode === "flat" ? "tree" : "flat" });
                  setFocusedIndex(-1);
                }}
                className="ml-auto shrink-0 p-1 max-md:p-3 rounded-md text-text-dim hover:text-text-secondary hover:bg-surface-700/50 transition-colors cursor-pointer"
                title={viewMode === "flat" ? "Switch to tree view" : "Switch to flat list"}
              >
                <svg className="w-3.5 h-3.5" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.5">
                  <path
                    d={
                      viewMode === "flat"
                        ? "M2 3h12M5 7h9M5 11h9M2 7l1.5 1L2 9M2 11l1.5 1L2 13"
                        : "M2 3h12M2 7h12M2 11h12"
                    }
                  />
                </svg>
              </button>
            </>
          )}
        </div>
        {warning && <p className="text-[12px] md:text-meta text-status-warning-text mt-1">{warning}</p>}
      </div>

      <div ref={listRef} className="flex-1 overflow-y-auto" tabIndex={0} onKeyDown={handleKeyDown}>
        {body}
      </div>
    </div>
  );
}

// NUL cannot occur in a path, so it safely namespaces repo dirs in the shared collapsed set.
const REPO_NS_SEP = "\u0000";

function RepoGroup({
  repo,
  files,
  collapsed,
  onToggle,
  viewMode,
  collapsedDirs,
  onToggleDir,
  sessionId,
  onBaseBranchChanged,
  ...listProps
}: {
  repo: RepoBase;
  files: RichDiffFile[];
  collapsed: boolean;
  onToggle: () => void;
  viewMode: ViewMode;
  collapsedDirs: Set<string>;
  onToggleDir: (dirPath: string) => void;
  sessionId?: string | null;
  onBaseBranchChanged?: () => void;
  selectedPath: string | null;
  selectedRepoName: string | undefined;
  onSelectFile: (path: string, repoName?: string) => void;
}) {
  const { scope } = useDiffScopeContext();
  const name = repo.repo_name ?? "";
  const ns = `${name}${REPO_NS_SEP}`;
  const localCollapsed = useMemo(
    () => new Set([...collapsedDirs].filter((k) => k.startsWith(ns)).map((k) => k.slice(ns.length))),
    [collapsedDirs, ns],
  );
  const treeNodes = useMemo(
    () => (viewMode === "tree" ? buildDiffTree(files, localCollapsed) : []),
    [viewMode, files, localCollapsed],
  );

  return (
    <div className="border-b border-surface-700/20 last:border-b-0">
      {/* A container, not one button, so the base picker is its own click target. */}
      <div className="w-full px-3 py-1.5 transition-colors flex items-center gap-1.5 bg-surface-850 hover:bg-surface-800 text-text-secondary">
        <button
          type="button"
          onClick={onToggle}
          aria-expanded={!collapsed}
          className="min-w-0 flex-1 text-left cursor-pointer flex items-center gap-1.5"
        >
          <Chevron collapsed={collapsed} />
          <span className="font-mono text-[12px] md:text-meta truncate">{repo.repo_name ?? "(default)"}</span>
        </button>
        {repo.base_branch === undefined ? (
          <span className="text-meta text-text-secondary">not a git repository</span>
        ) : scope !== "branch" ? null : sessionId ? (
          <BasePicker
            sessionId={sessionId}
            repoPath={repo.repo_path}
            repoName={repo.repo_name}
            currentBase={repo.base_branch}
            hasOverride={Boolean(repo.base_override)}
            onChanged={onBaseBranchChanged}
          />
        ) : (
          <span className="font-mono text-[10px] md:text-meta text-text-secondary">vs {repo.base_branch}</span>
        )}
        <span className="font-mono text-[11px] md:text-meta text-text-muted">{files.length}</span>
        <LineCounts additions={sum(files, "additions")} deletions={sum(files, "deletions")} />
      </div>
      {!collapsed && files.length === 0 && (
        <div className="px-3 py-2 text-meta text-text-secondary">No changes in this repo.</div>
      )}
      {!collapsed &&
        files.length > 0 &&
        (viewMode === "tree" ? (
          <TreeView
            nodes={treeNodes}
            onToggleDir={(p) => onToggleDir(`${ns}${p}`)}
            indentOffset={12}
            repoNameForSelect={name || undefined}
            {...listProps}
          />
        ) : (
          <FlatList files={files} indent="px-6" {...listProps} />
        ))}
    </div>
  );
}
