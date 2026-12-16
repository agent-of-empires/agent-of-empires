import { describe, expect, it } from "vitest";

import { lateFailure } from "./lateFailure";

describe("lateFailure", () => {
  it.each([
    ["the newest submission", { newest: true, newestFailed: false, formOpen: true }, "show"],
    ["an older one while the newer is still out", { newest: false, newestFailed: false, formOpen: true }, "park"],
    ["an older one after the newer closed its form", { newest: false, newestFailed: false, formOpen: false }, "show"],
    ["an older one after the newer failed", { newest: false, newestFailed: true, formOpen: true }, "drop"],
  ] as const)("%s", (_label, state, want) => {
    expect(lateFailure(state)).toBe(want);
  });
});
