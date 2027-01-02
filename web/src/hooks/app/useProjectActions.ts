// Pin and unpin a sidebar Project.

import { useCallback } from "react";
import { createProject, projectTarget, updateProject } from "../../lib/api";
import { normalizeProjectPathKey } from "../../lib/registeredProjects";
import type { SidebarGroup } from "../../lib/sidebarGroups";
import { toastBus } from "../../lib/toastBus";
import type { ProjectInfo } from "../../lib/types";

export function useProjectActions(
  projects: ProjectInfo[],
  /** The served profile, or `undefined` after telling the user the registry is not ready. */
  requireProfile: () => string | undefined,
  refreshProjects: () => Promise<unknown>,
) {
  const pinProject = useCallback(
    async (repoPath: string) => {
      const profile = requireProfile();
      if (!profile) return;
      const key = normalizeProjectPathKey(repoPath);
      const existing = projects.filter((p) => normalizeProjectPathKey(p.path) === key);
      let failed: { error?: string } | undefined;
      if (existing.length > 0) {
        const results = await Promise.all(
          existing.map((p) => updateProject(p.path, projectTarget(p.scope, profile), { pinned: true })),
        );
        failed = results.find((r) => !r.ok);
      } else {
        const res = await createProject({ path: repoPath, scope: "global", profile, pinned: true });
        if (!res.ok) failed = res;
      }
      if (failed) {
        toastBus.handler?.error(failed.error ?? "Failed to pin project");
        return;
      }
      await refreshProjects();
    },
    [projects, refreshProjects, requireProfile],
  );

  // Unpin every returned registration without deleting saved projects.
  const unpinProject = useCallback(
    async (group: SidebarGroup) => {
      const profile = requireProfile();
      if (!profile || !group.registeredProjects.every((project) => projects.includes(project))) return;
      const pinned = group.registeredProjects.filter((p) => p.pinned);
      const results = await Promise.all(
        pinned.map((p) => updateProject(p.path, projectTarget(p.scope, profile), { pinned: false })),
      );
      const failed = results.find((r) => !r.ok);
      if (failed) {
        toastBus.handler?.error(failed.error ?? "Failed to unpin project");
      }
      await refreshProjects();
    },
    [projects, refreshProjects, requireProfile],
  );

  return { pinProject, unpinProject };
}
