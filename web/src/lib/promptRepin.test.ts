import { describe, expect, it } from "vitest";

import { promptRepinDecision } from "./promptRepin";

/** Feed a sequence of (promptSeq, live, localInflight) observations from a
 *  fresh mount and return which steps asked for a pin. */
function run(steps: Array<[number, boolean, boolean?]>): boolean[] {
  let seen: number | null = null;
  return steps.map(([promptSeq, live, localInflight = false]) => {
    const d = promptRepinDecision({ seen, promptSeq, live, localInflight });
    seen = d.seen;
    return d.pin;
  });
}

describe("promptRepinDecision (#3993)", () => {
  it("ignores hydration bumps: prompts replayed before the socket opens are not submits", () => {
    // Cold open: promptSeq climbs as the replay tail lands, then onopen flips
    // live, then the first real prompt of this session is sent.
    expect(
      run([
        [0, false],
        [12, false],
        [12, true],
        [13, true],
      ]),
    ).toEqual([false, false, false, true]);
  });

  it("pins a prompt this client sent before the socket first opened", () => {
    // sendPrompt dispatches the optimistic row (and bumps promptSeq) before the
    // POST, even before onopen; the in-flight id tells it apart from a replay.
    expect(
      run([
        [12, false],
        [13, false, true],
        [13, true, false],
      ]),
    ).toEqual([false, true, false]);
  });
});
