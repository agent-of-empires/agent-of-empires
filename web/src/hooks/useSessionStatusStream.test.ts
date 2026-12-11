// @vitest-environment jsdom

import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { setServerDown } from "../lib/connectionState";
import { DELAYED_AFTER_MS, useLiveUpdatesStatus } from "./useLiveUpdatesStatus";
import { useSessionStatusStream } from "./useSessionStatusStream";

class FakeSocket {
  static all: FakeSocket[] = [];
  onopen: (() => void) | null = null;
  onmessage: ((e: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  close = vi.fn();
  constructor(
    readonly url: string,
    readonly protocols: string[],
  ) {
    FakeSocket.all.push(this);
  }
  push(frame: unknown) {
    this.onmessage?.({ data: typeof frame === "string" ? frame : JSON.stringify(frame) });
  }
}

describe("useSessionStatusStream", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    FakeSocket.all = [];
    vi.stubGlobal("WebSocket", FakeSocket);
  });

  afterEach(() => {
    setServerDown(false);
    Reflect.deleteProperty(document, "visibilityState");
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  function mount() {
    const handlers = { onStatus: vi.fn(), onSoundDue: vi.fn(), onResync: vi.fn() };
    const view = renderHook(() => useSessionStatusStream(handlers));
    return { handlers, ...view };
  }

  it("dispatches frames, resyncs on ready and resync, and ignores malformed or unknown frames", () => {
    const { handlers } = mount();
    const ws = FakeSocket.all[0]!;
    expect(ws.url).toMatch(/\/api\/sessions\/status\/ws$/);
    expect(ws.protocols[0]).toBe("aoe-auth");

    act(() => {
      ws.push({ kind: "ready" });
      ws.push({ kind: "status", id: "a", status: "Waiting", epoch: "boot", revision: "7" });
      ws.push({ kind: "status", id: "a", status: "Running" }); // no cursor
      ws.push({ kind: "sound_due", id: "a", event: "waiting" });
      ws.push({ kind: "sound_due", id: "a", event: "bogus" });
      ws.push({ kind: "status", id: "a" });
      ws.push("not json");
      ws.push({ kind: "resync" });
    });

    expect(handlers.onResync).toHaveBeenCalledTimes(2);
    expect(handlers.onStatus).toHaveBeenCalledOnce();
    expect(handlers.onStatus).toHaveBeenCalledWith("a", "Waiting", { epoch: "boot", revision: 7n });
    expect(handlers.onSoundDue).toHaveBeenCalledOnce();
    expect(handlers.onSoundDue).toHaveBeenCalledWith("a", "waiting");
  });

  it("reconnects after a close and stops on unmount", () => {
    const { unmount } = mount();
    act(() => FakeSocket.all[0]!.onclose?.());
    expect(FakeSocket.all).toHaveLength(1);
    act(() => void vi.advanceTimersByTime(200));
    expect(FakeSocket.all).toHaveLength(2);

    unmount();
    act(() => FakeSocket.all[1]!.onclose?.());
    act(() => void vi.advanceTimersByTime(60_000));
    expect(FakeSocket.all).toHaveLength(2);
    expect(FakeSocket.all[1]!.close).toHaveBeenCalled();
  });

  it("drops a message that was already queued when it unmounted", () => {
    const { handlers, unmount } = mount();
    const ws = FakeSocket.all[0]!;
    unmount();
    act(() => ws.push({ kind: "status", id: "a", status: "Waiting" }));
    expect(handlers.onStatus).not.toHaveBeenCalled();
  });

  it("is closed from load until the socket opens, and from each close; the socket it replaced is ignored", () => {
    const loaded = Date.now();
    const { result } = mount();
    expect(result.current.outage).toEqual({ since: loaded, graceFrom: loaded });
    act(() => FakeSocket.all[0]!.onopen?.());
    expect(result.current.outage).toBeNull();
    act(() => void vi.advanceTimersByTime(1_000));
    act(() => FakeSocket.all[0]!.onclose?.());
    const dropped = Date.now();
    expect(result.current.outage).toEqual({ since: dropped, graceFrom: dropped });
    // A redial that fails again keeps the outage's start.
    act(() => void vi.advanceTimersByTime(200));
    act(() => FakeSocket.all[1]!.onclose?.());
    expect(result.current.outage).toEqual({ since: dropped, graceFrom: dropped });
    act(() => void vi.advanceTimersByTime(400));
    act(() => FakeSocket.all[2]!.onopen?.());
    act(() => FakeSocket.all[0]!.onclose?.());
    expect(result.current.outage).toBeNull();
  });

  it("reconnect drops the socket, redials at once with the backoff reset, and refetches the list", () => {
    const { result, handlers } = mount();
    for (let i = 0; i < 4; i++) {
      act(() => FakeSocket.all.at(-1)!.onclose?.());
      act(() => void vi.runOnlyPendingTimers());
    }
    const before = FakeSocket.all.length;
    const last = FakeSocket.all.at(-1)!;
    act(() => result.current.reconnect());
    expect(last.close).toHaveBeenCalled();
    expect(FakeSocket.all).toHaveLength(before + 1);
    expect(handlers.onResync).toHaveBeenCalledOnce();
    act(() => last.onclose?.());
    act(() => void vi.advanceTimersByTime(60_000));
    expect(FakeSocket.all).toHaveLength(before + 1);
    // The backoff starts over: the next drop redials after the first step.
    act(() => FakeSocket.all.at(-1)!.onclose?.());
    act(() => void vi.advanceTimersByTime(200));
    expect(FakeSocket.all).toHaveLength(before + 2);
  });

  it("a page whose stream never opens says live updates are delayed 10 s after load, not later", () => {
    const handlers = { onStatus: vi.fn(), onSoundDue: vi.fn(), onResync: vi.fn() };
    const { result } = renderHook(() => useLiveUpdatesStatus(useSessionStatusStream(handlers).outage));
    act(() => void vi.advanceTimersByTime(DELAYED_AFTER_MS - 1));
    expect(result.current.delayed).toBe(false);
    act(() => void vi.advanceTimersByTime(1));
    expect(result.current.delayed).toBe(true);
  });

  it("a Dismiss holds when the Daemon answers again while the stream stays down", () => {
    const handlers = { onStatus: vi.fn(), onSoundDue: vi.fn(), onResync: vi.fn() };
    const { result } = renderHook(() => useLiveUpdatesStatus(useSessionStatusStream(handlers).outage));
    act(() => void vi.advanceTimersByTime(DELAYED_AFTER_MS));
    act(() => result.current.dismiss());
    act(() => setServerDown(true));
    act(() => void vi.advanceTimersByTime(1_000));
    act(() => setServerDown(false));
    act(() => void vi.advanceTimersByTime(DELAYED_AFTER_MS * 3));
    expect(result.current.delayed).toBe(false);
  });

  it("keeps a stream the browser never closed through a short hide", () => {
    mount();
    const ws = FakeSocket.all[0]!;
    act(() => ws.onopen?.());

    Object.defineProperty(document, "visibilityState", { configurable: true, value: "hidden" });
    act(() => document.dispatchEvent(new Event("visibilitychange")));
    act(() => void vi.advanceTimersByTime(1_000));
    Object.defineProperty(document, "visibilityState", { configurable: true, value: "visible" });
    act(() => document.dispatchEvent(new Event("visibilitychange")));

    expect(ws.close).not.toHaveBeenCalled();
    expect(FakeSocket.all).toHaveLength(1);
  });

  it("redials a stream the browser never closed once the page is resumed, and only once per resume", () => {
    const { handlers } = mount();
    const ws = FakeSocket.all[0]!;
    act(() => ws.onopen?.());

    Object.defineProperty(document, "visibilityState", { configurable: true, value: "hidden" });
    act(() => document.dispatchEvent(new Event("visibilitychange")));
    act(() => void vi.advanceTimersByTime(5_000));
    Object.defineProperty(document, "visibilityState", { configurable: true, value: "visible" });
    act(() => document.dispatchEvent(new Event("visibilitychange")));
    expect(ws.close).toHaveBeenCalled();
    expect(FakeSocket.all).toHaveLength(2);

    // The pageshow that accompanies the same resume must not close the fresh socket.
    act(() => window.dispatchEvent(new Event("pageshow")));
    expect(FakeSocket.all).toHaveLength(2);
    expect(FakeSocket.all[1]!.close).not.toHaveBeenCalled();
    expect(handlers.onResync).not.toHaveBeenCalled();
  });

  it("redials a suspend-length hide's stream on a pageshow or an online alone", () => {
    for (const event of ["pageshow", "online"]) {
      FakeSocket.all = [];
      const { unmount } = mount();
      const ws = FakeSocket.all[0]!;
      act(() => ws.onopen?.());

      Object.defineProperty(document, "visibilityState", { configurable: true, value: "hidden" });
      act(() => document.dispatchEvent(new Event("visibilitychange")));
      act(() => void vi.advanceTimersByTime(5_000));
      // The page is back, but only the network event announces it.
      Object.defineProperty(document, "visibilityState", { configurable: true, value: "visible" });
      act(() => window.dispatchEvent(new Event(event)));

      expect(ws.close).toHaveBeenCalled();
      expect(FakeSocket.all, event).toHaveLength(2);
      unmount();
    }
  });

  it("does not answer a later network event with the resume a fresh dial absorbed", () => {
    const { handlers } = mount();
    const ws = FakeSocket.all[0]!;
    act(() => ws.onopen?.());

    Object.defineProperty(document, "visibilityState", { configurable: true, value: "hidden" });
    act(() => document.dispatchEvent(new Event("visibilitychange")));
    act(() => void vi.advanceTimersByTime(5_000));
    // The stream drops while hidden and its backoff dial comes up inside the resume's grace.
    act(() => ws.onclose?.());
    act(() => void vi.advanceTimersByTime(200));
    expect(FakeSocket.all).toHaveLength(2);
    Object.defineProperty(document, "visibilityState", { configurable: true, value: "visible" });
    act(() => document.dispatchEvent(new Event("visibilitychange")));
    expect(FakeSocket.all).toHaveLength(2);

    // An hour later a Wi-Fi flap must not inherit that absorbed resume.
    act(() => void vi.advanceTimersByTime(3_600_000));
    act(() => window.dispatchEvent(new Event("online")));
    expect(FakeSocket.all).toHaveLength(2);
    expect(handlers.onResync).not.toHaveBeenCalled();
  });

  it("leaves a live stream alone when the network returns without a suspend", () => {
    const { handlers } = mount();
    const ws = FakeSocket.all[0]!;
    act(() => ws.onopen?.());

    // A Wi-Fi flap on a page that never hid says nothing about the stream, and a redial refetches the list.
    act(() => window.dispatchEvent(new Event("online")));
    act(() => window.dispatchEvent(new Event("pageshow")));

    expect(ws.close).not.toHaveBeenCalled();
    expect(FakeSocket.all).toHaveLength(1);
    expect(handlers.onResync).not.toHaveBeenCalled();
  });

  it("redials at once when the Daemon answers again instead of waiting out the backoff", () => {
    const loaded = Date.now();
    const { result } = mount();
    act(() => setServerDown(true));
    for (let i = 0; i < 6; i++) {
      act(() => FakeSocket.all.at(-1)!.onclose?.());
      act(() => void vi.runOnlyPendingTimers());
    }
    act(() => FakeSocket.all.at(-1)!.onclose?.());
    const before = FakeSocket.all.length;
    act(() => void vi.advanceTimersByTime(1_000));
    act(() => setServerDown(false));
    expect(FakeSocket.all).toHaveLength(before + 1);
    // The time spent unreachable is the banner's, so the grace starts over; it is still the same outage.
    expect(result.current.outage).toEqual({ since: loaded, graceFrom: Date.now() });
    // With a socket already dialing, a recovery leaves it be.
    act(() => setServerDown(true));
    act(() => setServerDown(false));
    expect(FakeSocket.all).toHaveLength(before + 1);
  });
});
