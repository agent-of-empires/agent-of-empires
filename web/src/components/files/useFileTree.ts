import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { listSessionDir, type DirEntry, type DirListing } from "../../lib/api";
import { isWithin } from "../../lib/treePath";

/** A listing with the time its request started. */
type Folder = (DirListing & { at: number }) | "loading" | "error";

export interface TreeRow {
  path: string;
  name: string;
  kind: DirEntry["kind"];
  depth: number;
  expanded: boolean;
  /** Found only through the project index, whose names may be lossy: opened and copied, never changed. */
  unlisted?: boolean;
}

/** Expanded folders per session for this page load, so remounting the pane keeps the tree open. */
const expandedBySession = new Map<string, Set<string>>();

/** What a change made through the tree updates in it once the Daemon answered. */
interface TreeUpdates {
  load(path: string): void;
  relocate(from: string, to: string | null): void;
  refresh(): void;
}
/**
 * The mounted trees per session. A change can outlive the tree that started it, as when a sheet closes and
 * reopens, so its result goes to the trees mounted when it lands.
 */
const mountedTrees = new Map<string, Set<{ current: TreeUpdates }>>();

export const joinPath = (dir: string, name: string) => (dir ? `${dir}/${name}` : name);
/** Git data: the Daemon refuses changes to it, and the dashboard offers none. */
export const isGitPath = (path: string) => path.split("/").some((part) => part.toLowerCase() === ".git");
export const parentOf = (path: string) => path.slice(0, Math.max(path.lastIndexOf("/"), 0));

/** A session's project tree, loaded one folder at a time. */
export function useFileTree(sessionId: string) {
  const [folders, setFolders] = useState<Map<string, Folder>>(() => new Map());
  const [expanded, setExpanded] = useState<Set<string>>(() => new Set(expandedBySession.get(sessionId)));
  // Read at call time: an action that settles after an await must not restore folders opened or closed meanwhile.
  const openNow = useCallback(() => new Set(expandedBySession.get(sessionId)), [sessionId]);
  // The latest request per folder; an older response must not restore entries a newer one removed.
  // Numbers are never reused, so a folder recreated after a move or delete ignores its old requests.
  const requests = useRef(new Map<string, number>());
  const lastRequest = useRef(0);

  const saveExpanded = useCallback(
    (next: Set<string>) => {
      expandedBySession.set(sessionId, next);
      setExpanded(next);
    },
    [sessionId],
  );

  // Sets state only once the listing arrives; a folder with no entry yet reads as loading.
  const fetchFolder = useCallback(
    (path: string) => {
      const seq = ++lastRequest.current;
      requests.current.set(path, seq);
      const at = Date.now();
      void listSessionDir(sessionId, path).then((listing) => {
        if (requests.current.get(path) !== seq) return;
        // A full listing proves which subfolders are gone, so their cached listings must not feed the filter.
        const gone = (dir: string) =>
          !!listing &&
          !listing.truncated &&
          (path === "" ? dir !== "" : dir.startsWith(`${path}/`)) &&
          !listing.entries.some((e) => e.kind === "dir" && isWithin(joinPath(path, e.name), dir));
        for (const dir of [...requests.current.keys()]) if (gone(dir)) requests.current.delete(dir);
        // Like a delete through the tree: a folder recreated later comes back closed.
        const open = openNow();
        if ([...open].some(gone)) saveExpanded(new Set([...open].filter((dir) => !gone(dir))));
        setFolders((prev) => {
          const next = new Map([...prev].filter(([dir]) => !gone(dir)));
          return next.set(path, listing ? { ...listing, at } : "error");
        });
      });
    },
    [sessionId, openNow, saveExpanded],
  );

  const load = useCallback(
    (path: string) => {
      setFolders((prev) => {
        const folder = prev.get(path);
        return new Map(prev).set(path, folder === undefined || folder === "error" ? "loading" : folder);
      });
      fetchFolder(path);
    },
    [fetchFolder],
  );

  // Collapsed folders drop their listings, so neither they nor the filter show what changed since; expanding reloads them.
  const refresh = useCallback(() => {
    const open = openNow().add("");
    setFolders((prev) => new Map([...prev].filter(([path]) => open.has(path))));
    // A listing requested before the refresh would bring a dropped folder back.
    for (const path of [...requests.current.keys()]) if (!open.has(path)) requests.current.delete(path);
    for (const path of open) load(path);
  }, [openNow, load]);

  useEffect(() => {
    for (const path of ["", ...(expandedBySession.get(sessionId) ?? [])]) fetchFolder(path);
    // A listing landing after unmount must not close folders in the shared open set a newer pane relies on.
    const pending = requests.current;
    return () => pending.clear();
  }, [fetchFolder, sessionId]);

  // Opening reloads, so a folder the agent changed while it was closed is current; old rows stay until then.
  const setOpen = useCallback(
    (path: string, open: boolean) => {
      const next = openNow();
      if (open) next.add(path);
      else next.delete(path);
      saveExpanded(next);
      if (open) load(path);
    },
    [openNow, load, saveExpanded],
  );

  /** Opens `path` and every folder above it. */
  const reveal = useCallback(
    (path: string) => {
      const next = openNow();
      for (let dir = path; dir; dir = parentOf(dir)) {
        if (!next.has(dir)) load(dir);
        next.add(dir);
      }
      saveExpanded(next);
    },
    [openNow, load, saveExpanded],
  );

  /** After `from` moved to `to`, or was deleted (`to` null): drop its cached subtree and carry open folders along. */
  const relocate = useCallback(
    (from: string, to: string | null) => {
      setFolders((prev) => new Map([...prev].filter(([path]) => !isWithin(from, path))));
      // A listing still in flight there would bring the old entries back.
      for (const path of [...requests.current.keys()]) if (isWithin(from, path)) requests.current.delete(path);
      // Only into a folder this tree listed: through a link to a folder, they would be listed under the link's name.
      const carried = to !== null && (parentOf(to) === "" || folders.has(parentOf(to))) ? to : null;
      const next = new Set<string>();
      for (const path of openNow()) {
        if (!isWithin(from, path)) next.add(path);
        else if (carried !== null) next.add(carried + path.slice(from.length));
      }
      saveExpanded(next);
      if (carried !== null) for (const path of next) if (isWithin(carried, path)) load(path);
    },
    [openNow, load, saveExpanded, folders],
  );

  // A change reloads only the folders a tree listed or is listing: a typed path through a link to a folder would
  // list that folder under the link's name, which no draft is keyed by.
  const reload = (path: string) => (path === "" || folders.has(path) || requests.current.has(path)) && load(path);
  const updates = useRef<TreeUpdates>({ load: reload, relocate, refresh });
  useEffect(() => {
    updates.current = { load: reload, relocate, refresh };
  });
  useEffect(() => {
    const trees = mountedTrees.get(sessionId) ?? new Set();
    mountedTrees.set(sessionId, trees.add(updates));
    return () => {
      trees.delete(updates);
      if (!trees.size) mountedTrees.delete(sessionId);
    };
  }, [sessionId]);
  const everywhere = useCallback(
    (apply: (tree: TreeUpdates) => void) => {
      for (const tree of mountedTrees.get(sessionId) ?? []) apply(tree.current);
    },
    [sessionId],
  );

  const rows = useMemo(() => {
    const out: TreeRow[] = [];
    const walk = (dir: string, depth: number) => {
      const folder = folders.get(dir);
      if (typeof folder !== "object") return;
      for (const entry of folder.entries) {
        const path = joinPath(dir, entry.name);
        const open = entry.kind === "dir" && expanded.has(path);
        out.push({ path, name: entry.name, kind: entry.kind, depth, expanded: open });
        if (open) walk(path, depth + 1);
      }
    };
    walk("", 0);
    return out;
  }, [folders, expanded]);

  /** Every loaded entry, open or not, for the name filter. */
  const loaded = useMemo(
    () =>
      [...folders].flatMap(([dir, folder]) =>
        typeof folder === "object"
          ? folder.entries.map((entry) => ({ ...entry, path: joinPath(dir, entry.name) }))
          : [],
      ),
    [folders],
  );

  /** What an open folder shows besides its entries. */
  const status = useCallback(
    (path: string): "loading" | "error" | "truncated" | null => {
      const folder = folders.get(path);
      if (folder === undefined || folder === "loading") return "loading";
      if (folder === "error") return "error";
      return folder.truncated ? "truncated" : null;
    },
    [folders],
  );

  /** Whether `dir` was listed in full from `time` on, so it answers for its entries over an older index. */
  const listedSince = useCallback(
    (dir: string, time: number) => {
      const folder = folders.get(dir);
      return typeof folder === "object" && !folder.truncated && folder.at >= time;
    },
    [folders],
  );

  /** When the folder's current listing was requested, or null while it has none. */
  const listingAt = useCallback(
    (dir: string) => {
      const folder = folders.get(dir);
      return typeof folder === "object" ? folder.at : null;
    },
    [folders],
  );

  const root = folders.get("");
  return {
    listingAt,
    /** Some loaded folder lists only its first entries, so the filter may miss a name. */
    truncated: [...folders.values()].some((folder) => typeof folder === "object" && folder.truncated),
    root: root === undefined ? "loading" : typeof root === "object" ? "ready" : root,
    rows,
    loaded,
    listedSince,
    status,
    setOpen,
    reveal,
    load: useCallback((path: string) => everywhere((tree) => tree.load(path)), [everywhere]),
    refresh: useCallback(() => everywhere((tree) => tree.refresh()), [everywhere]),
    relocate: useCallback(
      (from: string, to: string | null) => everywhere((tree) => tree.relocate(from, to)),
      [everywhere],
    ),
  };
}
