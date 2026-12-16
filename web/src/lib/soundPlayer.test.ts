// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fakeAudio, installFakeAudioContext, playedSounds, soundBytes } from "./__tests__/fakeAudioContext";

const fetchSettings = vi.fn();
const fetchSound = vi.fn();

vi.mock("./api", () => ({
  fetchSettings: (...args: unknown[]) => fetchSettings(...args),
  fetchSound: (...args: unknown[]) => fetchSound(...args),
}));

import { clearSoundCache, onSoundBlocked, playSoundFor } from "./soundPlayer";

const ENABLED = { enabled: true, browser_enabled: true, browser_volume: 1 };

describe("playSoundFor", () => {
  beforeEach(() => {
    installFakeAudioContext();
    fetchSettings.mockReset().mockResolvedValue({ sound: ENABLED });
    fetchSound.mockReset().mockImplementation(async (event: string) => soundBytes(event));
    clearSoundCache();
  });

  afterEach(() => {
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it.each([
    ["the event is switched off", { browser_idle_enabled: false }, {}, false],
    ["another event is switched off", { browser_error_enabled: false }, {}, true],
    [
      "other_sessions and the session is open",
      { browser_scope: "other_sessions" },
      { sessionIds: ["a"], activeSessionId: () => "a" },
      false,
    ],
    [
      "other_sessions and another session is open",
      { browser_scope: "other_sessions" },
      { sessionIds: ["a"], activeSessionId: () => "b" },
      true,
    ],
    [
      "other_sessions and none is open",
      { browser_scope: "other_sessions" },
      { sessionIds: ["a"], activeSessionId: () => null },
      true,
    ],
    ["hidden_tab and the tab is visible", { browser_scope: "hidden_tab" }, {}, false],
  ])("honors the per-event and scope settings when %s", async (_label, extra, context, plays) => {
    fetchSettings.mockResolvedValue({ sound: { ...ENABLED, ...extra } });
    expect(await playSoundFor("idle", context)).toBe(plays);
  });

  it("stays silent until the page is interacted with, and says so once", async () => {
    fakeAudio.state = "suspended";
    fakeAudio.resumable = false;
    const blocked = vi.fn();
    const stop = onSoundBlocked(blocked);
    expect(await playSoundFor("idle")).toBe(false);
    expect(await playSoundFor("waiting")).toBe(false);
    expect(blocked).toHaveBeenCalledTimes(1);
    stop();

    // A gesture resumes the context, so the next sound plays.
    fakeAudio.resumable = true;
    window.dispatchEvent(new Event("pointerdown"));
    await vi.waitFor(() => expect(fakeAudio.state).toBe("running"));
    expect(await playSoundFor("idle")).toBe(true);
    expect(playedSounds()).toEqual(["idle"]);

    // The system suspends it again; the next gesture, not a later sound, resumes it.
    fakeAudio.state = "suspended";
    window.dispatchEvent(new Event("pointerdown"));
    await vi.waitFor(() => expect(fakeAudio.state).toBe("running"));
    fakeAudio.resumable = false;
    expect(await playSoundFor("idle")).toBe(true);
    expect(playedSounds()).toEqual(["idle", "idle"]);
  });
});
