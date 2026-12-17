// @vitest-environment jsdom

import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { MAX_RETRIES, retryDelayMs } from "../lib/wsBackoff";
import { applyPatch, frameLines, useLiveTerminal } from "./useLiveTerminal";

const auth = vi.hoisted(() => ({ token: null as string | null }));
vi.mock("../lib/token", () => ({ getToken: () => auth.token }));
vi.mock("../lib/deviceBinding", () => ({ getOrCreateDeviceBindingSecret: () => "test-secret" }));

class FakeWS {
  static CONNECTING = 0;
  static OPEN = 1;
  static CLOSING = 2;
  static CLOSED = 3;
  static sockets: FakeWS[] = [];
  readyState = FakeWS.CONNECTING;
  binaryType = "blob";
  onopen: ((e: Event) => void) | null = null;
  onmessage: ((e: MessageEvent) => void) | null = null;
  onclose: ((e: CloseEvent) => void) | null = null;
  onerror: ((e: Event) => void) | null = null;
  sent: Array<string | Uint8Array> = [];
  constructor(
    public url: string,
    public protocols: string[],
  ) {
    FakeWS.sockets.push(this);
  }
  send(data: string | ArrayBufferLike | ArrayBufferView) {
    this.sent.push(typeof data === "string" ? data : new Uint8Array(data as ArrayBuffer));
  }
  close() {
    const connecting = this.readyState === FakeWS.CONNECTING;
    this.readyState = FakeWS.CLOSED;
    // A browser fails a close during CONNECTING, so the handler still hears about it.
    if (connecting) act(() => this.onclose?.(new CloseEvent("close", { code: 1006 })));
  }
  open() {
    this.readyState = FakeWS.OPEN;
    act(() => this.onopen?.({} as Event));
  }
  deliver(payload: unknown) {
    act(() => this.onmessage?.({ data: JSON.stringify(payload) } as MessageEvent));
  }
  json() {
    return this.sent
      .filter((d): d is string => typeof d === "string")
      .map((d) => JSON.parse(d) as Record<string, unknown>);
  }
  bytes() {
    return this.sent.filter((d): d is Uint8Array => d instanceof Uint8Array).map((b) => new TextDecoder().decode(b));
  }
}

/** The claim frames `ws` sent, in order. */
const claims = (ws: FakeWS) =>
  ws
    .json()
    .filter(({ type }) => type === "claim" || type === "claim_if_vacant")
    .map(({ type }) => type);

beforeEach(() => {
  auth.token = null;
  FakeWS.sockets.length = 0;
  vi.stubGlobal("WebSocket", FakeWS);
});

afterEach(() => Reflect.deleteProperty(document, "visibilityState"));

/** jsdom reports the page visible; a resume test drives its own hide and show. */
function setVisibility(state: "visible" | "hidden") {
  Object.defineProperty(document, "visibilityState", { configurable: true, value: state });
}

/** Render the hook and return it with its (optionally opened) socket. */
function mount(openSocket = true) {
  const hook = renderHook(() => useLiveTerminal("s1", false, "live-ws"));
  const ws = FakeWS.sockets[0]!;
  if (openSocket) ws.open();
  return { ...hook, ws };
}

const meta = { rows: 3, history: 5, cursor: null, altScreen: false, mouse: false, mouseSgr: false, pane0: null };
const frame = (seq: number, content: string) => ({ type: "frame", seq, content, ...meta });
const patch = (seq: number, base: number, lines: [number, string][], shift = 0) => ({
  type: "patch",
  seq,
  base,
  shift,
  lines,
  ...meta,
});

describe("row patches", () => {
  it("advertises patch support and applies a patch onto the held frame", () => {
    const { result, ws } = mount();
    expect(ws.json().find((m) => m.type === "caps")).toMatchObject({ patch: true });

    ws.deliver(frame(1, "a\nb\nc\n"));
    ws.deliver({ ...patch(2, 1, [[2, "d"]], 1), history: 6, cursor: { x: 0, y: 2 } });
    expect(result.current.state.frame).toMatchObject({
      lines: ["b", "c", "d"],
      content: "b\nc\nd\n",
      history: 6,
      seq: 2,
    });
    expect(result.current.state.stats).toMatchObject({ frames: 1, patches: 1, resyncs: 0 });
  });

  it("requests one resync and ignores patches until a full frame lands", () => {
    const { result, ws } = mount();
    ws.deliver(frame(1, "a\nb\nc\n"));
    ws.deliver(patch(8, 7, [[0, "z"]]));
    ws.deliver(patch(9, 7, [[0, "z"]]));
    expect(result.current.state.frame?.lines).toEqual(["a", "b", "c"]);
    expect(ws.json().filter((m) => m.type === "resync")).toHaveLength(1);

    ws.deliver(frame(10, "x\ny\nz\n"));
    expect(result.current.state.stats.resyncs).toBe(1);
    ws.deliver(patch(11, 10, [[1, "Y"]]));
    expect(result.current.state.frame?.lines).toEqual(["x", "Y", "z"]);
  });

  it.each([
    ["a\nb\n", ["a", "b"]],
    ["a\n\n", ["a", ""]],
    ["", [""]],
  ])("frameLines(%j)", (content, expected) => {
    expect(frameLines(content)).toEqual(expected);
  });

  it.each<[string[], number, [number, string][], string[]]>([
    [["a", "b", "c"], 0, [[1, "B"]], ["a", "B", "c"]],
    [
      ["a", "b", "c"],
      2,
      [
        [1, "x"],
        [2, "y"],
      ],
      ["c", "x", "y"],
    ],
    [["a", "b"], 9, [], ["", ""]],
    [
      ["a", "b"],
      0,
      [
        [5, "q"],
        [-1, "r"],
      ],
      ["a", "b"],
    ],
  ])("applyPatch(%j, shift %i)", (prev, shift, changed, expected) => {
    expect(applyPatch(prev, shift, changed)).toEqual(expected);
  });
});

describe("mouse forwarding", () => {
  it.each([
    ["SGR wheel", (h: ReturnType<typeof useLiveTerminal>) => h.forwardWheel(true, true, 3, 3), ["\x1b[<64;3;3M"]],
    ["legacy X10 wheel", (h: ReturnType<typeof useLiveTerminal>) => h.forwardWheel(false, false, 3, 3), ["\x1b[Ma##"]],
    [
      "SGR press, drag, release",
      (h: ReturnType<typeof useLiveTerminal>) => {
        h.forwardButton(0, false, false, true, 4, 2);
        h.forwardButton(0, false, true, true, 5, 2);
        h.forwardButton(0, true, false, true, 6, 2);
      },
      ["\x1b[<0;4;2M", "\x1b[<32;5;2M", "\x1b[<0;6;2m"],
    ],
  ])("sends %s bytes, and nothing on a closed socket", (_label, send, expected) => {
    const { result, ws } = mount();
    ws.sent.length = 0;
    act(() => send(result.current));
    expect(ws.bytes()).toEqual(expected);

    ws.readyState = FakeWS.CLOSED;
    ws.sent.length = 0;
    act(() => send(result.current));
    expect(ws.bytes()).toEqual([]);
  });

  it("surfaces altScreen / mouse / mouseSgr / pane0 from frames", () => {
    const { result, ws } = mount();
    const pane0 = { cols: 40, rows: 24, left: 0, top: 1 };
    ws.deliver({ ...frame(1, "x\n"), altScreen: true, mouse: true, mouseSgr: false, pane0 });
    expect(result.current.state.frame).toMatchObject({ altScreen: true, mouse: true, mouseSgr: false, pane0 });
  });
});

describe("clipboard", () => {
  it("delivers every event, even repeated text, to the latest callback without reconnecting", () => {
    const first = vi.fn();
    const second = vi.fn();
    const { rerender } = renderHook(({ cb }) => useLiveTerminal("s", false, "live-ws", cb), {
      initialProps: { cb: first },
    });
    const ws = FakeWS.sockets[0]!;
    ws.deliver({ type: "clipboard", text: "same" });
    rerender({ cb: second });
    ws.deliver({ type: "clipboard", text: "same" });
    ws.deliver({ type: "clipboard", text: "same" });
    expect(FakeWS.sockets).toHaveLength(1);
    expect(first).toHaveBeenCalledTimes(1);
    expect(second).toHaveBeenCalledTimes(2);
  });
});

describe("socket protocols", () => {
  it.each([
    ["a token", "tok", ["aoe-auth", "tok", "aoe-device.test-secret"]],
    ["no token", null, ["aoe-auth", "aoe-device.test-secret"]],
  ])("offers aoe-auth, the token if any, then the device binding with %s", (_label, token, expected) => {
    auth.token = token;
    const { ws } = mount(false);
    expect(ws.protocols).toEqual(expected);
  });
});

describe("reconnect", () => {
  const hide = () => {
    setVisibility("hidden");
    act(() => document.dispatchEvent(new Event("visibilitychange")));
  };
  const show = () => {
    setVisibility("visible");
    act(() => document.dispatchEvent(new Event("visibilitychange")));
  };
  /** A hide long enough that the page may have been suspended, then the return. */
  const suspendAndReturn = () => {
    hide();
    act(() => vi.advanceTimersByTime(5_000));
    show();
  };

  const closeAbnormally = (ws: FakeWS) => {
    ws.readyState = FakeWS.CLOSED;
    act(() => ws.onclose?.(new CloseEvent("close", { code: 1006 })));
  };

  const exhaustRetries = () => {
    for (let attempt = 1; attempt <= MAX_RETRIES; attempt++) {
      closeAbnormally(FakeWS.sockets.at(-1)!);
      act(() => vi.advanceTimersByTime(retryDelayMs(attempt)));
    }
    closeAbnormally(FakeWS.sockets.at(-1)!);
  };

  it("stops dialing after MAX_RETRIES failed redials and shows no reconnect banner", () => {
    vi.useFakeTimers();
    try {
      const { result } = mount(false);
      exhaustRetries();
      expect(FakeWS.sockets).toHaveLength(MAX_RETRIES + 1);
      act(() => vi.advanceTimersByTime(60_000));
      expect(FakeWS.sockets).toHaveLength(MAX_RETRIES + 1);
      expect(result.current.state).toMatchObject({ reconnecting: false, retryCount: MAX_RETRIES });
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it.each([
    ["visibilitychange", () => document.dispatchEvent(new Event("visibilitychange"))],
    ["pageshow", () => window.dispatchEvent(new Event("pageshow"))],
  ])("after exhaustion, %s redials once and resets the retry count", (_name, wake) => {
    vi.useFakeTimers();
    try {
      const { result } = mount(false);
      exhaustRetries();
      const exhausted = FakeWS.sockets.length;

      act(wake);
      expect(FakeWS.sockets).toHaveLength(exhausted + 1);
      // The new socket is still CONNECTING: a second wake must not dial again.
      act(wake);
      expect(FakeWS.sockets).toHaveLength(exhausted + 1);

      closeAbnormally(FakeWS.sockets.at(-1)!);
      expect(result.current.state).toMatchObject({ reconnecting: true, retryCount: 1 });
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("asks a socket a resume leaves OPEN for a frame, and keeps it when it answers", () => {
    vi.useFakeTimers();
    try {
      const { result, ws } = mount();
      ws.deliver({ type: "size_owner", is_owner: true });
      suspendAndReturn();
      // The probe is a resync: a live socket answers, so it keeps the pane and the resync costs no redial.
      expect(ws.json()).toContainEqual(expect.objectContaining({ type: "resync" }));
      ws.deliver(frame(2, "a\nb\nc\n"));

      act(() => vi.advanceTimersByTime(5_000));
      expect(FakeWS.sockets).toHaveLength(1);
      expect(ws.readyState).toBe(FakeWS.OPEN);
      expect(result.current.state).toMatchObject({ connected: true, isOwner: true });
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("holds the resume grace for a probed socket, so a pageshow sends no second probe", () => {
    vi.useFakeTimers();
    try {
      const { ws } = mount();
      suspendAndReturn();
      // The socket answered the probe, so its transport, grid and claim stand.
      ws.deliver(frame(2, "a\nb\nc\n"));
      expect(ws.json().filter(({ type }) => type === "resync")).toHaveLength(1);

      act(() => vi.advanceTimersByTime(1_000));
      act(() => window.dispatchEvent(new Event("pageshow")));
      expect(ws.json().filter(({ type }) => type === "resync")).toHaveLength(1);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("redials a resumed socket that stays silent, and its replacement waits for a vacant claim", () => {
    vi.useFakeTimers();
    try {
      const { result, ws } = mount();
      ws.deliver({ type: "size_owner", is_owner: true });
      suspendAndReturn();
      // Nothing answered the probe, so the browser's OPEN was stale.
      expect(FakeWS.sockets).toHaveLength(1);
      act(() => vi.advanceTimersByTime(3_001));
      expect(ws.readyState).toBe(FakeWS.CLOSED);

      // The redial waits for this socket's close so the server releases its size claim first.
      expect(FakeWS.sockets).toHaveLength(1);
      act(() => ws.onclose?.(new CloseEvent("close")));
      expect(FakeWS.sockets).toHaveLength(2);
      FakeWS.sockets[1]!.open();
      // The dead socket never said the pane was free, so the replacement may only take it if vacant.
      expect(FakeWS.sockets[1]!.json()).toContainEqual(expect.objectContaining({ type: "claim_if_vacant" }));
      expect(FakeWS.sockets[1]!.json()).not.toContainEqual(expect.objectContaining({ type: "claim" }));
      FakeWS.sockets[1]!.deliver({ type: "size_owner", is_owner: true });
      expect(result.current.state).toMatchObject({ connected: true, isOwner: true });
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("leaves the first socket alone when a pageshow follows it", () => {
    vi.useFakeTimers();
    try {
      mount();
      act(() => window.dispatchEvent(new Event("pageshow")));
      expect(FakeWS.sockets).toHaveLength(1);
      // A probe would ask the socket to answer, and redial on its deadline.
      expect(FakeWS.sockets[0]!.json().filter(({ type }) => type === "resync")).toHaveLength(0);
      act(() => vi.advanceTimersByTime(3_001));
      expect(FakeWS.sockets).toHaveLength(1);
      expect(FakeWS.sockets[0]!.readyState).toBe(FakeWS.OPEN);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("leaves an OPEN socket alone when the page returns from a short hide", () => {
    vi.useFakeTimers();
    try {
      mount();
      hide();
      act(() => vi.advanceTimersByTime(1_000));
      show();
      expect(FakeWS.sockets).toHaveLength(1);
      expect(FakeWS.sockets[0]!.readyState).toBe(FakeWS.OPEN);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("redials a dial left CONNECTING through a resume, without waiting for it", () => {
    vi.useFakeTimers();
    try {
      mount(false);
      act(() => vi.advanceTimersByTime(2_001));
      act(() => window.dispatchEvent(new Event("pageshow")));
      expect(FakeWS.sockets).toHaveLength(2);
      expect(FakeWS.sockets[0]!.readyState).toBe(FakeWS.CLOSED);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("redials once for the visibilitychange and pageshow of one resume, even once the redial opens", () => {
    vi.useFakeTimers();
    try {
      mount(false);
      suspendAndReturn();
      expect(FakeWS.sockets).toHaveLength(2);
      expect(FakeWS.sockets[0]!.readyState).toBe(FakeWS.CLOSED);

      // That same resume's pageshow arrives while its redial is younger than the grace.
      const redial = FakeWS.sockets[1]!;
      redial.open();
      act(() => window.dispatchEvent(new Event("pageshow")));
      expect(FakeWS.sockets).toHaveLength(2);
      expect(redial.readyState).toBe(FakeWS.OPEN);
      // A probe would ask the socket to prove itself, and replace it after the probe deadline.
      expect(redial.json().filter((m) => m.type === "resync")).toHaveLength(0);
      act(() => vi.advanceTimersByTime(3_001));
      expect(FakeWS.sockets).toHaveLength(2);
      expect(redial.readyState).toBe(FakeWS.OPEN);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("redials on the deadline when a resumed socket's close handshake stalls, and holds the grace for its replacement", () => {
    vi.useFakeTimers();
    try {
      mount();
      suspendAndReturn();
      act(() => vi.advanceTimersByTime(3_001));
      // The browser reports the close as sent but never delivers onclose.
      expect(FakeWS.sockets[0]!.readyState).toBe(FakeWS.CLOSED);
      expect(FakeWS.sockets).toHaveLength(1);

      act(() => vi.advanceTimersByTime(2_001));
      expect(FakeWS.sockets).toHaveLength(2);

      // Still this resume's redial, so its next event leaves it alone past the first window.
      act(() => vi.advanceTimersByTime(1_500));
      act(() => window.dispatchEvent(new Event("pageshow")));
      expect(FakeWS.sockets).toHaveLength(2);
      expect(FakeWS.sockets[1]!.readyState).not.toBe(FakeWS.CLOSED);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("redials on the next show when a resume's close settles while the page is hidden", () => {
    vi.useFakeTimers();
    try {
      mount();
      suspendAndReturn();
      hide();
      act(() => vi.advanceTimersByTime(3_001));
      act(() => FakeWS.sockets[0]!.onclose?.(new CloseEvent("close")));
      expect(FakeWS.sockets).toHaveLength(2);
      FakeWS.sockets[1]!.open();

      // The hidden dial belongs to a resume the hide ended, so the show probes it again.
      act(() => vi.advanceTimersByTime(5_000));
      show();
      expect(FakeWS.sockets[1]!.json()).toContainEqual(expect.objectContaining({ type: "resync" }));
      act(() => vi.advanceTimersByTime(3_001));
      expect(FakeWS.sockets[1]!.readyState).toBe(FakeWS.CLOSED);
      act(() => FakeWS.sockets[1]!.onclose?.(new CloseEvent("close")));
      expect(FakeWS.sockets).toHaveLength(3);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("waits for the show when the network returns while the page is hidden", () => {
    vi.useFakeTimers();
    try {
      mount(false);
      act(() => vi.advanceTimersByTime(2_001));
      hide();
      act(() => window.dispatchEvent(new Event("online")));
      expect(FakeWS.sockets).toHaveLength(1);

      act(() => vi.advanceTimersByTime(5_000));
      show();
      expect(FakeWS.sockets).toHaveLength(2);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("never closes a healthy OPEN socket on a network event, only probes it", () => {
    vi.useFakeTimers();
    try {
      const { result } = mount();
      act(() => result.current.manualReconnect());
      act(() => FakeWS.sockets[0]!.onclose?.(new CloseEvent("close")));
      expect(FakeWS.sockets).toHaveLength(2);
      FakeWS.sockets[1]!.open();

      // A pageshow inside the dial's quiet period leaves the socket untouched.
      act(() => window.dispatchEvent(new Event("pageshow")));
      expect(FakeWS.sockets).toHaveLength(2);
      expect(FakeWS.sockets[1]!.json()).not.toContainEqual(expect.objectContaining({ type: "resync" }));

      // Past it, a Wi-Fi flap asks for a frame rather than tearing the socket down.
      act(() => vi.advanceTimersByTime(2_001));
      act(() => window.dispatchEvent(new Event("online")));
      expect(FakeWS.sockets[1]!.json()).toContainEqual(expect.objectContaining({ type: "resync" }));
      FakeWS.sockets[1]!.deliver(frame(2, "a\nb\nc\n"));
      act(() => vi.advanceTimersByTime(5_000));
      expect(FakeWS.sockets[1]!.readyState).toBe(FakeWS.OPEN);
      expect(FakeWS.sockets).toHaveLength(2);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("redials a resume that follows a hide inside the previous resume's grace", () => {
    vi.useFakeTimers();
    try {
      mount(false);
      act(() => vi.advanceTimersByTime(2_001));
      act(() => window.dispatchEvent(new Event("pageshow")));
      FakeWS.sockets[1]!.open();

      act(() => vi.advanceTimersByTime(500));
      suspendAndReturn();

      // The second show probes the socket the first resume left open, and replaces it when it is silent.
      expect(FakeWS.sockets[1]!.json()).toContainEqual(expect.objectContaining({ type: "resync" }));
      act(() => vi.advanceTimersByTime(3_001));
      expect(FakeWS.sockets[1]!.readyState).toBe(FakeWS.CLOSED);
      act(() => FakeWS.sockets[1]!.onclose?.(new CloseEvent("close")));
      expect(FakeWS.sockets).toHaveLength(3);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("replays the desired grid, window and cadence on the new socket", () => {
    vi.useFakeTimers();
    try {
      const { result, ws } = mount();
      act(() => {
        result.current.sendResize(100, 30);
        result.current.setWindow(500);
        result.current.setCadence(false);
      });
      ws.readyState = FakeWS.CLOSED;
      act(() => ws.onclose?.(new CloseEvent("close", { code: 1006 })));
      act(() => vi.advanceTimersByTime(60_000));
      const next = FakeWS.sockets[1]!;
      next.open();
      expect(next.json()).toEqual(
        expect.arrayContaining([
          { type: "resize", cols: 100, rows: 30 },
          { type: "window", lines: 500 },
          { type: "cadence", fast: false },
        ]),
      );
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });
});

describe("read-only policy", () => {
  it("opens a passive stream without claims, grid writes, input or mouse writes", () => {
    const { result } = renderHook(() => useLiveTerminal("s1", true, "live-ws"));
    const ws = FakeWS.sockets[0]!;
    act(() => {
      result.current.sendResize(99, 31);
      expect(result.current.sendData("blocked")).toBe(false);
      expect(result.current.sendPaste("blocked", true)).toBe(false);
    });
    ws.open();
    ws.deliver({ type: "size_owner", is_owner: true });
    const sent = ws.sent.length;
    act(() => {
      result.current.claim();
      result.current.sendResize(100, 32);
      result.current.forwardWheel(true, true, 2, 2);
      result.current.forwardButton(0, false, false, true, 2, 2);
      expect(result.current.sendData("still blocked")).toBe(false);
      expect(result.current.sendPaste("still blocked", false)).toBe(false);
    });
    expect(ws.sent).toHaveLength(sent);
    expect(ws.json()).toEqual(
      expect.arrayContaining([{ type: "cadence", fast: true }, expect.objectContaining({ type: "caps", patch: true })]),
    );
    expect(ws.json().some(({ type }) => ["claim", "claim_if_vacant", "resize", "paste"].includes(String(type)))).toBe(
      false,
    );
    expect(ws.bytes()).toEqual([]);
    ws.deliver(frame(1, "old\n"));
    ws.deliver(patch(2, 1, [[0, "new"]]));
    expect(result.current.state.frame?.content).toBe("new\n");
    act(() => {
      result.current.enterReading(3);
      result.current.setWindow(100);
      result.current.setCadence(false);
    });
    expect(ws.json()).toContainEqual({ type: "window", lines: 100 });
    expect(ws.json()).toContainEqual({ type: "cadence", fast: false });
    expect(result.current.state.connected).toBe(true);
  });

  it("revokes queued input and grids before a late open, using retained callbacks", () => {
    const { result, rerender } = renderHook(({ readOnly }) => useLiveTerminal("s1", readOnly, "live-ws"), {
      initialProps: { readOnly: false },
    });
    const ws = FakeWS.sockets[0]!;
    const retained = result.current;
    act(() => {
      expect(retained.sendData("queued")).toBe(true);
      expect(retained.sendPaste("queued paste", true)).toBe(true);
      retained.sendResize(99, 31);
    });
    rerender({ readOnly: true });
    act(() => {
      retained.claim();
      retained.sendResize(100, 32);
      retained.forwardWheel(true, true, 2, 2);
      retained.forwardButton(0, false, false, true, 2, 2);
      expect(retained.sendData("late")).toBe(false);
      expect(retained.sendPaste("late paste", true)).toBe(false);
    });
    ws.open();
    ws.deliver({ type: "size_owner", is_owner: true });
    ws.deliver(frame(1, "passive\n"));
    expect(FakeWS.sockets).toHaveLength(1);
    expect(result.current.state.frame?.content).toBe("passive\n");
    expect(ws.json().some(({ type }) => ["claim", "claim_if_vacant", "resize", "paste"].includes(String(type)))).toBe(
      false,
    );
    expect(ws.bytes()).toEqual([]);
    const sent = ws.sent.length;
    rerender({ readOnly: false });
    ws.deliver({ type: "size_owner", is_owner: true });
    expect(ws.sent).toHaveLength(sent);
    act(() => {
      retained.claim();
      retained.sendResize(101, 33);
      expect(retained.sendData("fresh")).toBe(true);
      expect(retained.sendPaste("fresh paste", false)).toBe(true);
    });
    expect(ws.json()).toContainEqual({ type: "claim" });
    expect(ws.json().filter(({ type }) => type === "resize")).toEqual([{ type: "resize", cols: 101, rows: 33 }]);
    expect(ws.json().filter(({ type }) => type === "paste")).toEqual([
      { type: "paste", text: "fresh paste", submit: false },
    ]);
    expect(ws.bytes()).toEqual(["fresh"]);
  });

  it.each(["deadline", "resize"] as const)(
    "retires a deferred claim after read-only revocation before %s",
    (trigger) => {
      vi.useFakeTimers();
      try {
        const { result, rerender } = renderHook(({ readOnly }) => useLiveTerminal("s1", readOnly, "live-ws"), {
          initialProps: { readOnly: false },
        });
        const ws = FakeWS.sockets[0]!;
        ws.open();
        const claims = () => ws.json().filter(({ type }) => type === "claim" || type === "claim_if_vacant");
        act(() => result.current.claimAfterResize(1000));
        expect(claims()).toEqual([{ type: "claim_if_vacant" }]);

        rerender({ readOnly: true });
        rerender({ readOnly: false });
        if (trigger === "deadline") {
          act(() => vi.advanceTimersByTime(1000));
        } else {
          act(() => result.current.sendResize(100, 31));
          expect(ws.json()).toContainEqual({ type: "resize", cols: 100, rows: 31 });
        }
        expect(claims()).toEqual([{ type: "claim_if_vacant" }]);

        act(() => {
          result.current.claimAfterResize(1000);
          result.current.sendResize(101, 33);
        });
        expect(claims()).toEqual([{ type: "claim_if_vacant" }, { type: "claim" }]);
      } finally {
        vi.clearAllTimers();
        vi.useRealTimers();
      }
    },
  );

  it("does not accept input on a redial before the new socket confirms ownership", () => {
    const { result } = mount();
    const first = FakeWS.sockets[0]!;
    act(() => expect(result.current.sendData("old")).toBe(true));
    act(() => {
      first.readyState = FakeWS.CLOSING;
      expect(result.current.sendData("closing")).toBe(false);
      first.close();
      first.onclose?.(new CloseEvent("close", { code: 1006 }));
      expect(result.current.sendPaste("disconnected", true)).toBe(false);
    });
    act(() => window.dispatchEvent(new Event("online")));
    const next = FakeWS.sockets[1]!;
    act(() => {
      expect(result.current.sendData("dialing")).toBe(false);
      expect(result.current.sendPaste("dialing paste", false)).toBe(false);
    });
    next.open();
    act(() => {
      expect(result.current.sendData("unconfirmed")).toBe(false);
      expect(result.current.sendPaste("unconfirmed paste", false)).toBe(false);
    });
    next.deliver({ type: "size_owner", is_owner: true });
    act(() => expect(result.current.sendData("fresh")).toBe(true));
    expect(next.bytes()).toEqual(["fresh"]);
    expect(next.json().filter((message) => message.type === "paste")).toEqual([]);
  });

  it.each([
    { sessionId: "s2", wsPath: "live-ws" },
    { sessionId: "s1", wsPath: "/other/live-ws" },
  ])("retires a deferred claim when the target changes to $sessionId $wsPath", (target) => {
    vi.useFakeTimers();
    try {
      const { result, rerender } = renderHook(({ sessionId, wsPath }) => useLiveTerminal(sessionId, false, wsPath), {
        initialProps: { sessionId: "s1", wsPath: "live-ws" },
      });
      FakeWS.sockets[0]!.open();
      act(() => result.current.claimAfterResize(1000));
      rerender(target);
      const next = FakeWS.sockets[1]!;
      next.open();
      act(() => result.current.sendResize(100, 31));
      act(() => vi.advanceTimersByTime(1000));
      expect(next.json()).not.toContainEqual({ type: "claim" });
      act(() => {
        result.current.claimAfterResize(1000);
        result.current.sendResize(101, 33);
      });
      expect(next.json()).toContainEqual({ type: "claim" });
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("retires an explicit reconnect claim after read-only revocation", () => {
    const { result, rerender } = renderHook(({ readOnly }) => useLiveTerminal("s1", readOnly, "live-ws"), {
      initialProps: { readOnly: false },
    });
    const first = FakeWS.sockets[0]!;
    first.open();
    const claims = (ws: FakeWS) => ws.json().filter(({ type }) => type === "claim" || type === "claim_if_vacant");

    act(() => result.current.reconnectAndClaim());
    rerender({ readOnly: true });
    act(() => first.onclose?.(new CloseEvent("close")));
    const observer = FakeWS.sockets[1]!;
    observer.open();
    expect(claims(observer)).toEqual([]);

    rerender({ readOnly: false });
    act(() => result.current.manualReconnect());
    act(() => observer.onclose?.(new CloseEvent("close")));
    const writable = FakeWS.sockets[2]!;
    writable.open();
    expect(claims(writable)).toEqual([{ type: "claim_if_vacant" }]);

    act(() => result.current.reconnectAndClaim());
    act(() => writable.onclose?.(new CloseEvent("close")));
    const explicit = FakeWS.sockets[3]!;
    explicit.open();
    expect(claims(explicit)).toEqual([{ type: "claim" }]);
  });

  it("accepts only a correlated Compose receipt and never replays an unconfirmed submission", async () => {
    const { result, ws } = mount();
    expect(result.current.state.connected).toBe(true);
    act(() => expect(result.current.submitPaste("pending")).toBe(false));
    ws.deliver({ type: "size_owner", is_owner: false });
    act(() => expect(result.current.submitPaste("observer")).toBe(false));
    expect(ws.json().filter(({ type }) => type === "paste")).toEqual([]);
    ws.deliver({ type: "size_owner", is_owner: true });
    const receipt = result.current.submitPaste("owner");
    expect(ws.json().filter(({ type }) => type === "paste")).toEqual([
      { type: "paste", text: "owner", submit: true, request_id: 3 },
    ]);
    ws.deliver({ type: "paste_result", request_id: 2, result: "delivered" });
    expect(result.current.submitPaste("duplicate")).toBe(false);
    ws.deliver({ type: "paste_result", request_id: 3, result: "delivered" });
    expect(await receipt).toBe("delivered");
    const unconfirmed = result.current.submitPaste("without ack");
    act(() => {
      ws.close();
      ws.onclose?.(new CloseEvent("close", { code: 1006 }));
    });
    expect(await unconfirmed).toBe("unconfirmed");
    act(() => window.dispatchEvent(new Event("online")));
    const next = FakeWS.sockets.at(-1)!;
    next.open();
    next.deliver({ type: "size_owner", is_owner: true });
    expect(next.json().filter(({ type }) => type === "paste")).toEqual([]);
  });

  it("sends never-queued keys only to a confirmed owner, and replays none tapped while the socket was down", () => {
    const { result, ws } = mount();
    act(() => expect(result.current.sendKeysNow("\x1b[Z")).toBe(false));
    ws.deliver({ type: "size_owner", is_owner: true });
    act(() => expect(result.current.sendKeysNow("\x1b[Z")).toBe(true));
    expect(ws.bytes()).toEqual(["\x1b[Z"]);
    ws.readyState = FakeWS.CLOSED;
    act(() => {
      expect(result.current.sendKeysNow("\x1b[Z")).toBe(false);
      expect(result.current.sendKeysNow("\x1b[Z")).toBe(false);
    });
    act(() => window.dispatchEvent(new Event("online")));
    const next = FakeWS.sockets[1]!;
    next.open();
    next.deliver({ type: "size_owner", is_owner: true });
    expect(next.bytes()).toEqual([]);
  });

  it("forgets the old socket's owner when a reconnect replaces it before its close", () => {
    const { result, ws } = mount();
    ws.deliver({ type: "size_owner", is_owner: false, owner: "tui" });
    expect(result.current.state).toMatchObject({ ownerKnown: true, isOwner: false, ownerKind: "tui" });
    ws.readyState = FakeWS.CLOSING;
    act(() => window.dispatchEvent(new Event("online")));
    expect(FakeWS.sockets).toHaveLength(2);
    expect(result.current.state).toMatchObject({ ownerKnown: false, isOwner: false, ownerKind: null });
  });

  it("does not replay a writable grid or unsent input when reconnecting as an observer", () => {
    const { result, rerender } = renderHook(({ readOnly }) => useLiveTerminal("s1", readOnly, "live-ws"), {
      initialProps: { readOnly: false },
    });
    const first = FakeWS.sockets[0]!;
    first.open();
    act(() => {
      result.current.sendResize(99, 31);
      result.current.setWindow(500);
      expect(result.current.sendPaste("unsent", false)).toBe(true);
    });
    rerender({ readOnly: true });
    first.readyState = FakeWS.CLOSED;
    act(() => window.dispatchEvent(new Event("online")));
    const next = FakeWS.sockets[1]!;
    next.open();
    next.deliver({ type: "size_owner", is_owner: true });
    expect(next.json().some(({ type }) => ["claim", "claim_if_vacant", "resize", "paste"].includes(String(type)))).toBe(
      false,
    );
    expect(next.bytes()).toEqual([]);
    expect(next.json()).toContainEqual({ type: "window", lines: 500 });
    next.deliver(frame(1, "still observing\n"));
    expect(result.current.state.frame?.content).toBe("still observing\n");
  });
});

describe("transport reason", () => {
  it("keeps the reason only while on the snapshot fallback", () => {
    const { result, ws } = mount();
    ws.deliver({ type: "transport", grid: false, reason: "pipe_owned" });
    expect(result.current.state).toMatchObject({ transport: "snapshot", transportReason: "pipe_owned" });

    ws.deliver({ type: "transport", grid: false });
    expect(result.current.state).toMatchObject({ transport: "snapshot", transportReason: null });

    ws.deliver({ type: "transport", grid: false, reason: "pipe_owned" });
    ws.deliver({ type: "transport", grid: true });
    expect(result.current.state).toMatchObject({ transport: "grid", transportReason: null });
  });

  it("reports only a grid transport to onGridTransport", () => {
    const onGridTransport = vi.fn();
    renderHook(() => useLiveTerminal("s1", false, "live-ws", undefined, onGridTransport));
    const ws = FakeWS.sockets[0]!;
    ws.open();
    ws.deliver({ type: "transport", grid: false, reason: "pipe_owned" });
    ws.deliver({ type: "transport", grid: false });
    expect(onGridTransport).not.toHaveBeenCalled();
    ws.deliver({ type: "transport", grid: true });
    expect(onGridTransport).toHaveBeenCalledTimes(1);
  });

  it("drops the previous connection's transport and reason when a replacement socket opens", () => {
    vi.useFakeTimers();
    try {
      const { result, ws } = mount();
      ws.deliver({ type: "transport", grid: false, reason: "pipe_owned" });
      ws.readyState = FakeWS.CLOSED;
      act(() => ws.onclose?.(new CloseEvent("close")));
      expect(result.current.state.transportReason).toBe("pipe_owned");

      act(() => result.current.manualReconnect());
      FakeWS.sockets[1]!.open();
      expect(result.current.state).toMatchObject({ transport: null, transportReason: null });
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });
});

describe("size owner", () => {
  it("names the owner's kind only for a non-owner and only for a kind it knows (#5543)", () => {
    const cases: [Record<string, unknown>, string | null][] = [
      [{ is_owner: false, owner: "tui" }, "tui"],
      [{ is_owner: false, owner: "web" }, "web"],
      [{ is_owner: false }, null],
      [{ is_owner: false, owner: "tmux" }, null],
      [{ is_owner: true, owner: "tui" }, null],
    ];
    for (const [msg, kind] of cases) {
      const { result, ws, unmount } = mount();
      ws.deliver({ type: "size_owner", ...msg });
      expect(result.current.state.ownerKind, JSON.stringify(msg)).toBe(kind);
      unmount();
      FakeWS.sockets.length = 0;
    }
  });

  it("claims after the next grid report, so the Daemon resizes the pane to that grid once", () => {
    vi.useFakeTimers();
    try {
      const controls = (ws: FakeWS) =>
        ws
          .json()
          .filter(({ type }) => type === "resize" || type === "claim")
          .map((m) => (m.type === "claim" ? "claim" : `resize ${m.rows}`));
      // (what the view does after Take control, controls sent after the initial 20-row report)
      const cases: [string, (r: ReturnType<typeof mount>["result"]) => void, string[]][] = [
        ["a larger grid", (r) => act(() => r.current.sendResize(80, 24)), ["resize 24", "claim"]],
        ["the same grid", (r) => act(() => r.current.sendResize(80, 20)), ["claim"]],
        ["no report before the deadline", () => act(() => vi.advanceTimersByTime(1000)), ["claim"]],
        [
          "a report after the deadline",
          (r) => {
            act(() => vi.advanceTimersByTime(1000));
            act(() => r.current.sendResize(80, 24));
          },
          ["claim", "resize 24"],
        ],
      ];
      for (const [name, then, expected] of cases) {
        const { result, ws, unmount } = mount();
        act(() => result.current.sendResize(80, 20));
        const before = controls(ws).length;
        act(() => result.current.claimAfterResize(1000));
        expect(controls(ws).slice(before), name).toEqual([]);
        then(result);
        // At once: a report claims without waiting for the deadline.
        expect(controls(ws).slice(before), name).toEqual(expected);
        act(() => vi.advanceTimersByTime(5000));
        expect(controls(ws).slice(before), `${name}, no second claim`).toEqual(expected);
        unmount();
        FakeWS.sockets.length = 0;
      }
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("claims outright on a Reconnect from the top bar, and waits for a vacant lock on any other redial", () => {
    const redial = (ws: FakeWS) => {
      ws.readyState = FakeWS.CLOSED;
      act(() => ws.onclose?.(new CloseEvent("close")));
    };
    const { result, ws } = mount();
    act(() => result.current.reconnectAndClaim());
    redial(ws);
    const claimed = FakeWS.sockets[1]!;
    claimed.open();
    expect(claims(claimed)).toEqual(["claim"]);

    // The explicit claim is for that one socket; the next redial goes back to claim_if_vacant.
    act(() => result.current.manualReconnect());
    redial(claimed);
    const next = FakeWS.sockets[2]!;
    next.open();
    expect(claims(next)).toEqual(["claim_if_vacant"]);
  });

  it("keeps a Take control claim across retry dials that fail before opening", () => {
    vi.useFakeTimers();
    try {
      const { result } = mount();
      act(() => result.current.reconnectAndClaim());
      act(() => FakeWS.sockets[0]!.onclose?.(new CloseEvent("close")));
      const failed = FakeWS.sockets[1]!;

      // The replacement dies before it opens, and the retry still owes the user the pane.
      failed.readyState = FakeWS.CLOSED;
      act(() => failed.onclose?.(new CloseEvent("close", { code: 1006 })));
      act(() => vi.advanceTimersByTime(retryDelayMs(1)));
      const retried = FakeWS.sockets[2]!;
      expect(retried).not.toBe(failed);
      retried.open();
      expect(claims(retried)).toEqual(["claim"]);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("drops a Take control claim once the retries run out, so a later show dials for a vacant pane", () => {
    vi.useFakeTimers();
    try {
      const { result } = mount();
      act(() => result.current.reconnectAndClaim());
      act(() => FakeWS.sockets[0]!.onclose?.(new CloseEvent("close")));

      // Every dial fails before it opens, until the retries are spent and the takeover is given up.
      for (let dial = 1; ; dial += 1) {
        const failed = FakeWS.sockets[dial]!;
        failed.readyState = FakeWS.CLOSED;
        act(() => failed.onclose?.(new CloseEvent("close", { code: 1006 })));
        if (!result.current.state.reconnecting) break;
        act(() => vi.advanceTimersByTime(retryDelayMs(MAX_RETRIES)));
      }
      const spent = FakeWS.sockets.length;

      // A show after the give-up redials, and this socket asks for a vacant pane rather than seizing one.
      setVisibility("hidden");
      act(() => document.dispatchEvent(new Event("visibilitychange")));
      setVisibility("visible");
      act(() => document.dispatchEvent(new Event("visibilitychange")));
      const shown = FakeWS.sockets[spent]!;
      expect(shown).toBeDefined();
      shown.open();
      expect(claims(shown)).toEqual(["claim_if_vacant"]);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("keeps a resumed replacement waiting for a vacant claim when it dies before opening", () => {
    vi.useFakeTimers();
    try {
      const { ws } = mount();
      setVisibility("hidden");
      act(() => document.dispatchEvent(new Event("visibilitychange")));
      act(() => vi.advanceTimersByTime(5_000));
      setVisibility("visible");
      act(() => document.dispatchEvent(new Event("visibilitychange")));
      // Nothing answers the probe, so the resumed socket is replaced.
      act(() => vi.advanceTimersByTime(3_001));
      act(() => ws.onclose?.(new CloseEvent("close")));
      const failed = FakeWS.sockets[1]!;

      // A replacement that dies before it opens settles no claim, and its retry inherits none.
      failed.readyState = FakeWS.CLOSED;
      act(() => failed.onclose?.(new CloseEvent("close", { code: 1006 })));
      act(() => vi.advanceTimersByTime(retryDelayMs(1)));
      const retried = FakeWS.sockets[2]!;
      retried.open();
      expect(claims(retried)).toEqual(["claim_if_vacant"]);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("drops a claim the session teardown outlived, so the next session does not take the pane", () => {
    vi.useFakeTimers();
    try {
      const { result, rerender } = renderHook(
        ({ id }: { id: string | null }) => useLiveTerminal(id, false, "live-ws"),
        {
          initialProps: { id: "s1" as string | null },
        },
      );
      // The tap closed a CONNECTING socket whose close never reached the hook before the session went away.
      act(() => result.current.reconnectAndClaim());
      rerender({ id: null });
      rerender({ id: "s2" });

      const next = FakeWS.sockets.at(-1)!;
      next.open();
      expect(claims(next)).toEqual(["claim_if_vacant"]);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("keeps the claim of a Take control tap that closes a CONNECTING socket", () => {
    vi.useFakeTimers();
    try {
      const { result } = mount(false);
      // The unopened close settles no claim on its own; this redial asked for one.
      act(() => result.current.reconnectAndClaim());
      expect(FakeWS.sockets).toHaveLength(1);
      act(() => vi.advanceTimersByTime(retryDelayMs(1)));

      const next = FakeWS.sockets[1]!;
      next.open();
      expect(claims(next)).toEqual(["claim"]);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("keeps the claim Take control arms inside a resume probe's window", () => {
    vi.useFakeTimers();
    try {
      const { result } = mount();
      setVisibility("hidden");
      act(() => document.dispatchEvent(new Event("visibilitychange")));
      act(() => vi.advanceTimersByTime(5_000));
      setVisibility("visible");
      act(() => document.dispatchEvent(new Event("visibilitychange")));
      // The probe is a resync, and the resumed socket never answers it.
      act(() => vi.advanceTimersByTime(1_500));
      act(() => result.current.reconnectAndClaim());

      // The probe gives up before the close handshake does, and must leave that redial's claim alone.
      act(() => vi.advanceTimersByTime(1_501));
      expect(FakeWS.sockets).toHaveLength(1);
      act(() => vi.advanceTimersByTime(500));
      expect(FakeWS.sockets).toHaveLength(2);

      const next = FakeWS.sockets[1]!;
      next.open();
      expect(claims(next)).toEqual(["claim"]);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("keeps the claim of a Take control tap taken while a resume redial waits for its close", () => {
    vi.useFakeTimers();
    try {
      const { result, ws } = mount();
      setVisibility("hidden");
      act(() => document.dispatchEvent(new Event("visibilitychange")));
      act(() => vi.advanceTimersByTime(5_000));
      setVisibility("visible");
      act(() => document.dispatchEvent(new Event("visibilitychange")));
      // The probe gave up and its redial is still waiting for the close, so the tap lands on that redial.
      act(() => vi.advanceTimersByTime(3_001));
      act(() => result.current.reconnectAndClaim());
      expect(FakeWS.sockets).toHaveLength(1);

      act(() => ws.onclose?.(new CloseEvent("close")));
      const next = FakeWS.sockets[1]!;
      next.open();
      expect(claims(next)).toEqual(["claim"]);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("keeps a Take control claim when Reconnect is pressed before the retry dials", () => {
    const { result } = mount(false);
    act(() => result.current.reconnectAndClaim());
    act(() => result.current.manualReconnect());

    const next = FakeWS.sockets[1]!;
    next.open();
    expect(claims(next)).toEqual(["claim"]);
  });

  it("claims a vacant lock on open and waits for the owner verdict", () => {
    const { result, ws } = mount();
    expect(result.current.state).toMatchObject({ isOwner: false, ownerKnown: false });
    expect(ws.json()).toContainEqual({ type: "claim_if_vacant" });

    ws.deliver({ type: "size_owner", is_owner: false });
    expect(result.current.state).toMatchObject({ isOwner: false, ownerKnown: true });
    ws.deliver({ type: "size_owner", is_owner: true });
    expect(result.current.state.isOwner).toBe(true);
  });

  it("drops input once ownership is denied instead of sending it after a later takeover", () => {
    const { result, ws } = mount();
    ws.deliver({ type: "size_owner", is_owner: false });
    let accepted: boolean | undefined;
    act(() => {
      accepted = result.current.sendData("x");
    });
    expect(accepted).toBe(false);

    ws.deliver({ type: "size_owner", is_owner: true });
    expect(ws.bytes()).toEqual([]);
    act(() => {
      accepted = result.current.sendData("y");
    });
    expect(accepted).toBe(true);
    expect(ws.bytes()).toEqual(["y"]);
  });

  it("queues the first typed bytes until a newly selected session owns the pane", () => {
    const { result, ws } = mount(false);
    let accepted: boolean | undefined;
    act(() => {
      accepted = result.current.sendData("first");
    });
    expect(accepted).toBe(true);
    ws.open();
    expect(ws.bytes()).toEqual([]);
    ws.deliver({ type: "size_owner", is_owner: true });
    expect(ws.bytes()).toEqual(["first"]);
  });

  it("sends pastes as a JSON message, queued in order with keystrokes and refused to a non-owner", () => {
    const { result, ws } = mount(false);
    const accepted: boolean[] = [];
    act(() => {
      accepted.push(result.current.sendData("a"));
      accepted.push(result.current.sendPaste("two\nlines", true));
    });
    ws.open();
    ws.deliver({ type: "size_owner", is_owner: true });
    const input = ws.sent.slice(-2).map((d) => (typeof d === "string" ? JSON.parse(d) : new TextDecoder().decode(d)));
    expect(input).toEqual(["a", { type: "paste", text: "two\nlines", submit: true }]);

    ws.deliver({ type: "size_owner", is_owner: false });
    act(() => {
      accepted.push(result.current.sendPaste("late", false));
    });
    expect(accepted).toEqual([true, true, false]);
    expect(ws.json().filter((m) => m.type === "paste")).toHaveLength(1);
  });

  it("claims on take-over and keeps reporting its grid while a non-owner", () => {
    const { result, ws } = mount();
    ws.deliver({ type: "size_owner", is_owner: false });
    ws.sent.length = 0;
    act(() => result.current.claim());
    act(() => result.current.sendResize(52, 20));
    expect(ws.json()).toEqual(expect.arrayContaining([{ type: "claim" }, { type: "resize", cols: 52, rows: 20 }]));
  });

  it("ignores a superseded socket closing after its replacement owns the pane", () => {
    const { result, ws } = mount();
    ws.readyState = FakeWS.CLOSED;
    act(() => window.dispatchEvent(new Event("online")));
    const replacement = FakeWS.sockets[1]!;
    replacement.open();
    replacement.deliver({ type: "size_owner", is_owner: true });
    act(() => ws.onclose?.(new CloseEvent("close")));
    expect(result.current.state).toMatchObject({ isOwner: true, ownerKnown: true });
  });

  it("resets ownership when the active socket closes", () => {
    vi.useFakeTimers();
    try {
      const { result, ws } = mount();
      ws.deliver({ type: "size_owner", is_owner: true });
      act(() => ws.onclose?.(new CloseEvent("close")));
      expect(result.current.state).toMatchObject({ isOwner: false, ownerKnown: false });
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });
  it("flags a dead pane on close 4001 without redialing, and clears it when a socket opens again", () => {
    vi.useFakeTimers();
    try {
      const { result, ws } = mount();
      ws.readyState = FakeWS.CLOSED;
      act(() => ws.onclose?.(new CloseEvent("close", { code: 4001 })));
      expect(result.current.state).toMatchObject({ paneDead: true, reconnecting: false });
      act(() => vi.advanceTimersByTime(60_000));
      expect(FakeWS.sockets).toHaveLength(1);

      act(() => result.current.manualReconnect());
      FakeWS.sockets[1]!.open();
      expect(result.current.state.paneDead).toBe(false);
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("redials a live socket once it closes, without counting a retry or showing the reconnect banner", () => {
    vi.useFakeTimers();
    try {
      const { result, ws } = mount();
      act(() => result.current.manualReconnect());
      act(() => result.current.manualReconnect());
      expect(ws.readyState).toBe(FakeWS.CLOSED);
      expect(FakeWS.sockets).toHaveLength(1);
      expect(result.current.state).toMatchObject({ connected: true, reconnecting: false });

      act(() => ws.onclose?.(new CloseEvent("close")));
      expect(FakeWS.sockets).toHaveLength(2);
      expect(result.current.state).toMatchObject({ connected: false, reconnecting: false, retryCount: 0 });

      const next = FakeWS.sockets[1]!;
      next.open();
      next.readyState = FakeWS.CLOSED;
      act(() => next.onclose?.(new CloseEvent("close", { code: 1006 })));
      expect(result.current.state).toMatchObject({ reconnecting: true, retryCount: 1 });
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("holds automatic reconnects until a pending redial's socket closes", () => {
    vi.useFakeTimers();
    try {
      const { result, ws } = mount();
      act(() => result.current.manualReconnect());
      act(() => {
        window.dispatchEvent(new Event("online"));
      });
      expect(FakeWS.sockets).toHaveLength(1);

      act(() => ws.onclose?.(new CloseEvent("close")));
      expect(FakeWS.sockets).toHaveLength(2);
      expect(result.current.state).toMatchObject({ reconnecting: false, retryCount: 0 });
      const next = FakeWS.sockets[1]!;
      next.open();

      next.readyState = FakeWS.CLOSED;
      act(() => next.onclose?.(new CloseEvent("close", { code: 1006 })));
      expect(FakeWS.sockets).toHaveLength(2);
      expect(result.current.state).toMatchObject({ reconnecting: true, retryCount: 1 });
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("redials without waiting for a close handshake that stalls", () => {
    vi.useFakeTimers();
    try {
      const { result, ws } = mount();
      ws.deliver({ type: "size_owner", is_owner: true });
      ws.close = () => {
        ws.readyState = FakeWS.CLOSING;
      };
      act(() => result.current.manualReconnect());
      act(() => vi.advanceTimersByTime(1999));
      expect(FakeWS.sockets).toHaveLength(1);

      act(() => vi.advanceTimersByTime(1));
      expect(FakeWS.sockets).toHaveLength(2);
      expect(result.current.state).toMatchObject({
        connected: false,
        isOwner: false,
        ownerKnown: false,
        reconnecting: false,
        retryCount: 0,
      });

      ws.readyState = FakeWS.CLOSED;
      act(() => ws.onclose?.(new CloseEvent("close")));
      act(() => vi.advanceTimersByTime(60_000));
      expect(FakeWS.sockets).toHaveLength(2);
      expect(result.current.state).toMatchObject({ reconnecting: false, retryCount: 0 });
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });

  it("keeps retrying other closes without flagging a dead pane", () => {
    vi.useFakeTimers();
    try {
      const { result, ws } = mount();
      act(() => ws.onclose?.(new CloseEvent("close", { code: 1006 })));
      expect(result.current.state).toMatchObject({ paneDead: false, reconnecting: true });
    } finally {
      vi.clearAllTimers();
      vi.useRealTimers();
    }
  });
});
