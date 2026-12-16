// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, renderHook } from "@testing-library/react";

import { fetchSandboxImageStatus, type SandboxImageStatus } from "../../../lib/api";
import {
  IDLE_RECHECK_MS,
  IMAGE_RECHECK_MS,
  RUNNING_RECHECK_MS,
  sandboxImageStatusLabel,
  useSandboxImageRowStatus,
} from "../useSandboxImageRowStatus";

vi.mock("../../../lib/api", () => ({ fetchSandboxImageStatus: vi.fn() }));
const fetchStatus = vi.mocked(fetchSandboxImageStatus);

const status = (state: Record<string, unknown>) =>
  ({ image: "sb:1", pull: { state: "idle" }, ...state }) as unknown as SandboxImageStatus;

describe("sandboxImageStatusLabel", () => {
  it.each([
    ["an update", status({ state: "available", remote_digest: "sha256:b" }), "Update available"],
    ["the latest image", status({ state: "current" }), "Up to date"],
    ["an image not pulled yet", status({ state: "unknown", reason: "not_pulled" }), "Downloads on launch"],
    ["a pinned image", status({ state: "unknown", reason: "pinned" }), "Update status unknown"],
    ["a failed registry check", status({ state: "check_failed", error: "timeout" }), "Couldn't check for updates"],
    ["an image that isn't configured", { error: "unknown_image" }, "Update status unknown"],
    ["no answer", null, "Update status unknown"],
  ])("labels %s", (_name, reply, label) => {
    expect(sandboxImageStatusLabel(reply)).toBe(label);
  });
});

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

  it("re-checks every 2 s while the image downloads, slows once it ends, and stops when the dialog closes", async () => {
    const running = status({
      state: "current",
      pull: { state: "running", layers_done: 1, layers_known: 7 },
    });
    fetchStatus.mockResolvedValue(running);
    const { result, unmount } = renderHook(() => useSandboxImageRowStatus("sb:1", true));
    await settle();
    expect(fetchStatus).toHaveBeenCalledTimes(1);
    fetchStatus.mockResolvedValue(status({ state: "current", pull: { state: "done" } }));
    await act(async () => vi.advanceTimersByTime(RUNNING_RECHECK_MS));
    expect(fetchStatus.mock.calls.slice(1)).toEqual([["sb:1", { fresh: false }]]);
    expect(result.current?.reply).toMatchObject({ pull: { state: "done" } });
    await act(async () => vi.advanceTimersByTime(RUNNING_RECHECK_MS * 3));
    expect(fetchStatus).toHaveBeenCalledTimes(2);

    fetchStatus.mockResolvedValue(running);
    unmount();
    const { unmount: close } = renderHook(() => useSandboxImageRowStatus("sb:1", true));
    await settle();
    const calls = fetchStatus.mock.calls.length;
    close();
    await act(async () => vi.advanceTimersByTime(IDLE_RECHECK_MS * 3));
    expect(fetchStatus).toHaveBeenCalledTimes(calls);
  });

  it("shows a pull that starts after an idle answer, without reopening the dialog", async () => {
    const { result } = renderHook(() => useSandboxImageRowStatus("sb:1", true));
    await settle();
    expect(result.current?.reply).toMatchObject({ pull: { state: "idle" } });
    fetchStatus.mockResolvedValue(status({ state: "current", pull: { state: "running" } }));
    await act(async () => vi.advanceTimersByTime(IDLE_RECHECK_MS - 1));
    expect(fetchStatus).toHaveBeenCalledTimes(1);
    await act(async () => vi.advanceTimersByTime(1));
    expect(fetchStatus.mock.calls.slice(1)).toEqual([["sb:1", { fresh: false }]]);
    expect(result.current?.reply).toMatchObject({ pull: { state: "running" } });
    await act(async () => vi.advanceTimersByTime(RUNNING_RECHECK_MS));
    expect(fetchStatus, "a running pull isn't followed at 2 s").toHaveBeenCalledTimes(3);
  });

  it.each([
    ["the Daemon can't be reached", null],
    ["the Daemon refuses", { error: "http_502" }],
  ])("keeps showing a running pull and re-checking when %s", async (_name, failure) => {
    const running = status({ state: "current", pull: { state: "running" } });
    fetchStatus.mockResolvedValue(running);
    const { result } = renderHook(() => useSandboxImageRowStatus("sb:1", true));
    await settle();
    fetchStatus.mockResolvedValue(failure as never);
    await act(async () => vi.advanceTimersByTime(RUNNING_RECHECK_MS));
    await act(async () => vi.advanceTimersByTime(RUNNING_RECHECK_MS));
    expect(fetchStatus).toHaveBeenCalledTimes(3);
    expect(result.current?.reply).toBe(running);
    fetchStatus.mockResolvedValue(status({ state: "current", pull: { state: "done" } }));
    await act(async () => vi.advanceTimersByTime(RUNNING_RECHECK_MS));
    expect(result.current?.reply).toMatchObject({ pull: { state: "done" } });
    await act(async () => vi.advanceTimersByTime(RUNNING_RECHECK_MS * 3));
    expect(fetchStatus).toHaveBeenCalledTimes(4);
  });

  it("asks for the default image when none is set, and not at all while disabled", async () => {
    const { result, rerender } = renderHook(({ enabled }) => useSandboxImageRowStatus("", enabled), {
      initialProps: { enabled: false },
    });
    await settle();
    expect(fetchStatus).not.toHaveBeenCalled();
    rerender({ enabled: true });
    await settle();
    expect(fetchStatus.mock.calls).toEqual([[undefined, { fresh: true }]]);
    expect(result.current?.label).toBe("Up to date");
  });

  it("drops the previous profile's reply on a profile switch, until the new profile's check answers", async () => {
    fetchStatus.mockResolvedValueOnce(status({ state: "available", remote_digest: "sha256:b" }));
    const { result, rerender } = renderHook(({ profile }) => useSandboxImageRowStatus("", true, profile), {
      initialProps: { profile: "work" },
    });
    await settle();
    expect(result.current?.label).toBe("Update available");

    let answerSecond: (s: SandboxImageStatus) => void = () => {};
    fetchStatus.mockReturnValueOnce(new Promise((resolve) => (answerSecond = resolve)));
    rerender({ profile: "home" });
    // The debounced request has not even been sent: work's "available" must not stand for home.
    expect(result.current).toBeNull();
    await act(async () => vi.advanceTimersByTime(IMAGE_RECHECK_MS));
    expect(fetchStatus.mock.calls.slice(1)).toEqual([[undefined, { fresh: false, profile: "home" }]]);
    // Sent but unanswered.
    expect(result.current).toBeNull();
    await act(async () => answerSecond(status({ state: "current" })));
    expect(result.current?.label).toBe("Up to date");
  });

  it("waits for typing to stop while the first check is pending, and drops that late answer", async () => {
    let answerFirst: (s: SandboxImageStatus) => void = () => {};
    fetchStatus.mockReturnValueOnce(new Promise((resolve) => (answerFirst = resolve)));
    const { result, rerender } = renderHook(({ image }) => useSandboxImageRowStatus(image, true), {
      initialProps: { image: "sb:1" },
    });
    for (const image of ["sb:2", "sb:22", "sb:222"]) rerender({ image });
    await settle();
    expect(fetchStatus).toHaveBeenCalledTimes(1);
    await act(async () => vi.advanceTimersByTime(IMAGE_RECHECK_MS));
    // Nothing was answered yet, so the one re-check still skips the cache.
    expect(fetchStatus.mock.calls.slice(1)).toEqual([["sb:222", { fresh: true }]]);
    expect(result.current?.label).toBe("Up to date");
    // The first image's answer lands last and changes nothing.
    await act(async () => answerFirst(status({ state: "available", remote_digest: "sha256:b" })));
    expect(result.current?.label).toBe("Up to date");
  });
});
