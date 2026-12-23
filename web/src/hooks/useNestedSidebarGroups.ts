import { useCallback, useMemo } from "react";
import type { RepoGroup, Workspace } from "../lib/types";
import { buildNestedSidebarGroups, type NestedSidebarGroup, type PathOrder } from "../lib/sidebarGroups";
import { useIdleDecayWindowMs } from "../lib/idleDecay";
import { movedPath, type GroupFlagMove } from "../lib/groupRename";
import { useCollapsedKeys } from "./useCollapsedKeys";

// Encode both halves so a `::` in a path cannot collide two pairs.
const subgroupKey = (repoId: string, groupPath: string) =>
  `${encodeURIComponent(repoId)}::${encodeURIComponent(groupPath)}`;

export function useNestedSidebarGroups(
  repoGroups: RepoGroup[],
  compareWorkspace: (a: Workspace, b: Workspace) => number,
  comparePaths?: PathOrder,
): {
  groups: NestedSidebarGroup[];
  toggleSubgroupCollapsed: (repoId: string, groupPath: string) => void;
  /** Keeps a renamed Group's collapsed flags under every Repository, and its descendants'. */
  moveSubgroupCollapsed: (from: string, to: string, flags?: GroupFlagMove) => void;
} {
  const idleDecayWindowMs = useIdleDecayWindowMs();
  const { isCollapsed, toggle, moveKeys } = useCollapsedKeys("aoe-nested-group-collapsed-");

  const groups = useMemo(
    () =>
      buildNestedSidebarGroups(repoGroups, {
        idleDecayWindowMs,
        compareWorkspace,
        comparePaths,
        isSubgroupCollapsed: (repoId, groupPath) => isCollapsed(subgroupKey(repoId, groupPath)),
      }),
    [repoGroups, idleDecayWindowMs, compareWorkspace, comparePaths, isCollapsed],
  );

  const toggleSubgroupCollapsed = useCallback(
    (repoId: string, groupPath: string) => toggle(subgroupKey(repoId, groupPath)),
    [toggle],
  );

  const moveSubgroupCollapsed = useCallback(
    (from: string, to: string, flags?: GroupFlagMove) => {
      const move = (key: string, a: string, b: string) => {
        const [repo, path] = key.split("::");
        const moved = path === undefined ? null : movedPath(decodeURIComponent(path), a, b);
        return moved === null ? null : `${repo}::${encodeURIComponent(moved)}`;
      };
      moveKeys((key) => move(key, from, to), {
        keepOld: flags?.keepOld,
        stale: flags?.clearNew === false ? undefined : (key) => move(key, to, to) !== null,
      });
    },
    [moveKeys],
  );

  return { groups, toggleSubgroupCollapsed, moveSubgroupCollapsed };
}
