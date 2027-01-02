// Renaming a sidebar Group, in every profile it spans as Hide does.

import {
  fetchAllSessions,
  renameGroup,
  WRITE_RECEIPT_DEADLINE_MS,
  type GroupWriteResult,
  type SessionsEnvelope,
} from "./api";
import { normalizeGroupPath } from "./sidebarGroups";
import type { SessionResponse } from "./types";

// Other 409s for a rename carry no error code, so the client can't tell a taken name from a busy Session.
const REFUSED = "The Daemon refused the rename without saying why.";
// The Daemon's 409 when the Sessions under the Group aren't the ones the write named.
const MEMBERSHIP_CHANGED = "group_membership_changed";
const CHANGED = "A session joined or left this group while it was being renamed, so nothing was renamed. Try again.";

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
      return result.code === MEMBERSHIP_CHANGED ? CHANGED : REFUSED;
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
 *  empty and hidden ones too), and their parents, in any spelling. */
export function groupPathTaken(
  sessions: readonly SessionResponse[],
  stored: ReadonlyMap<string, readonly string[]> = new Map(),
): (profile: string, path: string) => boolean {
  const taken = new Set<string>();
  const add = (profile: string, path: string) => {
    const parts = path.split("/");
    for (let i = 1; i <= parts.length; i++) taken.add(`${profile}\n${parts.slice(0, i).join("/")}`);
  };
  for (const s of sessions) add(s.profile, normalizeGroupPath(s.group_path));
  for (const [profile, paths] of stored) for (const path of paths) add(profile, normalizeGroupPath(path));
  return (profile, path) => taken.has(`${profile}\n${path}`);
}

/** A profile a rename hasn't confirmed: the Sessions it covered there, by id with the path each had as stored, and the
 *  path the profile stores the Group under. A retry renames these Sessions, not whatever is at the old path by then. */
export interface RenameLeft {
  profile: string;
  ids: ReadonlyMap<string, string>;
  form: string;
}

/** A rename's outcome: `refusal` keeps the field open when nothing moved; `notice` reports a rename that moved, or may
 *  have moved, only some profiles, which the sidebar shows after the field is gone, with `left` what a retry should
 *  cover and `renamed` what this run moved; `moved` says Sessions may now be at the new path. */
export interface RenameOutcome {
  refusal: string | null;
  notice: string | null;
  left: RenameLeft[];
  renamed: RenameLeft[];
  moved: boolean;
}

/** Each profile's stored Groups in one listing: the Custom order holds every one, the hidden list repeats some. */
function storedGroups(all: SessionsEnvelope): Map<string, string[]> {
  const stored = new Map<string, string[]>();
  for (const lists of [all.group_order ?? {}, all.hidden_groups ?? {}])
    for (const [profile, paths] of Object.entries(lists))
      stored.set(profile, [...(stored.get(profile) ?? []), ...paths]);
  return stored;
}

const capitalize = (text: string) => text.charAt(0).toUpperCase() + text.slice(1);
export const inProfiles = (names: readonly string[]) =>
  `the ${names.length > 1 ? `${names.slice(0, -1).join(", ")} and ${names.at(-1)} profiles` : `${names[0]} profile`}`;
const nameTaken = (profile: string, to: string) =>
  `${capitalize(inProfiles([profile]))} already has a group named ${to}.`;

/** Whether a profile's write moved exactly its Sessions, read back from the Daemon in every state, as the captured
 *  Sessions can include trashed ones: each listed in this profile at its moved path, and no other there, since nothing
 *  was at the new path before. A list still showing the old paths may have been published before the write, so it says
 *  nothing. */
async function readBack(
  profile: string,
  ids: ReadonlyMap<string, string>,
  from: string,
  to: string,
): Promise<{ moved: boolean; now: SessionsEnvelope | null }> {
  const now = await fetchAllSessions(AbortSignal.timeout(WRITE_RECEIPT_DEADLINE_MS));
  if (!now) return { moved: false, now };
  const mine = now.sessions.filter((s) => s.profile === profile);
  const at = new Map(mine.map((s) => [s.id, normalizeGroupPath(s.group_path)]));
  const moved = [...ids].every(([id, was]) => at.get(id) === movedPath(normalizeGroupPath(was), from, to));
  const extra = mine.some((s) => !ids.has(s.id) && movedPath(normalizeGroupPath(s.group_path), to, to) !== null);
  return { moved: moved && !extra, now };
}

/** The path a profile's write moves the Group to: its stored root through the last slash, so the Daemon keeps its
 *  parent as spelled, then the new name; a top-level root keeps only its leading slashes, as the Daemon tells /team
 *  from team. */
function written(r: RenameLeft, to: string): string {
  const cut = r.form.lastIndexOf("/");
  const parent = cut > r.form.search(/[^/]/) ? r.form.slice(0, cut + 1) : r.form.match(/^\s*\/*/)![0].trimStart();
  return `${parent}${to.slice(to.lastIndexOf("/") + 1)}`;
}

/** How `raw` spells the Group `from`: its start, ending at a slash or the end, that the sidebar reads as `from`, such as
 *  `team ` for `team /x`. The Daemon moves what is stored under it exactly as spelled. */
function sourceRoot(raw: string, from: string): string | null {
  for (let i = raw.indexOf("/"); ; i = raw.indexOf("/", i + 1)) {
    const end = i === -1 ? raw.length : i;
    if (end > 0 && normalizeGroupPath(raw.slice(0, end)) === from) return raw.slice(0, end);
    if (i === -1) return null;
  }
}

const outcome = (
  refusal: string | null,
  notice: string | null = null,
  left: RenameLeft[] = [],
  moved = false,
  renamed: RenameLeft[] = [],
): RenameOutcome => ({ refusal, notice, left, renamed, moved });

/** Each profile's Sessions in the Group `from` or under it, in one listing, or why the Group can't be renamed. */
function inventory(all: SessionsEnvelope, from: string, to: string): RenameLeft[] | string {
  const ids = new Map<string, Map<string, string>>();
  // The path each profile stores the Group under, as spelled: the CLI keeps a leading slash, and another client may keep
  // a trailing space, which the sidebar drops.
  const forms = new Map<string, Set<string>>();
  for (const s of all.sessions) {
    const raw = s.group_path ?? "";
    const root = movedPath(normalizeGroupPath(raw), from, to) === null ? null : sourceRoot(raw, from);
    if (root === null) continue;
    if (!ids.has(s.profile)) ids.set(s.profile, new Map());
    ids.get(s.profile)!.set(s.id, raw);
    forms.set(s.profile, (forms.get(s.profile) ?? new Set()).add(root));
  }
  const order = [...ids.keys()].sort();
  if (order.length === 0) return renameRefusal({ ok: false, status: 404, code: null });
  // The Daemon moves every Session stored under the root as spelled, and refuses a write that doesn't name them all.
  for (const profile of order)
    for (const root of forms.get(profile)!) {
      const hidden = all.sessions.find((s) => {
        const raw = s.group_path ?? "";
        return s.profile === profile && !ids.get(profile)!.has(s.id) && (raw === root || raw.startsWith(`${root}/`));
      });
      if (hidden)
        return `In ${inProfiles([profile])}, a session in "${hidden.group_path}" is stored under this group too, so nothing was renamed. Move it to another group, then rename.`;
    }
  const mixed = order.find((profile) => forms.get(profile)!.size > 1);
  if (mixed) {
    const spelled = [...forms.get(mixed)!].join(" and ");
    return `In ${inProfiles([mixed])} this group is stored as both ${spelled}, so it can't be renamed.`;
  }
  return order.map((profile) => ({ profile, ids: ids.get(profile)!, form: [...forms.get(profile)!][0]! }));
}

/** Where a retried profile's Sessions are now: all at their new paths, all still at their old ones with nothing else
 *  under the old Group, or anything else, which a retry leaves alone. */
function whereNow(all: SessionsEnvelope, left: RenameLeft, from: string, to: string) {
  const mine = all.sessions.filter((s) => s.profile === left.profile);
  const at = new Map(mine.map((s) => [s.id, s.group_path ?? ""]));
  const ids = [...left.ids];
  const moved = ([id, was]: [string, string]) => at.get(id) === `${written(left, to)}${was.slice(left.form.length)}`;
  if (ids.every(moved)) return "renamed";
  const under = mine.filter((s) => movedPath(normalizeGroupPath(s.group_path), from, to) !== null);
  // The Daemon moves what is stored under the path as spelled, so a respelled Session would be left behind.
  return under.length === ids.length && ids.every(([id, was]) => at.get(id) === was) ? "intact" : "changed";
}

/** Whether `r`'s Sessions are all at their moved paths with nothing else under the new Group in their profile, as a
 *  rename left them. */
function onlyMoved(all: SessionsEnvelope, r: RenameLeft, from: string, to: string) {
  const under = all.sessions.filter(
    (s) => s.profile === r.profile && movedPath(normalizeGroupPath(s.group_path), to, to) !== null,
  );
  return whereNow(all, r, from, to) === "renamed" && under.length === r.ids.size;
}

/**
 * Renames `from` to `to` in each profile with a Session in it or under it, in turn, or, retrying, the Sessions a
 * notice's `retry` recorded, `confirmed` being what it already moved. The Sessions and stored Groups come from one read
 * of every state, so the trash being loaded or not changes nothing. A name any profile already has is refused before
 * anything is sent, so the Group isn't left split or merged with another. Each write names the Sessions it moves, so
 * the Daemon refuses it if that set changed, and is read back by their ids.
 */
export async function renameGroupInProfiles(
  from: string,
  to: string,
  retry?: readonly RenameLeft[],
  confirmed?: readonly RenameLeft[],
): Promise<RenameOutcome> {
  const all = await fetchAllSessions(AbortSignal.timeout(WRITE_RECEIPT_DEADLINE_MS));
  if (!all) return outcome("Couldn't reach the Daemon.");
  const records = retry ?? inventory(all, from, to);
  if (typeof records === "string") return outcome(records);
  const state = new Map(records.map((r) => [r.profile, retry ? whereNow(all, r, from, to) : "intact"]));
  const stored = storedGroups(all);
  const taken = groupPathTaken(all.sessions, stored);
  // The sidebar shows one header for a path in every profile, so a name any profile has is refused, except, on a
  // retry, what this rename wrote: only its own Sessions under the new path, and stored Groups spelled as it wrote them.
  const ours = retry ? [...(confirmed ?? []), ...retry].filter((r) => onlyMoved(all, r, from, to)) : [];
  const exempt = new Map(ours.map((r) => [r.profile, written(r, to)]));
  const profiles = [...new Set([...all.sessions.map((s) => s.profile), ...stored.keys()])].sort();
  const strays = (profile: string, path: string) =>
    (stored.get(profile) ?? []).some((raw) => {
      // Compared as stored: "crew " and "crew/" are keys of their own, which the sidebar shows as crew.
      const at = normalizeGroupPath(raw);
      const ours = raw === path || (raw.startsWith(`${path}/`) && at !== normalizeGroupPath(path));
      return movedPath(at, to, to) !== null && !ours;
    });
  const holder = profiles.find((profile) => {
    const path = exempt.get(profile);
    return path === undefined ? taken(profile, to) : strays(profile, path);
  });
  if (holder) return outcome(nameTaken(holder, to));
  const done: string[] = [];
  const changed = records.filter((r) => state.get(r.profile) === "changed");
  const named: RenameLeft[] = [];
  const writes = records.filter((r) => state.get(r.profile) !== "changed");
  const told = (failure: string, left: RenameLeft[], unsure: boolean) => {
    const renamed = done.length ? `Renamed ${from} to ${to} in ${inProfiles(done)}.` : "";
    const verb = retry ? "retried" : "renamed";
    const skipped = (rs: RenameLeft[], why: string) => {
      const who = capitalize(inProfiles(rs.map((r) => r.profile)));
      return rs.length ? `${who} ${why}, so ${rs.length > 1 ? "they weren't" : "it wasn't"} ${verb}.` : "";
    };
    const moved = skipped(changed, "changed since");
    const has = skipped(named, `${named.length > 1 ? "have" : "has"} a group named ${to} now`);
    const said = [renamed, moved, has, failure].filter(Boolean).join(" ");
    const kept = records.filter((r) => done.includes(r.profile));
    return outcome(null, said, [...changed, ...named, ...left], done.length > 0 || unsure, kept);
  };
  // A write that answered may not show in the next list yet, so every write is read back, and that read checks the
  // next profile before its write.
  let latest = all;
  const settle = async (r: RenameLeft) => {
    const back = await readBack(r.profile, r.ids, from, to);
    if (back.now) latest = back.now;
    return back.moved ? "moved" : "unknown";
  };
  for (const [i, r] of writes.entries()) {
    const { profile } = r;
    const now = whereNow(latest, r, from, to);
    if (now === "renamed") {
      done.push(profile);
      continue;
    }
    if (now === "changed") {
      changed.push(r);
      continue;
    }
    // The latest read also lists a Group another client made at the new path since the rename began.
    if (groupPathTaken(latest.sessions, storedGroups(latest))(profile, to)) {
      named.push(r);
      continue;
    }
    const result = await renameGroup(profile, r.form, written(r, to), [...r.ids.keys()]);
    const rest = writes.slice(i + 1);
    if (!result.ok && result.code === MEMBERSHIP_CHANGED && done.length + changed.length + named.length > 0) {
      changed.push(r);
      if (!rest.length) continue;
      // What changed may have reached a later profile, so the next one is checked on a fresh read.
      const fresh = await fetchAllSessions(AbortSignal.timeout(WRITE_RECEIPT_DEADLINE_MS));
      if (fresh) {
        latest = fresh;
        continue;
      }
      const names = inProfiles(rest.map((x) => x.profile));
      return told(
        `Couldn't read the sessions again, so ${names} ${rest.length > 1 ? "weren't" : "wasn't"} tried.`,
        rest,
        false,
      );
    }
    // With no answer or a server error the Daemon may have committed, so the Sessions say whether this profile moved.
    const lost = !result.ok && (result.status === 0 || result.status >= 500);
    const back = result.ok || lost ? await settle(r) : "stayed";
    if (back === "moved") {
      done.push(profile);
      continue;
    }
    if (!result.ok && done.length === 0 && changed.length === 0 && named.length === 0 && back === "stayed")
      return outcome(renameRefusal(result));
    const there = inProfiles([profile]);
    const failed =
      back === "unknown" || result.ok
        ? `Couldn't confirm ${done.length ? "it" : `renaming ${from} to ${to}`} in ${there}`
        : result.status === 409
          ? `${capitalize(there)} refused it`
          : `Not renamed in ${there}: ${renameRefusal(result).replace(/\.$/, "")}`;
    const names = rest.map((x) => x.profile);
    const skipped = rest.length ? `, so ${inProfiles(names)} ${rest.length > 1 ? "weren't" : "wasn't"} tried` : "";
    return told(`${failed}${skipped}.`, [r, ...rest], back === "unknown");
  }
  return changed.length || named.length ? told("", [], false) : outcome(null, null, [], true);
}
