// Renaming a sidebar Group, in every profile it spans as Hide does.

import { fetchAllSessions, renameGroup, WRITE_RECEIPT_DEADLINE_MS, type GroupWriteResult } from "./api";
import { normalizeGroupPath } from "./sidebarGroups";
import type { SessionResponse } from "./types";

export const NAME_TAKEN = "Another group already has that name.";
// The Daemon's 409s for a rename carry no error code, so the client can't tell a taken name from a busy Session.
const REFUSED = "The Daemon refused the rename without saying why.";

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
      return REFUSED;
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

/** Whether a profile has the Group `path` among these Sessions' Groups, its stored Groups (the Daemon's `group_order`,
 *  empty and hidden ones too), and their parents. */
export function groupPathTaken(
  sessions: readonly SessionResponse[],
  stored: Readonly<Record<string, readonly string[]>> = {},
): (profile: string, path: string) => boolean {
  const taken = new Set<string>();
  const add = (profile: string, path: string) => {
    const parts = path.split("/");
    for (let i = 1; i <= parts.length; i++) taken.add(`${profile}\n${parts.slice(0, i).join("/")}`);
  };
  for (const s of sessions) add(s.profile, normalizeGroupPath(s.group_path));
  for (const [profile, paths] of Object.entries(stored)) for (const path of paths) add(profile, path);
  return (profile, path) => taken.has(`${profile}\n${path}`);
}

/** A rename's outcome: `refusal` keeps the field open when nothing moved; `notice` reports a rename that moved, or may
 *  have moved, only some profiles, which the sidebar shows after the field is gone, with `left` the profiles a retry
 *  should cover; `moved` says Sessions may now be at the new path. */
export interface RenameOutcome {
  refusal: string | null;
  notice: string | null;
  left: string[];
  moved: boolean;
}

const capitalize = (text: string) => text.charAt(0).toUpperCase() + text.slice(1);
export const inProfiles = (names: readonly string[]) =>
  `the ${names.length > 1 ? `${names.slice(0, -1).join(", ")} and ${names.at(-1)} profiles` : `${names[0]} profile`}`;

/** Whether a profile's write moved its Sessions, read back from the Daemon in every state, as the captured Sessions
 *  can include trashed ones: only each listed in this profile at its moved path settles it. A list still showing the
 *  old paths may have been published before the write, so it says nothing. */
async function readBack(
  profile: string,
  ids: Map<string, string>,
  from: string,
  to: string,
): Promise<"moved" | "unknown"> {
  const now = await fetchAllSessions(AbortSignal.timeout(WRITE_RECEIPT_DEADLINE_MS));
  if (!now) return "unknown";
  const at = new Map(now.sessions.filter((s) => s.profile === profile).map((s) => [s.id, s]));
  const moved = (id: string, was: string) => {
    const s = at.get(id);
    return !!s && normalizeGroupPath(s.group_path) === movedPath(was, from, to);
  };
  return [...ids].every(([id, was]) => moved(id, was)) ? "moved" : "unknown";
}

const outcome = (refusal: string | null, notice: string | null = null, left: string[] = [], moved = false) => ({
  refusal,
  notice,
  left,
  moved,
});

/**
 * Renames `from` to `to` in each profile with a Session in it or under it, in turn, or only in the profiles `only`
 * names. The Sessions come from one read of every state, so the trash being loaded or not changes nothing. A name any
 * of them already has (with `stored`, the Daemon's stored Groups) is refused before anything is sent, so the Group
 * isn't left split. A write with no answer or a server error is read back by its Sessions' ids before going on.
 */
export async function renameGroupInProfiles(
  from: string,
  to: string,
  stored: Readonly<Record<string, readonly string[]>> = {},
  only?: readonly string[],
): Promise<RenameOutcome> {
  const all = await fetchAllSessions(AbortSignal.timeout(WRITE_RECEIPT_DEADLINE_MS));
  if (!all) return outcome("Couldn't reach the Daemon.");
  const ids = new Map<string, Map<string, string>>();
  // The path each profile stores the Group under: the CLI keeps a leading slash, which the sidebar drops.
  const forms = new Map<string, Set<string>>();
  for (const s of all.sessions) {
    const raw = (s.group_path ?? "").trim();
    const was = normalizeGroupPath(raw);
    if (movedPath(was, from, to) === null || (only && !only.includes(s.profile))) continue;
    if (!ids.has(s.profile)) ids.set(s.profile, new Map());
    ids.get(s.profile)!.set(s.id, was);
    forms.set(s.profile, (forms.get(s.profile) ?? new Set()).add(`${raw.match(/^\/*/)![0]}${from}`));
  }
  const order = [...ids.keys()].sort();
  // A retry that finds nothing left to move is done.
  if (order.length === 0) return only ? outcome(null) : outcome(renameRefusal({ ok: false, status: 404, code: null }));
  const mixed = order.find((profile) => forms.get(profile)!.size > 1);
  if (mixed) {
    const spelled = [...forms.get(mixed)!].join(" and ");
    return outcome(`In ${inProfiles([mixed])} this group is stored as both ${spelled}, so it can't be renamed.`);
  }
  const taken = groupPathTaken(all.sessions, stored);
  if (order.some((profile) => taken(profile, to))) return outcome(NAME_TAKEN);
  for (const [i, profile] of order.entries()) {
    const result = await renameGroup(profile, [...forms.get(profile)!][0]!, to);
    if (result.ok) continue;
    // With no answer or a server error the Daemon may have committed, so the Sessions say whether this profile moved.
    const lost = result.status === 0 || result.status >= 500;
    const back = lost ? await readBack(profile, ids.get(profile)!, from, to) : "stayed";
    if (back === "moved") continue;
    const done = order.slice(0, i);
    const rest = order.slice(i + 1);
    const reason = renameRefusal(result);
    if (done.length === 0 && back === "stayed") return outcome(reason);
    const there = inProfiles([profile]);
    const failed =
      back === "unknown"
        ? `Couldn't confirm ${done.length ? "it" : `renaming ${from} to ${to}`} in ${there}`
        : result.status === 409
          ? `${capitalize(there)} refused it`
          : `Not renamed in ${there}: ${reason.replace(/\.$/, "")}`;
    const skipped = rest.length ? `, so ${inProfiles(rest)} ${rest.length > 1 ? "weren't" : "wasn't"} tried` : "";
    const said = `${done.length ? `Renamed ${from} to ${to} in ${inProfiles(done)}. ` : ""}${failed}${skipped}.`;
    return outcome(null, said, [profile, ...rest], done.length > 0 || back === "unknown");
  }
  return outcome(null, null, [], true);
}
