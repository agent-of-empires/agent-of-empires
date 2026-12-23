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

/** Whether a profile has the Group `path` among these Sessions' Groups, its hidden Groups (empty ones too), and their
 *  parents. */
export function groupPathTaken(
  sessions: readonly SessionResponse[],
  hiddenGroups: Readonly<Record<string, readonly string[]>> = {},
): (profile: string, path: string) => boolean {
  const taken = new Set<string>();
  const add = (profile: string, path: string) => {
    const parts = path.split("/");
    for (let i = 1; i <= parts.length; i++) taken.add(`${profile}\n${parts.slice(0, i).join("/")}`);
  };
  for (const s of sessions) add(s.profile, normalizeGroupPath(s.group_path));
  for (const [profile, paths] of Object.entries(hiddenGroups)) for (const path of paths) add(profile, path);
  return (profile, path) => taken.has(`${profile}\n${path}`);
}

/** A rename's outcome: `refusal` keeps the field open when nothing moved; `notice` reports a rename that moved, or may
 *  have moved, only some profiles, which the sidebar shows after the field is gone. */
export interface RenameOutcome {
  refusal: string | null;
  notice: string | null;
  moved: boolean;
}

const inProfiles = (names: readonly string[]) =>
  `the ${names.length > 1 ? `${names.slice(0, -1).join(", ")} and ${names.at(-1)} profiles` : `${names[0]} profile`}`;

/** Whether a profile's write moved its Sessions, read back from the Daemon: each at its moved path, each where it
 *  was, or neither (missing, elsewhere, mixed, or no list in time). */
async function readBack(ids: Map<string, string>, from: string, to: string): Promise<"moved" | "stayed" | "unknown"> {
  const now = await fetchSessions(AbortSignal.timeout(WRITE_RECEIPT_DEADLINE_MS));
  if (!now) return "unknown";
  const at = new Map(now.sessions.map((s) => [s.id, normalizeGroupPath(s.group_path)]));
  const where = [...ids].map(([id, was]) => ({ was, now: at.get(id) }));
  if (where.every((w) => w.now === movedPath(w.was, from, to))) return "moved";
  return where.every((w) => w.now === w.was) ? "stayed" : "unknown";
}

/**
 * Renames `from` to `to` in each profile with a Session in it or under it, in turn. A name the sidebar already shows
 * in any of them is refused before anything is sent, so the Group isn't left split. A write with no answer or a server
 * error is read back by its Sessions' ids before going on.
 */
export async function renameGroupInProfiles(
  from: string,
  to: string,
  sessions: readonly SessionResponse[],
  taken: (profile: string, path: string) => boolean,
): Promise<RenameOutcome> {
  const ids = new Map<string, Map<string, string>>();
  for (const s of sessions) {
    const was = normalizeGroupPath(s.group_path);
    if (movedPath(was, from, to) === null) continue;
    if (!ids.has(s.profile)) ids.set(s.profile, new Map());
    ids.get(s.profile)!.set(s.id, was);
  }
  const order = [...ids.keys()].sort();
  if (order.some((profile) => taken(profile, to))) return { refusal: NAME_TAKEN, notice: null, moved: false };
  for (const [i, profile] of order.entries()) {
    const result = await renameGroup(profile, from, to);
    if (result.ok) continue;
    // With no answer or a server error the Daemon may have committed, so the Sessions say whether this profile moved.
    const back = result.status === 0 || result.status >= 500 ? await readBack(ids.get(profile)!, from, to) : "stayed";
    if (back === "moved") continue;
    const done = order.slice(0, i);
    const rest = order.slice(i + 1);
    const reason = renameRefusal(result);
    if (done.length === 0 && back === "stayed") return { refusal: reason, notice: null, moved: false };
    const said = [done.length ? `${from} was renamed to ${to} only in part.` : `${from} may not be renamed to ${to}.`];
    if (done.length) said.push(`Renamed in ${inProfiles(done)}.`);
    if (back === "stayed") said.push(`Not renamed in ${inProfiles([profile])}: ${reason}`);
    else said.push(`Couldn't confirm the rename in ${inProfiles([profile])}; check its Groups there.`);
    if (rest.length) said.push(`Not tried in ${inProfiles(rest)}.`);
    if (back === "stayed" || rest.length) said.push(`Rename ${from} again to finish.`);
    return { refusal: null, notice: said.join(" "), moved: done.length > 0 };
  }
  return { refusal: null, notice: null, moved: true };
}
