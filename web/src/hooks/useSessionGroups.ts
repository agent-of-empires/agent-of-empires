import { useCallback, useMemo } from "react";
import type { Workspace } from "../lib/types";
import { buildSessionGroups, type PathOrder, type SidebarGroup } from "../lib/sidebarGroups";
import { useIdleDecayWindowMs } from "../lib/idleDecay";
import { movedPath, type GroupFlagMove } from "../lib/groupRename";
import { useCollapsedKeys } from "./useCollapsedKeys";

export function useSessionGroups(
  workspaces: Workspace[],
  compareWorkspace: (a: Workspace, b: Workspace) => number,
  comparePaths?: PathOrder,
): {
  groups: SidebarGroup[];
  toggleGroupCollapsed: (groupId: string) => void;
  /** Keeps a renamed Group's collapsed flags, and its descendants'. */
  moveGroupCollapsed: (from: string, to: string, flags?: GroupFlagMove) => void;
} {
  const idleDecayWindowMs = useIdleDecayWindowMs();
  const { isCollapsed, toggle, moveKeys } = useCollapsedKeys("aoe-group-collapsed-");

  const groups = useMemo(
    () => buildSessionGroups(workspaces, { idleDecayWindowMs, compareWorkspace, comparePaths, isCollapsed }),
    [workspaces, idleDecayWindowMs, compareWorkspace, comparePaths, isCollapsed],
  );

  const moveGroupCollapsed = useCallback(
    (from: string, to: string, flags?: GroupFlagMove) =>
      moveKeys((key) => movedPath(key, from, to), {
        keepOld: flags?.keepOld,
        stale: flags?.clearNew === false ? undefined : (key) => movedPath(key, to, to) !== null,
      }),
    [moveKeys],
  );

  return { groups, toggleGroupCollapsed: toggle, moveGroupCollapsed };
}
