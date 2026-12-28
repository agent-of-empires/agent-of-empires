// @vitest-environment jsdom
import { describe, expect, it, beforeEach, afterEach, vi } from "vitest";

type Entry = { level: string; message: string; target?: string } & Record<string, unknown>;

async function freshLogger() {
  vi.resetModules();
  const mod = await import("./logger");
  mod.installClientLogger();
  return mod;
}

const setProperty = (target: object, key: string, value: unknown) =>
  Object.defineProperty(target, key, { configurable: true, value });

describe("logger", () => {
  let fetchMock: ReturnType<typeof vi.fn>;
  let restoreFixture: () => void;
  const entries = (call = 0): Entry[] => JSON.parse(fetchMock.mock.calls[call]![1].body).entries;
  const flush = () => vi.advanceTimersByTimeAsync(2000);

  beforeEach(() => {
    const properties = [
      [window, "location"],
      [navigator, "sendBeacon"],
      [navigator, "userAgent"],
    ] as const;
    const descriptors = properties.map(([target, key]) => Object.getOwnPropertyDescriptor(target, key));
    const windowListeners = vi.spyOn(window, "addEventListener");
    const documentListeners = vi.spyOn(document, "addEventListener");
    restoreFixture = () => {
      for (const [type, listener, options] of windowListeners.mock.calls) {
        window.removeEventListener(type, listener, options);
      }
      for (const [type, listener, options] of documentListeners.mock.calls) {
        document.removeEventListener(type, listener, options);
      }
      properties.forEach(([target, key], index) => {
        const descriptor = descriptors[index];
        if (descriptor) Object.defineProperty(target, key, descriptor);
        else Reflect.deleteProperty(target, key);
      });
    };
    vi.useFakeTimers();
    vi.setSystemTime(0);
    fetchMock = vi.fn().mockResolvedValue(new Response("ok", { status: 200 }));
    vi.stubGlobal("fetch", fetchMock);
    setProperty(window, "location", new URL("http://localhost/sessions/abc?token=secret#frag"));
    setProperty(navigator, "sendBeacon", undefined);
    setProperty(navigator, "userAgent", "vitest-agent");
  });

  afterEach(async () => {
    restoreFixture();
    await vi.runOnlyPendingTimersAsync();
    vi.clearAllTimers();
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("normalizes an Error and POSTs it on flush with a sanitized path", async () => {
    const { reportError } = await freshLogger();
    reportError(new Error("boom"), { target: "test", sessionId: "s1" });
    await flush();
    expect(fetchMock).toHaveBeenCalledTimes(1);
    const [url, init] = fetchMock.mock.calls[0]!;
    expect(url).toBe("/api/client-log");
    expect(init).toMatchObject({ method: "POST", keepalive: true, credentials: "include" });
    expect(entries()).toEqual([
      expect.objectContaining({
        level: "error",
        message: "boom",
        stack: expect.any(String),
        target: "test",
        sessionId: "s1",
        userAgent: "vitest-agent",
        path: "/sessions/abc#frag",
      }),
    ]);
  });

  it("keeps entries enqueued while a flush is in flight and sends them on the next flush", async () => {
    const { reportError } = await freshLogger();
    const first = Promise.withResolvers<Response>();
    fetchMock.mockImplementationOnce(() => first.promise).mockResolvedValue(new Response("ok"));
    reportError(new Error("first"));
    await flush();
    expect(fetchMock).toHaveBeenCalledTimes(1);

    reportError(new Error("second"));
    await flush();
    expect(fetchMock).toHaveBeenCalledTimes(1);

    first.resolve(new Response("ok"));
    await vi.advanceTimersByTimeAsync(0);
    await flush();
    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(entries(1).map((entry) => entry.message)).toEqual(["second"]);
  });

  it("aborts a hung flush so later entries deliver", async () => {
    const { reportError } = await freshLogger();
    let signal: AbortSignal | undefined;
    fetchMock.mockImplementationOnce((_url: string, init: RequestInit) => {
      const requestSignal = init.signal!;
      signal = requestSignal;
      return new Promise((_resolve, reject) => {
        requestSignal.addEventListener("abort", () => reject(new Error("aborted")));
      });
    });
    reportError(new Error("hung"));
    await flush();
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(signal?.aborted).toBe(false);

    await vi.advanceTimersByTimeAsync(5000);
    expect(signal?.aborted).toBe(true);

    reportError(new Error("after"));
    await flush();
    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(entries(1).map((entry) => entry.message)).toEqual(["after"]);
  });
});
