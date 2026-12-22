// @vitest-environment jsdom

import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { setServerDown } from "../lib/connectionState";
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
      ws.push({
        kind: "status",
        id: "a",
        status: "Idle",
        last_idle_at: "2000-01-01T12:00:00Z",
        epoch: "boot",
        revision: "7",
      });
      ws.push({ kind: "status", id: "a", status: "Running" }); // no cursor
      ws.push({ kind: "sound_due", id: "a", event: "waiting" });
      ws.push({ kind: "sound_due", id: "a", event: "bogus" });
      ws.push({ kind: "status", id: "a" });
      ws.push("not json");
      ws.push({ kind: "resync" });
    });

    expect(handlers.onResync).toHaveBeenCalledTimes(2);
    expect(handlers.onStatus).toHaveBeenCalledOnce();
    expect(handlers.onStatus).toHaveBeenCalledWith(
      "a",
      "Idle",
      { epoch: "boot", revision: 7n },
      "2000-01-01T12:00:00Z",
    );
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

  it("redials a backoff dial left CONNECTING when the page resumes", () => {
    mount();
    const first = FakeSocket.all[0]!;
    act(() => first.onopen?.());

    Object.defineProperty(document, "visibilityState", { configurable: true, value: "hidden" });
    act(() => document.dispatchEvent(new Event("visibilitychange")));
    act(() => void vi.advanceTimersByTime(5_000));
    act(() => first.onclose?.());
    act(() => void vi.advanceTimersByTime(200));
    const hiddenDial = FakeSocket.all[1]!;
    expect(hiddenDial).toBeDefined();

    // A dial that began while hidden has not proved itself. Its age must not consume this resume.
    act(() => void vi.advanceTimersByTime(1_000));
    Object.defineProperty(document, "visibilityState", { configurable: true, value: "visible" });
    act(() => document.dispatchEvent(new Event("visibilitychange")));

    expect(hiddenDial.close).toHaveBeenCalled();
    expect(FakeSocket.all).toHaveLength(3);
  });

  it("redials on pageshow after a pagehide without a visibilitychange", () => {
    mount();
    const first = FakeSocket.all[0]!;
    act(() => first.onopen?.());

    act(() => window.dispatchEvent(new Event("pagehide")));
    act(() => void vi.advanceTimersByTime(5_000));
    act(() => window.dispatchEvent(new Event("pageshow")));

    expect(first.close).toHaveBeenCalled();
    expect(FakeSocket.all).toHaveLength(2);
  });

  it("redials on a wall-clock gap without a visibilitychange event", () => {
    const { handlers } = mount();
    const first = FakeSocket.all[0]!;
    act(() => first.onopen?.());

    vi.setSystemTime(Date.now() + 6_000);
    act(() => void vi.advanceTimersByTime(1_000));

    expect(first.close).toHaveBeenCalled();
    expect(FakeSocket.all).toHaveLength(2);
    expect(handlers.onResync).not.toHaveBeenCalled();

    act(() => void vi.advanceTimersByTime(1_000));
    expect(FakeSocket.all).toHaveLength(2);
  });

  it("does not redial a healthy socket while the page is hidden", () => {
    const { handlers } = mount();
    const first = FakeSocket.all[0]!;
    act(() => first.onopen?.());

    Object.defineProperty(document, "visibilityState", { configurable: true, value: "hidden" });
    act(() => document.dispatchEvent(new Event("visibilitychange")));
    vi.setSystemTime(Date.now() + 6_000);
    act(() => void vi.advanceTimersByTime(1_000));

    expect(first.close).not.toHaveBeenCalled();
    expect(FakeSocket.all).toHaveLength(1);

    Object.defineProperty(document, "visibilityState", { configurable: true, value: "visible" });
    act(() => document.dispatchEvent(new Event("visibilitychange")));
    expect(first.close).toHaveBeenCalled();
    expect(FakeSocket.all).toHaveLength(2);
    expect(handlers.onResync).not.toHaveBeenCalled();
  });
});
