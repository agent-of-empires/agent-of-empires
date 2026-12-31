import { expect, it } from "vitest";

import { autoLoadDecision, HISTORY_AUTOLOAD_COOLDOWN_MS, HISTORY_PRELOAD_PX } from "./historyScroll";

const base = {
  scrollTop: 0,
  clientHeight: 500,
  scrollHeight: 5000,
  armed: true,
  canLoadEarlier: true,
  now: 10_000,
  lastLoadAt: 0,
};

it("autoLoadDecision fires once per arming at the top of an overflowing transcript", () => {
  const cases: [string, Partial<typeof base>, { armed: boolean; fire: boolean }][] = [
    ["armed at the top past the cooldown", {}, { armed: false, fire: true }],
    ["away from the top re-arms", { scrollTop: HISTORY_PRELOAD_PX + 1, armed: false }, { armed: true, fire: false }],
    ["no overflow", { scrollHeight: base.clientHeight + HISTORY_PRELOAD_PX }, { armed: true, fire: false }],
    ["disarmed", { armed: false }, { armed: false, fire: false }],
    [
      "within the cooldown",
      { lastLoadAt: base.now - (HISTORY_AUTOLOAD_COOLDOWN_MS - 1) },
      { armed: true, fire: false },
    ],
    ["no older history", { canLoadEarlier: false }, { armed: true, fire: false }],
  ];
  for (const [name, over, expected] of cases) expect(autoLoadDecision({ ...base, ...over }), name).toEqual(expected);
});
