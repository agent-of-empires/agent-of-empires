// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, renderHook } from "@testing-library/react";

import { fetchSandboxImageStatus, type SandboxImageStatus } from "../../../lib/api";
import { IMAGE_RECHECK_MS, useSandboxImageRowStatus } from "../useSandboxImageRowStatus";

vi.mock("../../../lib/api", () => ({ fetchSandboxImageStatus: vi.fn() }));
const fetchStatus = vi.mocked(fetchSandboxImageStatus);

const status = (state: Record<string, unknown>) =>
  ({ image: "sb:1", pull: { state: "idle" }, ...state }) as unknown as SandboxImageStatus;

describe("useSandboxImageRowStatus", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    fetchStatus.mockReset().mockResolvedValue(status({ state: "current" }));
  });
  afterEach(() => {
    cleanup();
    vi.useRealTimers();
  });

  const settle = () => act(async () => {});

  it("asks fresh on open, then re-checks an edited image once typing stops, from the cache", async () => {
    const { result, rerender } = renderHook(({ image }) => useSandboxImageRowStatus(image, true), {
      initialProps: { image: "sb:1" },
    });
    await settle();
    expect(fetchStatus.mock.calls).toEqual([["sb:1", { fresh: true }]]);
    expect(result.current?.label).toBe("Up to date");

    fetchStatus.mockResolvedValue({ error: "unknown_image" });
    rerender({ image: "sb:2" });
    rerender({ image: "sb:22" });
    // The old image's label doesn't stand for the new one.
    expect(result.current).toBeNull();
    await act(async () => vi.advanceTimersByTime(IMAGE_RECHECK_MS - 1));
    expect(fetchStatus).toHaveBeenCalledTimes(1);
    await act(async () => vi.advanceTimersByTime(1));
    expect(fetchStatus.mock.calls.slice(1)).toEqual([["sb:22", { fresh: false }]]);
    expect(result.current?.label).toBe("Update status unknown");
  });
});
