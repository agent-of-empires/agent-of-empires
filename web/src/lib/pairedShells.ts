import type { ShellMode } from "../components/PairedTerminal";
import { HOME_OWNER, type TerminalRef } from "./panes";
import type { SessionResponse } from "./types";

/** What a shell's view reads of its owner: a Session, or {@link HOME_TERMINAL}. */
export type ShellOwner = Pick<SessionResponse, "id" | "title" | "status"> &
  Partial<
    Pick<
      SessionResponse,
      | "is_sandboxed"
      | "sandbox_image_building"
      | "project_path"
      | "auxiliary"
      | "agent_profile"
      | "archived_at"
      | "trashed_at"
      | "last_error"
      | "initial_prompt_error"
      | "initial_prompt_error_code"
    >
  >;

/** The owner of the shells that run on the Daemon's host in the home folder, outside any sandbox. */
export const HOME_TERMINAL: ShellOwner = { id: HOME_OWNER, title: "This computer", status: "Running" };

/** The Daemon's highest shell index. */
const MAX_SHELL_INDEX = 31;

/** The lowest free index for another home shell, or null when all are taken. */
export function freeHomeIndex(taken: readonly number[]): number | null {
  for (let index = 1; index <= MAX_SHELL_INDEX; index++) if (!taken.includes(index)) return index;
  return null;
}

/** One paired shell a terminal tab can show: a Session's shell index in one mode. */
export interface PairedShell extends TerminalRef {
  mode: ShellMode;
  /** A terminal tab shows this shell now. */
  open: boolean;
}

export function shellLabel(index: number): string {
  return `Terminal ${index + 1}`;
}

/** Container mode is only valid while the session is sandboxed; one that loses its container falls back to host. */
export function effectiveShellMode(session: ShellOwner | null | undefined, mode: ShellMode): ShellMode {
  return session?.is_sandboxed ? mode : "host";
}

export interface PairedShellGroup {
  session: ShellOwner;
  shells: PairedShell[];
}

/** Indices of `session`'s shells the Daemon sees alive, so a new tab can skip them. */
export function liveShellIndices(session: SessionResponse | undefined): number[] {
  return (session?.auxiliary ?? []).flatMap((o) =>
    o.state === "alive" && o.target.kind !== "tool" ? [o.target.index] : [],
  );
}

/**
 * Every live paired shell plus each shell an open tab shows, grouped by Session, `firstSessionId` first and the
 * rest in `sessions` order. `shownMode` is the mode a tab of that shell shows. The home terminal always lists its
 * shell 0, since opening it starts it, then the running `homeShells`.
 */
export function pairedShellGroups(
  sessions: readonly ShellOwner[],
  openTabs: readonly TerminalRef[],
  shownMode: (session: ShellOwner, index: number) => ShellMode,
  firstSessionId: string | null,
  homeShells: readonly number[] = [],
): PairedShellGroup[] {
  const groups: PairedShellGroup[] = [];
  for (const session of sessions) {
    const tabIndices = new Set(openTabs.filter((t) => t.sessionId === session.id).map((t) => t.index));
    const seen = new Set<string>();
    const shells: PairedShell[] = [];
    const add = (index: number, mode: ShellMode) => {
      const key = `${index}:${mode}`;
      if (seen.has(key)) return;
      seen.add(key);
      shells.push({
        sessionId: session.id,
        index,
        mode,
        open: tabIndices.has(index) && shownMode(session, index) === mode,
      });
    };
    if (session.id === HOME_OWNER) for (const index of [0, ...homeShells]) add(index, "host");
    for (const o of session.auxiliary ?? []) {
      if (o.state !== "alive" || o.target.kind === "tool") continue;
      if (o.target.kind === "container" && !session.is_sandboxed) continue;
      add(o.target.index, o.target.kind);
    }
    for (const index of tabIndices) add(index, shownMode(session, index));
    if (shells.length === 0) continue;
    shells.sort((a, b) => a.index - b.index || (a.mode === b.mode ? 0 : a.mode === "host" ? -1 : 1));
    groups.push({ session, shells });
  }
  const first = groups.findIndex((g) => g.session.id === firstSessionId);
  if (first > 0) groups.unshift(...groups.splice(first, 1));
  return groups;
}
