import { useCallback, useEffect, useRef, useState, type Ref } from "react";
import { browseFilesystem, getHomePath } from "../lib/api";
import { safeGetItem, safeSetItem } from "../lib/safeStorage";
import type { DirEntry } from "../lib/types";

const LAST_DIR_KEY = "aoe-last-browse-dir";
const BROWSE_PAGE_SIZE = 100;
// While Home is pending, display changes can reuse the same lookup.
type BrowseTarget = string | Promise<string | null>;

interface Props {
  initialPath?: string;
  onSelect: (path: string) => void;
  inputRef?: Ref<HTMLInputElement>;
}

export function DirectoryBrowser({ initialPath, onSelect, inputRef }: Props) {
  const [currentPath, setCurrentPath] = useState(initialPath || "");
  const [entries, setEntries] = useState<DirEntry[]>([]);
  const [hasMore, setHasMore] = useState(false);
  const [entryLimit, setEntryLimit] = useState(BROWSE_PAGE_SIZE);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [filter, setFilter] = useState("");
  const [showHidden, setShowHidden] = useState(false);
  const initialized = useRef(false);
  const loadSeq = useRef(0);
  // Retain a failed target for Retry; the visible path only moves on success.
  const requestedTarget = useRef<BrowseTarget>("");
  const homeLookupResolved = useRef(false);
  const requestedFilter = useRef("");
  // Debounced callbacks can run before React commits the successful path.
  const listedPath = useRef(initialPath || "");
  const filterDebounceHandle = useRef<number | null>(null);

  const clearFilterDebounce = useCallback(() => {
    if (filterDebounceHandle.current == null) return;
    window.clearTimeout(filterDebounceHandle.current);
    filterDebounceHandle.current = null;
  }, []);

  const loadPath = useCallback(
    async (
      target: BrowseTarget,
      limit: number,
      options: { filter?: string; resetFilter?: boolean; showHidden?: boolean } = {},
    ): Promise<boolean> => {
      const seq = loadSeq.current + 1;
      loadSeq.current = seq;
      requestedTarget.current = target;
      homeLookupResolved.current = false;
      requestedFilter.current = options.filter ?? "";
      setLoading(true);
      setError(null);
      if (options.resetFilter) {
        clearFilterDebounce();
        setFilter("");
      }
      try {
        const path = typeof target === "string" ? target : await target;
        if (seq !== loadSeq.current) return false;
        if (!path) {
          setError("Couldn't find your home folder. Press Retry to try again.");
          return false;
        }
        homeLookupResolved.current = typeof target !== "string";
        const resp = await browseFilesystem(path, limit, options.filter, options.showHidden ?? showHidden);
        if (seq !== loadSeq.current) return false;
        if (!resp.ok) {
          setError("Can't access this folder. It may not exist or is outside the home directory.");
          return false;
        }
        // Success: update state even if empty (empty dir is valid)
        setEntries(resp.entries);
        setHasMore(resp.has_more);
        setEntryLimit(limit);
        listedPath.current = path;
        requestedTarget.current = path;
        setCurrentPath(path);
        return true;
      } catch {
        if (seq === loadSeq.current) {
          setError("Can't access this folder. It may not exist or is outside the home directory.");
        }
        return false;
      } finally {
        if (seq === loadSeq.current) setLoading(false);
      }
    },
    [clearFilterDebounce, showHidden],
  );

  const navigate = useCallback(
    (target: BrowseTarget): Promise<boolean> => loadPath(target, BROWSE_PAGE_SIZE, { resetFilter: true }),
    [loadPath],
  );

  const displayTarget = useCallback(() => {
    const target = requestedTarget.current;
    return typeof target === "string" ? listedPath.current : target;
  }, []);

  // A toggle is a discrete action, unlike typing, so it reloads immediately instead of waiting out the filter
  // debounce.
  const toggleHidden = useCallback(() => {
    const next = !showHidden;
    setShowHidden(next);
    clearFilterDebounce();
    void loadPath(displayTarget(), BROWSE_PAGE_SIZE, { filter: filter.trim(), showHidden: next });
  }, [clearFilterDebounce, displayTarget, filter, loadPath, showHidden]);

  const loadMore = useCallback(() => {
    if (loading) return;
    clearFilterDebounce();
    void loadPath(currentPath, entryLimit + BROWSE_PAGE_SIZE, {
      filter: filter.trim(),
    });
  }, [clearFilterDebounce, currentPath, entryLimit, filter, loadPath, loading]);

  useEffect(() => {
    const nextFilter = filter.trim();
    if (nextFilter === requestedFilter.current) return;
    clearFilterDebounce();
    filterDebounceHandle.current = window.setTimeout(() => {
      filterDebounceHandle.current = null;
      const target = displayTarget();
      if (!target || nextFilter === requestedFilter.current) return;
      void loadPath(target, BROWSE_PAGE_SIZE, { filter: nextFilter });
    }, 150);
    return clearFilterDebounce;
    // Rearm a filter that expired before the first path was available.
  }, [clearFilterDebounce, currentPath, displayTarget, filter, loadPath]);

  // Discover and navigate to a starting dir on mount.
  // Priority: explicit initialPath -> last-used dir from localStorage -> home -> root.
  useEffect(() => {
    if (initialized.current) return;
    initialized.current = true;

    queueMicrotask(async () => {
      if (loadSeq.current !== 0) return;
      for (const path of [initialPath, safeGetItem(LAST_DIR_KEY)]) {
        if (!path) continue;
        const attempt = navigate(path);
        const seq: number = loadSeq.current;
        // A superseded startup request must not start another navigation.
        if ((await attempt) || seq !== loadSeq.current) return;
      }
      await navigate(getHomePath().then((path) => path || "/"));
    });
  }, []); // eslint-disable-line react-hooks/exhaustive-deps

  const pathSegments = currentPath.split("/").filter(Boolean);

  const goUp = () => {
    const parent = currentPath.split("/").slice(0, -1).join("/") || "/";
    navigate(parent);
  };

  const goToSegment = (index: number) => {
    const target = "/" + pathSegments.slice(0, index + 1).join("/");
    navigate(target);
  };

  const handleEntryClick = (entry: DirEntry) => {
    if (entry.is_git_repo) {
      // Save parent so reopening the picker lands one level up,
      // where this repo lives. Mirrors the TUI behavior.
      const parent = entry.path.split("/").slice(0, -1).join("/") || "/";
      safeSetItem(LAST_DIR_KEY, parent);
      onSelect(entry.path);
    } else {
      navigate(entry.path);
    }
  };

  // Breadcrumb truncation for mobile: show first + "..." + last 2
  const renderBreadcrumbs = () => {
    if (pathSegments.length <= 3) {
      return pathSegments.map((seg, i) => (
        <span key={i} className="flex items-center">
          <span className="text-text-dim mx-1">/</span>
          <button
            onClick={() => goToSegment(i)}
            className="text-text-secondary hover:text-text-primary cursor-pointer text-sm truncate max-w-[120px]"
          >
            {seg}
          </button>
        </span>
      ));
    }
    return (
      <>
        <span className="flex items-center">
          <span className="text-text-dim mx-1">/</span>
          <button
            onClick={() => goToSegment(0)}
            className="text-text-secondary hover:text-text-primary cursor-pointer text-sm"
          >
            {pathSegments[0]}
          </button>
        </span>
        <span className="text-text-dim mx-1">/...</span>
        {pathSegments.slice(-2).map((seg, i) => (
          <span key={i} className="flex items-center">
            <span className="text-text-dim mx-1">/</span>
            <button
              onClick={() => goToSegment(pathSegments.length - 2 + i)}
              className="text-text-secondary hover:text-text-primary cursor-pointer text-sm truncate max-w-[120px]"
            >
              {seg}
            </button>
          </span>
        ))}
      </>
    );
  };

  return (
    <div>
      {/* Breadcrumbs */}
      <nav aria-label="Directory path" className="flex items-center flex-wrap gap-0.5 mb-3 min-h-[28px]">
        <button
          onClick={() => void navigate(getHomePath())}
          className="text-text-dim hover:text-text-secondary cursor-pointer text-sm"
          title="Go to home"
        >
          ~
        </button>
        {renderBreadcrumbs()}
      </nav>

      {/* Search/filter */}
      <div className="mb-3">
        <input
          ref={inputRef}
          type="text"
          value={filter}
          onChange={(e) => setFilter(e.target.value)}
          placeholder="Type to filter..."
          className="w-full bg-surface-900 border border-surface-700 rounded-md px-3 py-2 text-sm font-mono text-text-primary placeholder:text-text-dim focus:border-brand-600 focus:outline-none"
        />
        <label className="mt-2 inline-flex items-center gap-2 text-meta text-text-secondary cursor-pointer hover:text-text-primary">
          <input
            type="checkbox"
            checked={showHidden}
            onChange={toggleHidden}
            disabled={!currentPath}
            className="accent-brand-600 cursor-pointer disabled:cursor-not-allowed disabled:opacity-50"
          />
          Show hidden folders
        </label>
      </div>

      {/* Directory listing */}
      <div
        className="border border-surface-700 rounded-lg overflow-y-auto max-h-[50vh]"
        role="listbox"
        aria-label="Directories"
      >
        {loading ? (
          // Skeleton loading rows
          <div className="animate-pulse">
            {[...Array(5)].map((_, i) => (
              <div key={i} className="flex items-center px-3 h-[44px] border-b border-surface-800 last:border-0">
                <div className="w-5 h-5 bg-surface-700 rounded mr-3" />
                <div className="h-4 bg-surface-700 rounded w-1/2" />
              </div>
            ))}
          </div>
        ) : error ? (
          <div className="px-4 py-6 text-center">
            <p className="text-sm text-status-error mb-3">{error}</p>
            <button
              onClick={() => {
                const target = requestedTarget.current;
                if (typeof target === "string") {
                  void navigate(target);
                } else {
                  clearFilterDebounce();
                  // If only the listing failed, reuse the lookup (including the startup fallback).
                  void loadPath(homeLookupResolved.current ? target : getHomePath(), BROWSE_PAGE_SIZE, {
                    filter: filter.trim(),
                  });
                }
              }}
              className="text-sm text-brand-600 hover:text-brand-500 cursor-pointer"
            >
              Retry
            </button>
          </div>
        ) : (
          <>
            {/* Parent directory link */}
            {pathSegments.length > 1 && (
              <button
                onClick={goUp}
                className="flex items-center w-full px-3 h-[44px] text-left hover:bg-surface-700/50 cursor-pointer transition-colors border-b border-surface-800 text-text-secondary"
                role="option"
              >
                <span className="w-5 mr-3 text-center">..</span>
                <span className="text-sm">(parent directory)</span>
              </button>
            )}

            {/* Empty state */}
            {entries.length === 0 && (
              <div className="px-4 py-6 text-center">
                <p className="text-sm text-text-secondary">
                  {filter
                    ? "No folders match your filter"
                    : showHidden
                      ? "No subfolders here"
                      : "No visible subfolders here"}
                </p>
                {!filter && !showHidden && (
                  <p className="text-meta text-text-secondary mt-1">Hidden folders (starting with .) are not shown</p>
                )}
              </div>
            )}

            {/* Directory entries */}
            {entries.map((entry) => (
              <button
                key={entry.path}
                onClick={() => handleEntryClick(entry)}
                className="flex items-center w-full px-3 h-[44px] text-left hover:bg-surface-700/50 cursor-pointer transition-colors border-b border-surface-800 last:border-0"
                role="option"
              >
                <span className="w-5 mr-3 text-center text-text-dim">
                  {entry.is_git_repo ? (
                    <svg className="w-4 h-4 inline text-accent-600" viewBox="0 0 16 16" fill="currentColor">
                      <path d="M15.698 7.287 8.712.302a1.03 1.03 0 0 0-1.457 0l-1.45 1.45 1.84 1.84a1.223 1.223 0 0 1 1.55 1.56l1.773 1.774a1.224 1.224 0 1 1-.733.693L8.535 5.918v4.27a1.229 1.229 0 1 1-1.008-.036V5.847a1.224 1.224 0 0 1-.664-1.608L5.045 2.422l-4.743 4.743a1.03 1.03 0 0 0 0 1.457l6.986 6.986a1.03 1.03 0 0 0 1.457 0l6.953-6.953a1.031 1.031 0 0 0 0-1.457" />
                    </svg>
                  ) : (
                    <svg className="w-4 h-4 inline text-text-dim" viewBox="0 0 20 20" fill="currentColor">
                      <path d="M2 6a2 2 0 0 1 2-2h5l2 2h5a2 2 0 0 1 2 2v6a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V6z" />
                    </svg>
                  )}
                </span>
                <span
                  className={`text-sm font-mono truncate ${entry.is_git_repo ? "text-text-primary font-medium" : "text-text-secondary"}`}
                >
                  {entry.name}
                </span>
                {entry.is_git_repo && (
                  <span className="ml-auto text-[10px] md:text-meta font-mono uppercase tracking-wider text-accent-600 bg-accent-600/10 px-1.5 py-0.5 rounded">
                    repo
                  </span>
                )}
              </button>
            ))}

            {hasMore && (
              <div className="px-3 py-3 text-center border-t border-surface-800">
                <p className="text-meta text-text-secondary mb-2">Showing first {entries.length} entries.</p>
                <button
                  type="button"
                  onClick={loadMore}
                  disabled={loading}
                  className="h-8 px-3 text-xs md:text-meta font-sans text-text-secondary border border-surface-700 rounded-md hover:bg-surface-700/40 disabled:opacity-50 disabled:cursor-not-allowed cursor-pointer"
                >
                  Load {BROWSE_PAGE_SIZE} more
                </button>
              </div>
            )}
          </>
        )}
      </div>

      {/* Use the current folder as the working directory, even when it is not itself a git repo. */}
      <div className="mt-3 flex items-center justify-between gap-3">
        <span className="font-mono text-xs md:text-meta text-text-secondary truncate min-w-0" title={currentPath}>
          {currentPath || "…"}
        </span>
        <button
          type="button"
          onClick={() => {
            if (!currentPath) return;
            safeSetItem(LAST_DIR_KEY, currentPath);
            onSelect(currentPath);
          }}
          disabled={!currentPath || loading}
          className="shrink-0 h-8 px-3 text-xs md:text-meta font-sans text-text-secondary border border-surface-700 rounded-md hover:bg-surface-700/40 disabled:opacity-50 disabled:cursor-not-allowed cursor-pointer"
        >
          Use this folder
        </button>
      </div>
    </div>
  );
}
