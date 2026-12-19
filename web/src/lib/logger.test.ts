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
});
