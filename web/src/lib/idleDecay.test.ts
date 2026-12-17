import { describe, expect, it } from "vitest";

import { parseIdleDecayWindowMs } from "./idleDecay";

describe("parseIdleDecayWindowMs", () => {
  it("converts configured minutes to milliseconds", () => {
    expect(parseIdleDecayWindowMs({ theme: { idle_decay_minutes: 5 } })).toBe(5 * 60 * 1000);
  });
});
