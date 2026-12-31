// @vitest-environment jsdom
import { describe, expect, it, vi } from "vitest";

import { holdScreenWakeLock, type WakeLockNavigatorLike } from "../wakeLock";

function fakeSentinel() {
  const release = vi.fn(async () => {});
  return { released: false, release, addEventListener: vi.fn() };
}

function fakeNavigator(request: (type: "screen") => Promise<ReturnType<typeof fakeSentinel>>) {
  return { wakeLock: { request: vi.fn(request) } } satisfies WakeLockNavigatorLike;
}

describe("holdScreenWakeLock", () => {
  it("takes the lock once and releases it on stop", async () => {
    // Two acquire calls for one lock would leave the first one unreleased.
    const sentinel = fakeSentinel();
    const nav = fakeNavigator(async () => sentinel);
    const release = holdScreenWakeLock(nav, document);
    await vi.waitFor(() => expect(nav.wakeLock?.request).toHaveBeenCalledTimes(1));
    expect(nav.wakeLock?.request).toHaveBeenCalledWith("screen");

    release();
    expect(sentinel.release).toHaveBeenCalledTimes(1);
  });
});
