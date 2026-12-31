import type { SessionResponse, SessionStatus } from "./types";

export type StatusSoundEvent = "waiting" | "idle" | "error";

// A status must hold this long before it sounds, so a flap is silent. Mirrors the push delays in src/server/push.rs.
const DWELL_MS: Record<StatusSoundEvent, number> = { waiting: 5000, idle: 2000, error: 2000 };

// An Idle entered from these ended no turn: a resume, a launch reaching its prompt, or a cancelled Retry's
// rollback. Mirrors `StatusChange::resumes_a_stop` in src/server/push.rs.
const NO_TURN_BEFORE_IDLE: ReadonlySet<SessionStatus> = new Set(["Stopped", "Starting"]);

const EVENT_FOR_STATUS: Partial<Record<SessionStatus, StatusSoundEvent>> = {
  Waiting: "waiting",
  Idle: "idle",
  Error: "error",
};

interface Tracked {
  status: SessionStatus;
  since: number;
  sounded: boolean;
}

export type StatusSoundState = ReadonlyMap<string, Tracked>;

export interface DueSound {
  id: string;
  event: StatusSoundEvent;
}

const MUTE_FLAG = {
  waiting: "notify_on_waiting",
  idle: "notify_on_idle",
  error: "notify_on_error",
} as const;

function eventFor(s: SessionResponse): StatusSoundEvent | undefined {
  if (
    s.hidden === true ||
    s.archived_at != null ||
    s.ignored_at != null ||
    s.snoozed_until != null ||
    s.trashed_at != null
  ) {
    return undefined;
  }
  const event = EVENT_FOR_STATUS[s.status];
  // A session muted for push notifications is muted here too.
  if (event && s[MUTE_FLAG[event]] === false) return undefined;
  return event;
}

/**
 * Folds one session-list snapshot into the tracker. `prev` is null for the first snapshot, which only sets the
 * baseline, and a session seen for the first time is baselined too, so nothing sounds for what was already there.
 * `wait` is the time until the next dwell ends, for a caller that must re-fold without a new snapshot.
 */
export function nextStatusSoundState(
  prev: StatusSoundState | null,
  sessions: readonly SessionResponse[],
  now: number,
): { state: StatusSoundState; due: DueSound[]; wait: number | null } {
  const state = new Map<string, Tracked>();
  const due: DueSound[] = [];
  let wait: number | null = null;
  for (const s of sessions) {
    const before = prev?.get(s.id);
    let tracked: Tracked;
    if (!before) {
      tracked = { status: s.status, since: now, sounded: true };
    } else if (before.status !== s.status) {
      const noTurn = s.status === "Idle" && NO_TURN_BEFORE_IDLE.has(before.status);
      tracked = { status: s.status, since: now, sounded: noTurn };
    } else {
      tracked = { ...before };
    }
    if (!tracked.sounded) {
      const event = eventFor(s);
      if (!event) {
        tracked.sounded = true;
      } else if (now - tracked.since >= DWELL_MS[event]) {
        tracked.sounded = true;
        due.push({ id: s.id, event });
      } else {
        const left = DWELL_MS[event] - (now - tracked.since);
        wait = wait === null ? left : Math.min(wait, left);
      }
    }
    state.set(s.id, tracked);
  }
  return { state, due, wait };
}

/** Folds a server `sound_due` cue: sounds an observed transition once, never a status already there when first seen. */
export function soundDueFor(
  prev: StatusSoundState | null,
  session: SessionResponse | undefined,
  event: StatusSoundEvent,
): { state: StatusSoundState | null; play: boolean } {
  if (!session || eventFor(session) !== event) return { state: prev, play: false };
  const before = prev?.get(session.id);
  if (!prev || before?.status !== session.status || before.sounded) return { state: prev, play: false };
  const state = new Map(prev);
  state.set(session.id, { ...before, sounded: true });
  return { state, play: true };
}
