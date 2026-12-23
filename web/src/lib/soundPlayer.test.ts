// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";
import { fakeAudio, installFakeAudioContext, playedSounds, soundBytes } from "./__tests__/fakeAudioContext";

const fetchSettings = vi.fn();
const fetchSound = vi.fn();

vi.mock("./api", () => ({
  fetchSettings: (...args: unknown[]) => fetchSettings(...args),
  fetchSound: (...args: unknown[]) => fetchSound(...args),
}));

import { clearSoundCache, holdSounds, leaveSoundType, onSoundBlocked, playSoundFor } from "./soundPlayer";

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

  it("closes its context for a recording and plays nothing meanwhile, then plays again without a tap", async () => {
    const blocked = vi.fn();
    onSoundBlocked(blocked);
    await playSoundFor("idle");
    const bytes = Promise.withResolvers<ArrayBuffer>();
    fetchSound.mockReturnValueOnce(bytes.promise);
    const loading = playSoundFor("error");
    await vi.waitFor(() => expect(fetchSound).toHaveBeenCalledTimes(2));
    holdSounds(true);
    Object.assign(fakeAudio, { state: "closed", resumable: false });
    bytes.resolve(soundBytes("error"));
    expect(await loading).toBe(false);
    fakeAudio.resumable = true;
    expect(fakeAudio.steps).toContain("close");
    window.dispatchEvent(new Event("pointerdown"));
    expect(await playSoundFor("idle")).toBe(false);
    // The one that unlocks the sound after the recording.
    fakeAudio.state = "suspended";
    holdSounds(false);
    expect(await playSoundFor("idle")).toBe(true);
    expect(playedSounds()).toEqual(["idle", "idle"]);
    expect(blocked).not.toHaveBeenCalled();
  });
});

describe("in Safari, where a page's sound can pause the music of other apps", () => {
  const steps = () => fakeAudio.steps.splice(0);
  const tap = () => window.dispatchEvent(new Event("pointerdown"));

  beforeEach(async () => {
    vi.useFakeTimers();
    installFakeAudioContext();
    fetchSettings.mockResolvedValue({ sound: ENABLED });
    fetchSound.mockImplementation(async (event: string) => soundBytes(event));
    clearSoundCache();
    const type = { set: (to: string) => void fakeAudio.steps.push(to) };
    Object.defineProperty(navigator, "audioSession", {
      configurable: true,
      value: Object.defineProperty({}, "type", type),
    });
    // A new context, that no gesture has unlocked.
    fakeAudio.state = "suspended";
    fakeAudio.resumable = false;
    holdSounds(true);
    holdSounds(false);
    await vi.advanceTimersByTimeAsync(1000);
    fakeAudio.resumable = true;
    steps();
  });

  afterEach(() => {
    vi.useRealTimers();
    Reflect.deleteProperty(navigator, "audioSession");
    vi.unstubAllGlobals();
  });

  // Before the others, since the page tells of a missing tap only once.
  it("closes for a recording also while a chime waits for the context, and blames no missing tap", async () => {
    const blocked = vi.fn();
    onTestFinished(onSoundBlocked(blocked));
    fakeAudio.resumable = false;
    const played = playSoundFor("idle");
    await vi.advanceTimersByTimeAsync(0);
    holdSounds(true);
    await vi.advanceTimersByTimeAsync(1000);
    expect(await played).toBe(false);
    expect(steps()).toEqual(["ambient", "resume", "close", "auto"]);
    expect(blocked).not.toHaveBeenCalled();
  });

  it("runs, mixed with them, only while the first tap unlocks it and while a chime plays", async () => {
    tap();
    await vi.advanceTimersByTimeAsync(0);
    expect(steps()).toEqual(["ambient", "resume", "suspend", "auto"]);
    tap();
    expect(steps()).toEqual([]);

    expect(await playSoundFor("idle")).toBe(true);
    await vi.advanceTimersByTimeAsync(1000);
    expect(steps()).toEqual(["ambient", "resume"]);
    await vi.advanceTimersByTimeAsync(500);
    expect(steps()).toEqual(["suspend", "auto"]);
  });

  it("runs on until the last of two chimes ends", async () => {
    await playSoundFor("idle");
    await vi.advanceTimersByTimeAsync(1000);
    await playSoundFor("error");
    steps();
    await vi.advanceTimersByTimeAsync(1400);
    expect(steps()).toEqual([]);
    await vi.advanceTimersByTimeAsync(100);
    expect(steps()).toEqual(["suspend", "auto"]);
  });

  it("goes back when the context never answers, and the next tap unlocks it again", async () => {
    fakeAudio.resumable = false;
    const played = playSoundFor("idle");
    await vi.advanceTimersByTimeAsync(1000);
    expect(await played).toBe(false);
    expect(steps()).toEqual(["ambient", "resume", "suspend", "auto"]);
    tap();
    expect(steps()).toEqual(["ambient", "resume"]);
  });

  it("closes for a recording in the middle of a chime, and leaves the recording's sound alone after it", async () => {
    await playSoundFor("idle");
    steps();
    holdSounds(true);
    expect(steps()).toEqual(["close", "auto"]);
    await vi.advanceTimersByTimeAsync(5000);
    expect(steps()).toEqual([]);
  });

  it.each([
    ["starts", false],
    ["starts and ends", true],
  ])("a chime still loading when a recording %s says nothing about the sound any more", async (_, ends) => {
    const bytes = Promise.withResolvers<ArrayBuffer>();
    fetchSound.mockReturnValueOnce(bytes.promise);
    const played = playSoundFor("idle");
    await vi.advanceTimersByTimeAsync(0);
    holdSounds(true);
    if (ends) holdSounds(false);
    await vi.advanceTimersByTimeAsync(0);
    expect(steps().at(-1)).toBe("auto");
    bytes.resolve(soundBytes("idle"));
    expect(await played).toBe(false);
    expect(steps()).toEqual([]);
  });

  it("keeps running in other browsers, where a tap resumes it when the system suspended it", async () => {
    Reflect.deleteProperty(navigator, "audioSession");
    await playSoundFor("idle");
    await vi.advanceTimersByTimeAsync(5000);
    expect(steps()).toEqual(["resume"]);
    fakeAudio.state = "suspended";
    tap();
    expect(steps()).toEqual(["resume"]);
  });

  it("does not say how its sound mixes while something else records", async () => {
    await playSoundFor("idle");
    steps();
    const done = leaveSoundType();
    expect(steps()).toEqual(["auto"]);
    await playSoundFor("error");
    expect(steps()).toEqual(["resume"]);
    done();
    await playSoundFor("waiting");
    expect(steps()).toEqual(["ambient", "resume"]);
  });
});
