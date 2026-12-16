// @vitest-environment jsdom

import { describe, expect, it, beforeEach, afterEach, vi } from "vitest";
import { renderHook, act } from "@testing-library/react";

const fetchSettings = vi.fn();
const fetchSound = vi.fn();

vi.mock("../lib/api", () => ({
  fetchSettings: (...args: unknown[]) => fetchSettings(...args),
  fetchSound: (...args: unknown[]) => fetchSound(...args),
}));

import { useApprovalSound } from "./useApprovalSound";
import { approvalChimedRecently, clearSoundCache } from "../lib/soundPlayer";
import { installFakeAudioContext, playedSounds, soundBytes } from "../lib/__tests__/fakeAudioContext";

const REPLAY_QUIET_MS = 1500;

async function flushPlayback(): Promise<void> {
  await act(async () => {
    vi.advanceTimersByTime(0);
    for (let i = 0; i < 4; i++) await Promise.resolve();
  });
}

describe("useApprovalSound", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    installFakeAudioContext();
    fetchSettings.mockReset().mockResolvedValue({ sound: { enabled: true, browser_volume: 1.0 } });
    fetchSound.mockReset().mockImplementation(async (event: string) => soundBytes(event));
    clearSoundCache();
  });

  afterEach(() => {
    vi.runOnlyPendingTimers();
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  /** Mount at 0, wait out the replay grace window, then walk through `counts`. */
  async function walk(...counts: number[]) {
    const view = renderHook((p: number) => useApprovalSound(p), { initialProps: 0 });
    await act(async () => {
      vi.advanceTimersByTime(REPLAY_QUIET_MS);
    });
    for (const count of counts) {
      view.rerender(count);
      await flushPlayback();
    }
    return view;
  }

  it("plays the approval sound once per 0 -> >=1 edge after the grace window", async () => {
    await walk(1, 3);
    expect(playedSounds()).toEqual(["approval"]);
    expect(fetchSound).toHaveBeenCalledWith("approval");

    await walk(1, 0, 1);
    expect(playedSounds()).toHaveLength(3);
  });

  it("records the chime for the session so its Waiting sound can be skipped", async () => {
    const view = renderHook((p: number) => useApprovalSound(p, "sess-1"), { initialProps: 0 });
    await act(async () => {
      vi.advanceTimersByTime(REPLAY_QUIET_MS);
    });
    expect(approvalChimedRecently("sess-1")).toBe(false);
    view.rerender(1);
    await flushPlayback();
    expect(approvalChimedRecently("sess-1")).toBe(true);
    expect(approvalChimedRecently("other")).toBe(false);
  });

  it.each([
    ["browser sounds are off", { sound: { enabled: true, browser_enabled: false } }, undefined],
    ["the approval chime is off", { sound: { enabled: true, browser_approval_enabled: false } }, undefined],
    ["sound is disabled", { sound: { enabled: false } }, undefined],
    ["settings have no sound block", {}, undefined],
    ["the sound fetch fails", undefined, () => fetchSound.mockResolvedValue(null)],
  ])("stays silent when %s", async (_label, settings, arrange) => {
    if (settings) fetchSettings.mockResolvedValue(settings);
    arrange?.();
    await walk(1);
    expect(playedSounds()).toHaveLength(0);
  });
});
