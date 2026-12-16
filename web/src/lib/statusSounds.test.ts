import { describe, expect, it } from "vitest";
import type { SessionStatus } from "./types";
import { nextStatusSoundState, soundDueFor, type StatusSoundState } from "./statusSounds";
import { session } from "../hooks/__tests__/fixtures";

const at = (id: string, status: SessionStatus, over = {}) => session({ id, status, ...over });

/** Feeds `[time, sessions]` snapshots through the tracker and returns each snapshot's due list. */
function run(...snapshots: [number, ReturnType<typeof at>[]][]) {
  let state: StatusSoundState | null = null;
  return snapshots.map(([now, sessions]) => {
    const next = nextStatusSoundState(state, sessions, now);
    state = next.state;
    return next.due;
  });
}

describe("nextStatusSoundState", () => {
  it("is silent for statuses present in the first snapshot", () => {
    const [first, later] = run(
      [0, [at("a", "Waiting"), at("b", "Idle"), at("c", "Error")]],
      [10_000, [at("a", "Waiting"), at("b", "Idle"), at("c", "Error")]],
    );
    expect(first).toEqual([]);
    expect(later).toEqual([]);
  });

  it.each([
    ["Idle", "idle", 2000],
    ["Error", "error", 2000],
    ["Waiting", "waiting", 5000],
  ] as const)("sounds %s once, after its dwell", (status, event, dwell) => {
    const [, early, due, again] = run(
      [0, [at("a", "Running")]],
      [1000, [at("a", status)]],
      [1000 + dwell, [at("a", status)]],
      [1000 + dwell + 3000, [at("a", status)]],
    );
    expect(early).toEqual([]);
    expect(due).toEqual([{ id: "a", event }]);
    expect(again).toEqual([]);
  });

  it.each([
    ["resumed-stop", ["Stopped", "Idle"], []],
    ["launch-reached-prompt", ["Starting", "Idle"], []],
    ["retry-rolled-back", ["Stopped", "Starting", "Idle"], []],
    ["turn-ended", ["Running", "Idle"], [{ id: "a", event: "idle" }]],
    ["turn-after-resume", ["Stopped", "Idle", "Running", "Idle"], [{ id: "a", event: "idle" }]],
  ] as const)("%s: an Idle sounds only after a turn", (_case, statuses, want) => {
    const snapshots = statuses.map((status, i): [number, ReturnType<typeof at>[]] => [i * 1000, [at("a", status)]]);
    const last = statuses[statuses.length - 1];
    const due = run(...snapshots, [statuses.length * 1000 + 3000, [at("a", last)]]);
    expect(due.flat()).toEqual(want);
  });

  it.each([
    ["idle", "notify_on_idle"],
    ["waiting", "notify_on_waiting"],
    ["error", "notify_on_error"],
  ] as const)("is silent for a session muted for %s", (event, flag) => {
    const status = { idle: "Idle", waiting: "Waiting", error: "Error" }[event] as SessionStatus;
    for (const [value, expected] of [
      [false, []],
      [null, [{ id: "a", event }]],
      [true, [{ id: "a", event }]],
    ] as const) {
      const due = run(
        [0, [at("a", "Running", { [flag]: value })]],
        [1000, [at("a", status, { [flag]: value })]],
        [9000, [at("a", status, { [flag]: value })]],
      );
      expect(due.flat(), `${flag}=${value}`).toEqual(expected);
    }
  });
});

describe("soundDueFor", () => {
  const tracked = (sounded: boolean): StatusSoundState =>
    new Map([["a", { status: "Waiting" as SessionStatus, since: 0, sounded }]]);

  it.each([
    ["sounds an unsounded status", at("a", "Waiting"), "waiting", tracked(false), true],
    ["is silent before the tracker has a baseline", at("a", "Waiting"), "waiting", null, false],
    [
      "is silent for a status that was already there when first seen",
      at("a", "Waiting"),
      "waiting",
      tracked(true),
      false,
    ],
    ["is silent once already sounded", at("a", "Waiting"), "waiting", tracked(true), false],
    ["is silent when the status moved on", at("a", "Running"), "waiting", tracked(false), false],
    [
      "is silent for a muted session",
      at("a", "Waiting", { notify_on_waiting: false }),
      "waiting",
      tracked(false),
      false,
    ],
    ["is silent for an unknown session", undefined, "waiting", tracked(false), false],
  ] as const)("%s", (_label, session, event, prev, play) => {
    const result = soundDueFor(prev, session, event);
    expect(result.play).toBe(play);
    if (play) expect(result.state?.get("a")?.sounded).toBe(true);
  });
});
