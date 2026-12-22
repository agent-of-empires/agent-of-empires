// Renaming a sidebar Group, in every profile it spans as Hide does.

import { renameGroup, type GroupWriteResult } from "./api";
import { normalizeGroupPath } from "./sidebarGroups";
import type { SessionResponse } from "./types";

export const NAME_TAKEN = "Another group already has that name, or one of its sessions is busy.";

/** Why the Daemon refused a rename, worded by its status and code. */
export function renameRefusal(result: Exclude<GroupWriteResult, { ok: true }>): string {
  if (result.code === "read_only") return "This Daemon is read-only.";
  switch (result.status) {
    case 0:
      return "Couldn't reach the Daemon.";
    case 400:
      return "That name can't be used for a group.";
    case 403:
      return "CityHall renames a group only when its sessions are in Structured view.";
    case 404:
      return "This group is gone. Refresh and try again.";
    case 409:
      return NAME_TAKEN;
    default:
      return "Couldn't rename the group.";
  }
}

/** `path` once the Group `from` is `to`, its descendants moving with it; null for a path outside it. */
export function movedPath(path: string, from: string, to: string): string | null {
  if (path === from) return to;
  return path.startsWith(`${from}/`) ? `${to}${path.slice(from.length)}` : null;
}

/** Whether a profile has the Group `path` among these Sessions' Groups and their parents. */
export function groupPathTaken(sessions: readonly SessionResponse[]): (profile: string, path: string) => boolean {
  const taken = new Set<string>();
  for (const s of sessions) {
    const parts = normalizeGroupPath(s.group_path).split("/");
    for (let i = 1; i <= parts.length; i++) taken.add(`${s.profile}\n${parts.slice(0, i).join("/")}`);
  }
  return (profile, path) => taken.has(`${profile}\n${path}`);
}

/**
 * Renames `from` to `to` in each profile in turn; null once every one has. A name the sidebar already shows in any
 * of them is refused before anything is sent, so the Group isn't left split; a later refusal names both sides.
 */
export async function renameGroupInProfiles(
  from: string,
  to: string,
  profiles: readonly string[],
  taken: (profile: string, path: string) => boolean,
): Promise<string | null> {
  const order = [...new Set(profiles)].sort();
  if (order.some((profile) => taken(profile, to))) return NAME_TAKEN;
  for (const [i, profile] of order.entries()) {
    const result = await renameGroup(profile, from, to);
    if (result.ok) continue;
    const reason = renameRefusal(result);
    if (i === 0) return reason;
    return `Renamed in ${order.slice(0, i).join(", ")}, not in ${order.slice(i).join(", ")}. ${reason}`;
  }
  return null;
}
