import { describe, expect, it } from "vitest";

import { summarizeRateLimits } from "./rateLimitSummary";

const limited = (resets_at: string | null) => ({
  rate_limit: { status: "limited", resets_at, kind: "usage" },
});

describe("summarizeRateLimits (#3514)", () => {
  it("counts parked sessions and picks the soonest reported reset", () => {
    expect(
      summarizeRateLimits([
        limited("2026-06-01T12:00:00Z"),
        { rate_limit: null },
        limited("2026-06-01T09:00:00Z"),
        limited(null),
      ]),
    ).toEqual({ count: 3, resetsAt: "2026-06-01T09:00:00Z" });
  });
});
