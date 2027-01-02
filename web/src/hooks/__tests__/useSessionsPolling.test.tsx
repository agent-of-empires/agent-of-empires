// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";
import { renderHook, act, cleanup } from "@testing-library/react";

vi.mock("../../lib/api", () => ({ fetchSessions: vi.fn() }));

import { useSessions } from "../useSessions";
import { fetchSessions, type SessionsEnvelope, type RuntimeCursor } from "../../lib/api";
import {
  isServerDown,
  onDaemonChanged,
  noteAuthRejection,
  onServerDownChange,
  setAuthLockout,
  setServerDown,
  useAuthLockout,
} from "../../lib/connectionState";
import { RESUME_DIAL_GRACE_MS, RESUME_HIDDEN_MIN_MS } from "../domEvents";
import { READ_RETRY_PAUSE_MS } from "../../lib/readRetry";

const GAP = 3000;
const DEADLINE = 15000;
const cursor = (revision: bigint, epoch = "boot"): RuntimeCursor => ({ epoch, revision });
const envelope = (ids: string[], revision = 10n, epoch = "boot"): SessionsEnvelope => ({
  sessions: ids.map((id) => ({ id, branch: null })) as SessionsEnvelope["sessions"],
  workspace_ordering: ids,
  cursor: cursor(revision, epoch),
});
const ids = (result: { current: { sessions: { id: string }[] } }) => result.current.sessions.map((s) => s.id);
async function settle(ms = 0) {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(ms);
  });
}

beforeEach(() => {
  vi.useFakeTimers();
  vi.mocked(fetchSessions).mockReset();
  setAuthLockout(null);
  setServerDown(false);
});
afterEach(() => {
  cleanup();
  Reflect.deleteProperty(document, "visibilityState");
  setAuthLockout(null);
  vi.clearAllTimers();
  vi.useRealTimers();
  setServerDown(false);
});

describe("useSessions polling", () => {
  it("notifies read subscribers for an unchanged admitted snapshot, not an older one", async () => {
    vi.mocked(fetchSessions)
      .mockResolvedValueOnce(envelope(["A"], 10n))
      .mockResolvedValueOnce(envelope(["A"], 9n))
      .mockResolvedValue(envelope(["A"], 10n));
    const { result } = renderHook(() => useSessions());
    await settle();
    const original = result.current;
    const read = vi.fn();
    const off = result.current.onSessionRead(read);
    await settle(GAP);
    expect(read).not.toHaveBeenCalled();
    await settle(GAP);
    expect(read).toHaveBeenCalledWith(original.sessions, expect.any(Number));
    expect(result.current).toBe(original);
    off();
    await settle(GAP);
    expect(read).toHaveBeenCalledTimes(1);
  });

  it("aborts every deadline, marks offline, and starts exactly one successor", async () => {
    const signals: AbortSignal[] = [];
    let active = 0;
    let peak = 0;
    vi.mocked(fetchSessions).mockImplementation(
      (signal) =>
        new Promise((resolve) => {
          signals.push(signal!);
          peak = Math.max(peak, ++active);
          signal!.addEventListener(
            "abort",
            () => {
              active--;
              resolve(null);
            },
            { once: true },
          );
        }),
    );
    const { result, unmount } = renderHook(() => useSessions());
    for (let i = 0; i < 3; i++) {
      await settle(DEADLINE);
      expect(signals[i]!.aborted).toBe(true);
      expect(active).toBe(0);
      expect(result.current.loaded).toBe(true);
      expect(result.current.error).toBe(true);
      expect(isServerDown()).toBe(true);
      await settle(GAP);
      expect(signals).toHaveLength(i + 2);
    }
    expect(peak).toBe(1);
    unmount();
    expect(signals.at(-1)!.aborted).toBe(true);
    await settle(DEADLINE + GAP);
    expect(signals).toHaveLength(4);
  });

  it("retains rows and ordering on timeout, recovers, and rejects the FIRST expired transport's late answer", async () => {
    const stale = Promise.withResolvers<SessionsEnvelope>();
    vi.mocked(fetchSessions)
      .mockResolvedValueOnce(envelope(["initial"]))
      .mockImplementationOnce(() => stale.promise)
      .mockResolvedValue(envelope(["fresh"], 12n));
    const { result } = renderHook(() => useSessions());
    await settle();
    await settle(GAP + DEADLINE);
    expect(ids(result)).toEqual(["initial"]);
    expect(result.current.workspaceOrdering).toEqual(["initial"]);
    expect(result.current.error).toBe(true);
    expect(vi.mocked(fetchSessions).mock.calls[1]![0]!.aborted).toBe(true);
    await settle(GAP);
    expect(ids(result)).toEqual(["fresh"]);
    expect(result.current.error).toBe(false);
    expect(isServerDown()).toBe(false);
    await act(async () => stale.resolve(envelope(["stale"], 99n)));
    expect(ids(result)).toEqual(["fresh"]);
  });

  it.each([
    { name: "no read failed", failures: 0, signals: [] },
    { name: "the second try hid the failed read", failures: 1, signals: [true] },
    { name: "the Daemon was reported down", failures: 2, signals: [false, true] },
    { name: "the failed read was refused for sign-in", failures: 1, refused: true, signals: [] },
  ])(
    "the first epoch counts as a possible restart only after a failed read: $name",
    async ({ failures, refused, signals }) => {
      const seen: boolean[] = [];
      onTestFinished(onDaemonChanged((restarted) => seen.push(restarted)));
      for (let i = 0; i < failures; i++) {
        vi.mocked(fetchSessions).mockImplementationOnce(async (signal) => {
          if (refused) noteAuthRejection(signal);
          return null;
        });
      }
      vi.mocked(fetchSessions).mockResolvedValue(envelope(["a"]));
      const { result } = renderHook(() => useSessions());
      await settle();
      await settle(GAP);
      await settle(GAP);
      expect(ids(result)).toEqual(["a"]);
      expect(seen).toEqual(signals);
    },
  );

  it.each([
    { name: "a redial that drops a hanging first read", redial: true, signals: [] },
    { name: "a first read that hangs until its deadline", redial: false, signals: [false, true] },
  ])("$name reports a possible restart only when the read failed", async ({ redial, signals }) => {
    const seen: boolean[] = [];
    onTestFinished(onDaemonChanged((restarted) => seen.push(restarted)));
    vi.mocked(fetchSessions)
      .mockImplementationOnce(
        (signal) => new Promise((resolve) => signal!.addEventListener("abort", () => resolve(null), { once: true })),
      )
      .mockResolvedValue(envelope(["a"]));
    const { result } = renderHook(() => useSessions());
    await settle();
    if (redial) act(() => void window.dispatchEvent(new Event("online")));
    await settle(redial ? 0 : DEADLINE + GAP);
    expect(vi.mocked(fetchSessions).mock.calls[0]![0]!.aborted).toBe(true);
    expect(ids(result)).toEqual(["a"]);
    expect(seen).toEqual(signals);
  });

  it("retry drops a hanging read and reads now, and the dropped read's deadline and late answer never land", async () => {
    const hung = Promise.withResolvers<SessionsEnvelope | null>();
    vi.mocked(fetchSessions)
      .mockResolvedValueOnce(envelope(["initial"], 1n))
      .mockImplementationOnce(() => hung.promise)
      .mockResolvedValueOnce(envelope(["fresh"], 3n))
      .mockImplementation(() => new Promise(() => {}));
    const { result } = renderHook(() => useSessions());
    await settle();
    await settle(GAP);
    expect(fetchSessions).toHaveBeenCalledTimes(2);

    // Try again redials first, and the redial's resync queues a refresh behind the hanging read.
    act(() => {
      result.current.refresh();
      result.current.retry();
    });
    expect(fetchSessions).toHaveBeenCalledTimes(3);
    expect(vi.mocked(fetchSessions).mock.calls[1]![0]!.aborted).toBe(true);
    await settle();
    expect(ids(result)).toEqual(["fresh"]);
    // The queued refresh went with the dropped read: the next read is the poll's.
    expect(fetchSessions).toHaveBeenCalledTimes(3);
    await settle(GAP - 1);
    expect(fetchSessions).toHaveBeenCalledTimes(3);
    await act(async () => hung.resolve(envelope(["stale"], 9n)));
    expect(ids(result)).toEqual(["fresh"]);

    // Past the dropped read's deadline, before the next poll's own.
    await settle(DEADLINE + 1 - (GAP - 1));
    expect(result.current.error).toBe(false);
    expect(isServerDown()).toBe(false);
  });

  it.each(["visibilitychange", "pageshow"])(
    "a page returning from a long hide (%s) drops a hanging read and reads now, before any banner shows",
    async (wake) => {
      vi.mocked(fetchSessions)
        .mockResolvedValueOnce(envelope(["initial"], 1n))
        .mockImplementationOnce(() => new Promise(() => {}))
        .mockResolvedValue(envelope(["fresh"], 3n));
      const { result } = renderHook(() => useSessions());
      await settle();
      await settle(GAP);
      expect(fetchSessions).toHaveBeenCalledTimes(2);
      expect(isServerDown()).toBe(false);

      act(() => {
        Object.defineProperty(document, "visibilityState", { configurable: true, value: "hidden" });
        document.dispatchEvent(new Event("visibilitychange"));
        Object.defineProperty(document, "visibilityState", { configurable: true, value: "visible" });
      });
      await settle(RESUME_HIDDEN_MIN_MS);
      act(() => {
        if (wake === "visibilitychange") document.dispatchEvent(new Event("visibilitychange"));
        else window.dispatchEvent(new Event("pageshow"));
      });
      expect(fetchSessions).toHaveBeenCalledTimes(3);
      expect(vi.mocked(fetchSessions).mock.calls[1]![0]!.aborted).toBe(true);
      await settle();
      expect(ids(result)).toEqual(["fresh"]);
      expect(isServerDown()).toBe(false);
    },
  );

  it("a page returning from a short hide drops the hanging read and reads now", async () => {
    vi.mocked(fetchSessions)
      .mockResolvedValueOnce(envelope(["initial"], 1n))
      .mockImplementationOnce(() => new Promise(() => {}))
      .mockResolvedValue(envelope(["fresh"], 3n));
    const { result } = renderHook(() => useSessions());
    await settle();
    await settle(GAP);
    expect(fetchSessions).toHaveBeenCalledTimes(2);

    act(() => {
      Object.defineProperty(document, "visibilityState", { configurable: true, value: "hidden" });
      document.dispatchEvent(new Event("visibilitychange"));
      Object.defineProperty(document, "visibilityState", { configurable: true, value: "visible" });
    });
    await settle(RESUME_HIDDEN_MIN_MS - 1);
    act(() => document.dispatchEvent(new Event("visibilitychange")));
    expect(fetchSessions).toHaveBeenCalledTimes(3);
    expect(vi.mocked(fetchSessions).mock.calls[1]![0]!.aborted).toBe(true);
    await settle();
    expect(ids(result)).toEqual(["fresh"]);
  });

  it("a resume burst within RESUME_DIAL_GRACE_MS yields exactly one new read", async () => {
    vi.mocked(fetchSessions)
      .mockResolvedValueOnce(envelope(["initial"], 1n))
      .mockImplementation(() => new Promise(() => {}));
    renderHook(() => useSessions());
    await settle();
    await settle(GAP);
    expect(fetchSessions).toHaveBeenCalledTimes(2);
    await settle(RESUME_DIAL_GRACE_MS);
    expect(fetchSessions).toHaveBeenCalledTimes(2);

    act(() => {
      Object.defineProperty(document, "visibilityState", { configurable: true, value: "hidden" });
      document.dispatchEvent(new Event("visibilitychange"));
      Object.defineProperty(document, "visibilityState", { configurable: true, value: "visible" });
      document.dispatchEvent(new Event("visibilitychange"));
    });
    expect(fetchSessions).toHaveBeenCalledTimes(3);
    expect(vi.mocked(fetchSessions).mock.calls[1]![0]!.aborted).toBe(true);
    await settle(RESUME_DIAL_GRACE_MS - 1);
    act(() => window.dispatchEvent(new Event("pageshow")));
    expect(fetchSessions).toHaveBeenCalledTimes(3);
  });

  it("a resume with no read in flight and the Daemon up starts a fresh read", async () => {
    vi.mocked(fetchSessions)
      .mockResolvedValueOnce(envelope(["initial"], 1n))
      .mockResolvedValue(envelope(["fresh"], 2n));
    const { result } = renderHook(() => useSessions());
    await settle();
    expect(fetchSessions).toHaveBeenCalledTimes(1);
    await settle(RESUME_DIAL_GRACE_MS);

    act(() => window.dispatchEvent(new Event("pageshow")));
    expect(fetchSessions).toHaveBeenCalledTimes(2);
    await settle();
    expect(ids(result)).toEqual(["fresh"]);
  });

  it("dedupes a resume right after a read started", async () => {
    vi.mocked(fetchSessions).mockResolvedValue(envelope(["initial"], 1n));
    renderHook(() => useSessions());
    await settle();
    expect(fetchSessions).toHaveBeenCalledTimes(1);

    act(() => window.dispatchEvent(new Event("pageshow")));
    expect(fetchSessions).toHaveBeenCalledTimes(1);
  });

  it("a resume when the Daemon is down redials and a successful probe clears the down state", async () => {
    // Establish serverDown = true: initial reads must both fail.
    // Use a promise resolver so the resume redial can succeed on cue.
    const probe = Promise.withResolvers<SessionsEnvelope | null>();
    vi.mocked(fetchSessions)
      .mockResolvedValueOnce(null) // initial read attempt 1
      .mockResolvedValueOnce(null) // initial read attempt 2 (immediate repeat)
      .mockImplementationOnce(() => probe.promise) // resume redial probe
      .mockResolvedValue(null); // subsequent polls
    const { result } = renderHook(() => useSessions());
    await settle(); // the initial read fails twice → serverDown = true
    expect(isServerDown()).toBe(true);
    expect(fetchSessions).toHaveBeenCalledTimes(2);

    // Dispatch pageshow while visible and within grace window of last read start.
    // With the fix (isServerDown() true), the resume is NOT deduped → redial starts.
    Object.defineProperty(document, "visibilityState", { configurable: true, value: "visible" });
    act(() => window.dispatchEvent(new Event("pageshow")));
    // The redial probe has started (fetch call #3); it hangs until resolve().
    expect(fetchSessions).toHaveBeenCalledTimes(3); // 2 initial fails + 1 redial

    // The redial probe now resolves successfully, clearing the stale down state.
    await act(async () => probe.resolve(envelope(["fresh"], 2n)));
    await settle();

    expect(isServerDown()).toBe(false);
    expect(result.current.error).toBe(false);
    expect(ids(result)).toEqual(["fresh"]);
  });

  it("keeps the first down-state recovery probe when a resume burst follows (visibilitychange then pageshow)", async () => {
    const probe = Promise.withResolvers<SessionsEnvelope | null>();
    vi.mocked(fetchSessions)
      .mockResolvedValueOnce(null)
      .mockResolvedValueOnce(null)
      .mockImplementationOnce(() => probe.promise)
      .mockResolvedValue(null);
    const { result } = renderHook(() => useSessions());
    await settle();
    expect(isServerDown()).toBe(true);
    expect(fetchSessions).toHaveBeenCalledTimes(2);

    Object.defineProperty(document, "visibilityState", { configurable: true, value: "visible" });
    act(() => document.dispatchEvent(new Event("visibilitychange")));
    expect(fetchSessions).toHaveBeenCalledTimes(3);

    // The following pageshow must not abort the probe that is still pending.
    act(() => window.dispatchEvent(new Event("pageshow")));
    expect(fetchSessions).toHaveBeenCalledTimes(3);
    expect(vi.mocked(fetchSessions).mock.calls[2]![0]!.aborted).toBe(false);

    await act(async () => probe.resolve(envelope(["fresh"], 2n)));
    await settle();
    expect(isServerDown()).toBe(false);
    expect(result.current.error).toBe(false);
    expect(ids(result)).toEqual(["fresh"]);
  });

  it("an online event within RESUME_DIAL_GRACE_MS of a read starting drops it and reads now", async () => {
    vi.mocked(fetchSessions)
      .mockResolvedValueOnce(envelope(["initial"], 1n))
      .mockImplementationOnce(() => new Promise(() => {}))
      .mockResolvedValue(envelope(["fresh"], 3n));
    const { result } = renderHook(() => useSessions());
    await settle();
    await settle(GAP);
    expect(fetchSessions).toHaveBeenCalledTimes(2);

    act(() => window.dispatchEvent(new Event("online")));
    expect(fetchSessions).toHaveBeenCalledTimes(3);
    expect(vi.mocked(fetchSessions).mock.calls[1]![0]!.aborted).toBe(true);
    await settle();
    expect(ids(result)).toEqual(["fresh"]);
  });

  it("retries an unreachable read whose deadline expired while the page was hidden", async () => {
    vi.mocked(fetchSessions)
      .mockResolvedValueOnce(envelope(["initial"], 1n))
      .mockImplementationOnce(() => new Promise(() => {}))
      .mockResolvedValueOnce(envelope(["fresh"], 3n))
      .mockImplementation(() => new Promise(() => {}));
    const { result } = renderHook(() => useSessions());
    await settle();
    await settle(GAP);
    expect(fetchSessions).toHaveBeenCalledTimes(2);

    act(() => {
      Object.defineProperty(document, "visibilityState", { configurable: true, value: "hidden" });
      document.dispatchEvent(new Event("visibilitychange"));
    });
    await settle(DEADLINE + 1);
    expect(isServerDown()).toBe(true);

    act(() => {
      Object.defineProperty(document, "visibilityState", { configurable: true, value: "visible" });
      document.dispatchEvent(new Event("visibilitychange"));
    });
    expect(fetchSessions).toHaveBeenCalledTimes(3);
    await settle();
    expect(ids(result)).toEqual(["fresh"]);
    expect(isServerDown()).toBe(false);
  });

  it("retries a hanging read on pageshow after pagehide without a visibilitychange", async () => {
    vi.mocked(fetchSessions)
      .mockResolvedValueOnce(envelope(["initial"], 1n))
      .mockImplementationOnce(() => new Promise(() => {}))
      .mockResolvedValue(envelope(["fresh"], 3n));
    const { result } = renderHook(() => useSessions());
    await settle();
    await settle(GAP);

    act(() => window.dispatchEvent(new Event("pagehide")));
    await settle(RESUME_HIDDEN_MIN_MS);
    act(() => window.dispatchEvent(new Event("pageshow")));

    expect(fetchSessions).toHaveBeenCalledTimes(3);
    expect(vi.mocked(fetchSessions).mock.calls[1]![0]!.aborted).toBe(true);
    await settle();
    expect(ids(result)).toEqual(["fresh"]);
  });

  it("reads once more at once when a read fails, and marks the Daemon down only when that fails too", async () => {
    vi.mocked(fetchSessions)
      .mockResolvedValueOnce(envelope(["initial"], 1n))
      .mockResolvedValueOnce(null)
      .mockResolvedValueOnce(envelope(["fresh"], 2n))
      .mockResolvedValue(null);
    const { result } = renderHook(() => useSessions());
    const downs: boolean[] = [];
    const stop = onServerDownChange((down) => downs.push(down));
    await settle();
    await settle(GAP);
    expect(ids(result)).toEqual(["fresh"]);
    expect(downs).toEqual([]);

    await settle(GAP);
    expect(fetchSessions).toHaveBeenCalledTimes(5);
    expect(downs).toEqual([true]);
    stop();
  });

  it("gives a returning phone a pause before a failed read marks the Daemon down", async () => {
    // The page returns, its redial fails before the network is back, and the paused repeat answers.
    vi.mocked(fetchSessions)
      .mockResolvedValueOnce(envelope(["initial"], 1n))
      .mockImplementationOnce(() => new Promise(() => {}))
      .mockResolvedValueOnce(null)
      .mockResolvedValue(envelope(["fresh"], 2n));
    const { result } = renderHook(() => useSessions());
    const downs: boolean[] = [];
    const stop = onServerDownChange((down) => downs.push(down));
    await settle();
    await settle(GAP);
    await settle(RESUME_DIAL_GRACE_MS);
    act(() => window.dispatchEvent(new Event("pageshow")));
    await settle();
    expect(isServerDown()).toBe(false);
    expect(ids(result)).toEqual(["initial"]);
    await settle(READ_RETRY_PAUSE_MS);
    expect(ids(result)).toEqual(["fresh"]);
    expect(downs).toEqual([]);
    stop();
  });

  it("does not mark the Daemon down when a failed read was an auth rejection (401/429)", async () => {
    vi.mocked(fetchSessions).mockImplementation(async (signal) => {
      noteAuthRejection(signal);
      return null;
    });
    const { result } = renderHook(() => useSessions());
    await settle();
    expect(fetchSessions).toHaveBeenCalledTimes(1);
    expect(result.current.error).toBe(true);
    expect(isServerDown()).toBe(false);
  });

  it("does not retry an auth-rejected read or clear its lockout", async () => {
    setAuthLockout({ message: "Too many failed attempts. Try again in 60 seconds.", retryAfterSecs: 60 });
    vi.mocked(fetchSessions).mockImplementation(async (signal) => {
      noteAuthRejection(signal);
      return null;
    });
    const { result } = renderHook(() => {
      const sessions = useSessions();
      return { error: sessions.error, lockout: useAuthLockout() };
    });
    await settle();
    expect(fetchSessions).toHaveBeenCalledTimes(1);
    expect(result.current.error).toBe(true);
    expect(isServerDown()).toBe(false);
    expect(result.current.lockout?.message).toBe("Too many failed attempts. Try again in 60 seconds.");
  });

  it("marks a connectivity failure down even when an unrelated request was auth-rejected", async () => {
    vi.mocked(fetchSessions).mockImplementation(async () => {
      noteAuthRejection(new AbortController().signal);
      return null;
    });
    const { result } = renderHook(() => useSessions());
    await settle();
    expect(result.current.error).toBe(true);
    expect(isServerDown()).toBe(true);
  });
  describe("connectivity independently of canonical admission", () => {
    it.each(["boot", "previous"])(
      "clears offline on a valid stale %s response without regressing state",
      async (staleEpoch) => {
        vi.mocked(fetchSessions)
          .mockResolvedValueOnce(envelope(["A", "B"], 10n, "previous"))
          .mockResolvedValue(envelope(["A", "B"]));
        const { result } = renderHook(() => useSessions());
        await settle();
        await settle(GAP);
        act(() =>
          result.current.applySessionMutation({
            session: { ...result.current.sessions[1]!, branch: "green" },
            cursor: cursor(12n),
          }),
        );
        vi.mocked(fetchSessions).mockResolvedValueOnce(null).mockResolvedValueOnce(null);
        await settle(GAP);
        expect(result.current.error).toBe(true);
        expect(isServerDown()).toBe(true);
        vi.mocked(fetchSessions).mockResolvedValueOnce(
          envelope(["B", "A"], staleEpoch === "boot" ? 11n : 99n, staleEpoch),
        );
        await settle(GAP);
        expect(result.current.error).toBe(false);
        expect(isServerDown()).toBe(false);
        expect(result.current.recoveryCurrentIds).toEqual([]);
        expect(ids(result)).toEqual(["A", "B"]);
        expect(result.current.workspaceOrdering).toEqual(["A", "B"]);
        expect(result.current.observedById).toEqual({ A: cursor(10n), B: cursor(12n) });
        expect(result.current.sessions[1]!.branch).toBe("green");
      },
    );
  });

  it("clears a stale auth lockout when a connectivity failure marks the Daemon down", async () => {
    setAuthLockout({ message: "Too many failed attempts. Try again in 60 seconds.", retryAfterSecs: 60 });
    vi.mocked(fetchSessions).mockResolvedValue(null);
    const { result } = renderHook(() => {
      const sessions = useSessions();
      return { error: sessions.error, lockout: useAuthLockout() };
    });
    await settle();
    expect(result.current.error).toBe(true);
    expect(isServerDown()).toBe(true);
    expect(result.current.lockout).toBeNull();
  });

  it("marks the Daemon down at the first read's deadline when its repeat hangs", async () => {
    vi.mocked(fetchSessions)
      .mockImplementationOnce(() => new Promise((resolve) => setTimeout(() => resolve(null), DEADLINE - 1000)))
      .mockImplementationOnce(
        (signal) => new Promise((resolve) => signal!.addEventListener("abort", () => resolve(null), { once: true })),
      )
      .mockResolvedValue(envelope(["fresh"]));
    const { result } = renderHook(() => useSessions());
    await settle(DEADLINE - 1);
    expect(fetchSessions).toHaveBeenCalledTimes(2);
    expect(isServerDown()).toBe(false);
    await settle(1);
    expect(isServerDown()).toBe(true);
    expect(fetchSessions).toHaveBeenCalledTimes(2);
    await settle(GAP);
    expect(ids(result)).toEqual(["fresh"]);
    expect(isServerDown()).toBe(false);
  });

  it("a returning network drops a hanging read and reads now, before any banner shows", async () => {
    vi.mocked(fetchSessions)
      .mockResolvedValueOnce(envelope(["initial"], 1n))
      .mockImplementationOnce(() => new Promise(() => {}))
      .mockResolvedValueOnce(envelope(["fresh"], 3n))
      .mockImplementation(() => new Promise(() => {}));
    const { result } = renderHook(() => useSessions());
    await settle();
    await settle(GAP);
    expect(fetchSessions).toHaveBeenCalledTimes(2);
    expect(isServerDown()).toBe(false);
    await settle(RESUME_DIAL_GRACE_MS);

    act(() => window.dispatchEvent(new Event("offline")));
    expect(fetchSessions).toHaveBeenCalledTimes(2);
    act(() => window.dispatchEvent(new Event("online")));
    expect(fetchSessions).toHaveBeenCalledTimes(3);
    expect(vi.mocked(fetchSessions).mock.calls[1]![0]!.aborted).toBe(true);
    await settle();
    expect(ids(result)).toEqual(["fresh"]);
    expect(isServerDown()).toBe(false);
  });

  it("watchdog retries after a wall-clock jump with no visibilitychange", async () => {
    vi.mocked(fetchSessions).mockResolvedValue(envelope(["initial"], 1n));
    renderHook(() => useSessions());
    await settle();
    expect(fetchSessions).toHaveBeenCalledTimes(1);

    vi.setSystemTime(Date.now() + 6000);
    await settle(1000);
    expect(fetchSessions).toHaveBeenCalledTimes(2);
  });

  it("watchdog leaves a hidden page's in-flight read alone, and its return redials", async () => {
    const intervalSpy = vi.spyOn(globalThis, "setInterval");
    vi.mocked(fetchSessions)
      .mockResolvedValueOnce(envelope(["initial"], 1n))
      .mockImplementationOnce(() => new Promise(() => {}))
      .mockResolvedValue(envelope(["fresh"], 3n));
    const { result } = renderHook(() => useSessions());
    await settle();
    await settle(GAP);
    expect(fetchSessions).toHaveBeenCalledTimes(2);
    const watchdog = intervalSpy.mock.calls.find((call) => call[1] === 1000)?.[0] as (() => void) | undefined;
    expect(watchdog).toBeTypeOf("function");

    // A throttled background tab's ticks arrive a minute apart; neither may drop the read in flight.
    act(() => {
      Object.defineProperty(document, "visibilityState", { configurable: true, value: "hidden" });
      document.dispatchEvent(new Event("visibilitychange"));
      vi.setSystemTime(Date.now() + 60_000);
      watchdog?.();
      watchdog?.();
    });
    expect(fetchSessions).toHaveBeenCalledTimes(2);
    expect(vi.mocked(fetchSessions).mock.calls[1]![0]!.aborted).toBe(false);
    expect(isServerDown()).toBe(false);

    act(() => {
      Object.defineProperty(document, "visibilityState", { configurable: true, value: "visible" });
      document.dispatchEvent(new Event("visibilitychange"));
    });
    expect(fetchSessions).toHaveBeenCalledTimes(3);
    expect(vi.mocked(fetchSessions).mock.calls[1]![0]!.aborted).toBe(true);
    await settle();
    expect(ids(result)).toEqual(["fresh"]);
    intervalSpy.mockRestore();
  });

  it("watchdog retries when the poll loop goes silent for >10s while visible", async () => {
    const intervalSpy = vi.spyOn(globalThis, "setInterval");
    vi.mocked(fetchSessions).mockResolvedValue(envelope(["initial"], 1n));
    renderHook(() => useSessions());
    await settle();
    const watchdog = intervalSpy.mock.calls.find((call) => call[1] === 1000)?.[0] as (() => void) | undefined;
    expect(watchdog).toBeTypeOf("function");
    vi.clearAllTimers();
    const start = Date.now();
    for (let second = 1; second <= 11; second++) {
      vi.setSystemTime(start + second * 1000);
      act(() => watchdog?.());
    }
    await settle();
    expect(fetchSessions).toHaveBeenCalledTimes(2);
    intervalSpy.mockRestore();
  });

  it("watchdog does not double-poll during normal 3s polling", async () => {
    vi.mocked(fetchSessions).mockResolvedValue(envelope(["initial"], 1n));
    renderHook(() => useSessions());
    await settle();
    expect(fetchSessions).toHaveBeenCalledTimes(1);
    await settle(9000);
    expect(fetchSessions).toHaveBeenCalledTimes(4);
  });
});

describe("canonical session receipts", () => {
  it("still installs a full list whose cursor equals a partial mutation receipt", async () => {
    const listed = envelope(["A", "B"], 10n);
    vi.mocked(fetchSessions).mockResolvedValueOnce(listed);
    const { result } = renderHook(() => useSessions());
    await settle();
    act(() =>
      result.current.applySessionMutation({
        session: { ...listed.sessions[0]!, branch: "red" },
        cursor: cursor(11n),
      }),
    );
    const complete = envelope(["B", "A", "C"], 11n);
    complete.sessions[0]!.branch = "green";
    complete.sessions[1]!.branch = "red";
    vi.mocked(fetchSessions).mockResolvedValueOnce(complete);
    await settle(GAP);
    expect(ids(result)).toEqual(["B", "A", "C"]);
    expect(result.current.sessions.map((row) => row.branch)).toEqual(["green", "red", null]);
    expect(result.current.observedById).toEqual({ A: cursor(11n), B: cursor(11n), C: cursor(11n) });
  });

  it("synchronously fences same-batch GETs but compares mutation ACKs only to their own row", async () => {
    const poll = Promise.withResolvers<SessionsEnvelope>();
    vi.mocked(fetchSessions)
      .mockResolvedValueOnce(envelope(["A", "B"]))
      .mockImplementationOnce(() => poll.promise);
    const { result } = renderHook(() => useSessions());
    await settle();
    await settle(GAP);
    await act(async () => {
      result.current.applySessionMutation({
        session: { ...result.current.sessions[1]!, branch: "green" },
        cursor: cursor(12n),
      });
      result.current.applySessionMutation({
        session: { ...result.current.sessions[0]!, branch: "red" },
        cursor: cursor(11n),
      });
      poll.resolve(envelope(["B", "A"], 11n));
    });
    expect(ids(result)).toEqual(["A", "B"]);
    expect(result.current.sessions.map((row) => row.branch)).toEqual(["red", "green"]);
    expect(result.current.observedById).toEqual({ A: cursor(11n), B: cursor(12n) });
    act(() => {
      result.current.applySessionMutation({
        session: { ...result.current.sessions[0]!, branch: "amber" },
        cursor: cursor(13n),
      });
      result.current.applySessionMutation({
        session: { ...result.current.sessions[0]!, branch: null },
        cursor: cursor(11n),
      });
    });
    expect(result.current.sessions[0]!.branch).toBe("amber");
    expect(result.current.observedById.A).toEqual(cursor(13n));
  });

  it("keeps the polled subagent rows when a mutation response omits them", async () => {
    const polled = envelope(["A"]);
    polled.sessions[0]!.subagents = [{ id: "c1", title: "Child", state: "running" }];
    polled.sessions[0]!.subagents_total = 3;
    vi.mocked(fetchSessions).mockResolvedValueOnce(polled);
    const { result } = renderHook(() => useSessions());
    await settle();
    const { subagents: _s, subagents_total: _t, ...bare } = result.current.sessions[0]!;
    act(() => result.current.applySessionMutation({ session: { ...bare, branch: "red" }, cursor: cursor(11n) }));
    expect(result.current.sessions[0]).toMatchObject({ branch: "red", subagents_total: 3 });
    expect(result.current.sessions[0]!.subagents).toHaveLength(1);
  });

  it("restarts epochs explicitly, drops abandoned responses, and removes observations for deleted ids", async () => {
    vi.mocked(fetchSessions).mockResolvedValueOnce(envelope(["A", "B"], 100n, "old"));
    const { result } = renderHook(() => useSessions());
    await settle();
    const oldA = result.current.sessions[0]!;
    vi.mocked(fetchSessions).mockResolvedValueOnce(envelope(["A"], 1n, "new"));
    await settle(GAP);
    act(() =>
      result.current.applySessionMutation({ session: { ...oldA, branch: "red" }, cursor: cursor(999n, "old") }),
    );
    vi.mocked(fetchSessions).mockResolvedValueOnce(envelope(["B"], 1000n, "old"));
    await settle(GAP);
    expect(ids(result)).toEqual(["A"]);
    expect(result.current.runtimeEpoch).toBe("new");
    expect(result.current.observedById).toEqual({ A: cursor(1n, "new") });
    vi.mocked(fetchSessions).mockResolvedValueOnce(envelope(["A"], 2n, "new"));
    await settle(GAP);
    expect(result.current.observedById.A).toEqual(cursor(2n, "new"));
    act(() => result.current.applySession({ ...result.current.sessions[0]!, branch: "green" }));
    expect(result.current.observedById.A).toBeUndefined();
    // The metadata answer invalidates the public observation, not the ordering floor.
    act(() =>
      result.current.applySessionMutation({
        session: { ...result.current.sessions[0]!, branch: "stale" },
        cursor: cursor(1n, "new"),
      }),
    );
    expect(result.current.sessions[0]?.branch).toBe("green");
    expect(result.current.observedById.A).toBeUndefined();
    vi.mocked(fetchSessions).mockResolvedValueOnce(envelope(["A"], 2n, "new"));
    await settle(GAP);
    expect(result.current.observedById.A).toEqual(cursor(2n, "new"));
  });
});
