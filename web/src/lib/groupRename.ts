// Renaming a sidebar Group, in every profile it spans as Hide does.

import { fetchSessions, renameGroup, WRITE_RECEIPT_DEADLINE_MS, type GroupWriteResult } from "./api";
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

/** The profiles with a Session in the Group `path` or under it. */
export function profilesUnder(sessions: readonly SessionResponse[], path: string): string[] {
  const under = sessions.filter((s) => movedPath(normalizeGroupPath(s.group_path), path, path) !== null);
  return [...new Set(under.map((s) => s.profile))];
}

/** How a rename moves the collapsed flags: `keepOld` while a profile still shows the old Group, `clearNew` when no
 *  Group is at the new path, so a flag there is a gone Group's. */
export interface GroupFlagMove {
  keepOld: boolean;
  clearNew: boolean;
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
 * Renames `from` to `to` in each profile in turn: `refusal` is null once every one has, and `moved` says whether any
 * did. A name the sidebar already shows in any of them is refused before anything is sent, so the Group isn't left
 * split; a later refusal names which profiles were renamed, not renamed and not tried.
 */
export async function renameGroupInProfiles(
  from: string,
  to: string,
  profiles: readonly string[],
  taken: (profile: string, path: string) => boolean,
): Promise<{ refusal: string | null; moved: boolean }> {
  const order = [...new Set(profiles)].sort();
  if (order.some((profile) => taken(profile, to))) return { refusal: NAME_TAKEN, moved: false };
  for (const [i, profile] of order.entries()) {
    const result = await renameGroup(profile, from, to);
    if (result.ok) continue;
    const done = order.slice(0, i);
    let failed = [profile];
    // With no answer or a server error the Daemon may have committed, so its paths say whether this profile moved.
    // A list that doesn't come in time counts as not renamed.
    if (result.status === 0 || result.status >= 500) {
      const now = await fetchSessions(AbortSignal.timeout(WRITE_RECEIPT_DEADLINE_MS));
      if (now && !profilesUnder(now.sessions, from).includes(profile)) {
        done.push(profile);
        failed = [];
      }
    }
    const rest = order.slice(i + 1);
    if (failed.length === 0 && rest.length === 0) return { refusal: null, moved: true };
    const reason = renameRefusal(result);
    if (done.length === 0) return { refusal: reason, moved: false };
    const parts = [`Renamed in ${done.join(", ")}`];
    if (failed.length) parts.push(`not in ${failed.join(", ")}`);
    if (rest.length) parts.push(`not tried in ${rest.join(", ")}`);
    return { refusal: `${parts.join(", ")}. ${reason}`, moved: true };
  }
  return { refusal: null, moved: true };
}
