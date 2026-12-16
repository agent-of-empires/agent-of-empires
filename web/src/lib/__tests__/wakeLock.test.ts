// @vitest-environment jsdom
import { describe, expect, it, vi } from "vitest";

import { holdScreenWakeLock, wakeLockSupported, type WakeLockNavigatorLike } from "../wakeLock";

function fakeSentinel() {
  const release = vi.fn(async () => {});
  return { released: false, release, addEventListener: vi.fn() };
}

function fakeNavigator(request: (type: "screen") => Promise<ReturnType<typeof fakeSentinel>>) {
  return { wakeLock: { request: vi.fn(request) } } satisfies WakeLockNavigatorLike;
}

function setVisibility(state: DocumentVisibilityState) {
  Object.defineProperty(document, "visibilityState", { configurable: true, get: () => state });
  document.dispatchEvent(new Event("visibilitychange"));
}

describe("holdScreenWakeLock", () => {
  it("does nothing without the API, which is most desktop browsers", () => {
    expect(wakeLockSupported({})).toBe(false);
    const release = holdScreenWakeLock({}, document);
    expect(() => release()).not.toThrow();
  });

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

  it("re-acquires after the page hides, since the platform drops the lock", async () => {
    const sentinel = fakeSentinel();
    const nav = fakeNavigator(async () => sentinel);
    const release = holdScreenWakeLock(nav, document);
    await vi.waitFor(() => expect(nav.wakeLock?.request).toHaveBeenCalledTimes(1));

    setVisibility("hidden");
    expect(nav.wakeLock?.request).toHaveBeenCalledTimes(1);

    // Hiding released the lock behind our back, as browsers do.
    sentinel.released = true;
    setVisibility("visible");
    await vi.waitFor(() => expect(nav.wakeLock?.request).toHaveBeenCalledTimes(2));

    release();
  });

  it("stays quiet when the browser refuses the request", async () => {
    const nav = fakeNavigator(async () => {
      throw new Error("denied");
    });
    const release = holdScreenWakeLock(nav, document);
    await vi.waitFor(() => expect(nav.wakeLock?.request).toHaveBeenCalledTimes(1));
    expect(() => release()).not.toThrow();
  });

  it("releases a lock that arrives after the caller stopped", async () => {
    const sentinel = fakeSentinel();
    let resolveRequest: (value: ReturnType<typeof fakeSentinel>) => void = () => {};
    const nav = fakeNavigator(() => new Promise((resolve) => (resolveRequest = resolve)));
    const release = holdScreenWakeLock(nav, document);

    release();
    resolveRequest(sentinel);
    await vi.waitFor(() => expect(sentinel.release).toHaveBeenCalledTimes(1));
  });
});
