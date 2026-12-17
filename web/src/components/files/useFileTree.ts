import { useCallback, useEffect, useMemo, useState } from "react";
import { listSessionDir, type DirEntry } from "../../lib/api";

export type Folder = DirEntry[] | "loading" | "error";

export interface TreeRow {
  path: string;
  name: string;
  kind: DirEntry["kind"];
  depth: number;
  expanded: boolean;
}

/** Expanded folders per session for this page load, so remounting the pane keeps the tree open. */
const expandedBySession = new Map<string, Set<string>>();

export const joinPath = (dir: string, name: string) => (dir ? `${dir}/${name}` : name);
/** `path` is `entry` or lies inside it. */
export const isWithin = (entry: string, path: string) => path === entry || path.startsWith(`${entry}/`);
export const parentOf = (path: string) => path.slice(0, Math.max(path.lastIndexOf("/"), 0));

/** A session's project tree, loaded one folder at a time. */
export function useFileTree(sessionId: string) {
  const [folders, setFolders] = useState<Map<string, Folder>>(() => new Map());
  const [expanded, setExpanded] = useState<Set<string>>(() => new Set(expandedBySession.get(sessionId)));

  // Sets state only once the listing arrives; a folder with no entry yet reads as loading.
  const fetchFolder = useCallback(
    (path: string) =>
      void listSessionDir(sessionId, path).then((listing) =>
        setFolders((prev) => new Map(prev).set(path, listing ? listing.entries : "error")),
      ),
    [sessionId],
  );

  const load = useCallback(
    (path: string) => {
      setFolders((prev) => new Map(prev).set(path, prev.get(path) ?? "loading"));
      fetchFolder(path);
    },
    [fetchFolder],
  );

  const refresh = useCallback(() => {
    for (const path of ["", ...expanded]) load(path);
  }, [expanded, load]);

  useEffect(() => {
    for (const path of ["", ...(expandedBySession.get(sessionId) ?? [])]) fetchFolder(path);
  }, [fetchFolder, sessionId]);

  const setOpen = useCallback(
    (path: string, open: boolean) => {
      const next = new Set(expanded);
      if (open) next.add(path);
      else next.delete(path);
      expandedBySession.set(sessionId, next);
      setExpanded(next);
      if (open && folders.get(path) === undefined) load(path);
    },
    [expanded, folders, load, sessionId],
  );

  const rows = useMemo(() => {
    const out: TreeRow[] = [];
    const walk = (dir: string, depth: number) => {
      const folder = folders.get(dir);
      if (!Array.isArray(folder)) return;
      for (const entry of folder) {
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
        Array.isArray(folder) ? folder.map((entry) => ({ ...entry, path: joinPath(dir, entry.name) })) : [],
      ),
    [folders],
  );

  return { root: folders.get("") ?? "loading", rows, loaded, setOpen, load, refresh };
}
