// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { preparationFetch, releasePreparationResponse } from "./preparationFetch";

beforeEach(() => vi.useFakeTimers());
afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

it("waits beyond the initial window on correlated advancing heartbeats without reposting", async () => {
  const answer = Promise.withResolvers<Response>();
  let revision = 0;
  const fetch = vi.fn<typeof globalThis.fetch>().mockImplementation(async (url, init) => {
    if (init?.method === "POST") return answer.promise;
    expect(String(url)).toMatch(/^\/api\/preparations\//);
    return Response.json({
      epoch: "boot",
      profile: "default",
      operation: "/api/suggestions/start-batch",
      revision: ++revision,
    });
  });
  vi.stubGlobal("fetch", fetch);
  const waiting = preparationFetch("/api/suggestions/start-batch", { method: "POST" }, 60);
  await vi.advanceTimersByTimeAsync(180);
  const response = Response.json({ results: [] });
  answer.resolve(response);
  expect(await waiting).toBe(response);
  expect(fetch.mock.calls.filter(([, init]) => init?.method === "POST")).toHaveLength(1);
  expect(new Headers(fetch.mock.calls[0]![1]?.headers).get("AoE-Preparation-Key")).toBeTruthy();
  expect(vi.getTimerCount()).toBe(0);
});

it.each(["recreate-container", "acp/switch-agent", "acp/switch-provider", "acp/disable"])(
  "sends one %s POST and follows advancing progress without Safari 17.4 APIs",
  async (action) => {
    const operation = `/api/sessions/s/${action}`;
    const answer = Promise.withResolvers<Response>();
    const controller = new AbortController();
    const addListener = vi.spyOn(controller.signal, "addEventListener");
    const removeListener = vi.spyOn(controller.signal, "removeEventListener");
    let revision = 0;
    const fetch = vi.fn<typeof globalThis.fetch>().mockImplementation(async (_url, init) => {
      if (init?.method === "POST") return answer.promise;
      return Response.json({
        epoch: "boot",
        profile: "default",
        operation,
        revision: ++revision,
      });
    });
    vi.stubGlobal("fetch", fetch);
    const nativeAny = AbortSignal.any;
    const withResolvers = Promise.withResolvers;
    Object.defineProperty(AbortSignal, "any", { configurable: true, value: undefined });
    Object.defineProperty(Promise, "withResolvers", { configurable: true, value: undefined });
    try {
      const waiting = preparationFetch(operation, { method: "POST", signal: controller.signal }, 60);
      await vi.advanceTimersByTimeAsync(180);
      expect(revision).toBeGreaterThan(6);
      expect(fetch.mock.calls.filter(([, init]) => init?.method === "POST")).toHaveLength(1);
      const response = Response.json({});
      answer.resolve(response);
      expect(await waiting).toBe(response);
      expect(fetch.mock.calls[0]![1]?.signal?.aborted).toBe(false);
      releasePreparationResponse(response);
      releasePreparationResponse(response);
      for (const [type, listener] of addListener.mock.calls) {
        if (type === "abort") expect(removeListener).toHaveBeenCalledWith("abort", listener);
      }
      expect(vi.getTimerCount()).toBe(0);
    } finally {
      Object.defineProperty(AbortSignal, "any", { configurable: true, value: nativeAny });
      Object.defineProperty(Promise, "withResolvers", { configurable: true, value: withResolvers });
      vi.restoreAllMocks();
    }
  },
);

it.each([false, true])(
  "keeps caller cancellation linked through the response body (fallback: %s)",
  async (fallback) => {
    const nativeAny = AbortSignal.any;
    if (fallback) Object.defineProperty(AbortSignal, "any", { configurable: true, value: undefined });
    const caller = new AbortController();
    const reason = new Error("caller stopped reading");
    const fetch = vi.fn<typeof globalThis.fetch>().mockImplementation(
      async (_url, init) =>
        new Response(
          new ReadableStream({
            start(stream) {
              init!.signal!.addEventListener("abort", () => stream.error(init!.signal!.reason), { once: true });
            },
          }),
        ),
    );
    vi.stubGlobal("fetch", fetch);
    try {
      const response = await preparationFetch("/api/sessions/s/ensure", { method: "POST", signal: caller.signal }, 60);
      const reading = response.text();
      caller.abort(reason);
      try {
        await expect(reading).rejects.toBe(reason);
      } finally {
        releasePreparationResponse(response);
      }
      expect(fetch).toHaveBeenCalledTimes(1);
      expect(vi.getTimerCount()).toBe(0);
    } finally {
      Object.defineProperty(AbortSignal, "any", { configurable: true, value: nativeAny });
    }
  },
);

it.each(["missing", "unrelated", "frozen"])("does not extend the quiet window for %s progress", async (kind) => {
  const fetch = vi.fn<typeof globalThis.fetch>().mockImplementation(async (_url, init) => {
    if (init?.method === "POST") return Promise.withResolvers<Response>().promise;
    if (kind === "missing") return new Response(null, { status: 404 });
    return Response.json({
      epoch: "boot",
      profile: "default",
      operation: kind === "unrelated" ? "/api/health" : "/api/sandbox/login",
      revision: 1,
    });
  });
  vi.stubGlobal("fetch", fetch);
  const result = preparationFetch("/api/sandbox/login", { method: "POST" }, 60).catch((e: unknown) => e);
  await vi.advanceTimersByTimeAsync(90);
  expect(await result).toMatchObject({ name: "TimeoutError" });
  expect(fetch.mock.calls.filter(([, init]) => init?.method === "POST")).toHaveLength(1);
  expect(fetch.mock.calls[0]![1]?.signal?.aborted).toBe(true);
});

it.each(["epoch", "profile"])("rejects a changed %s without sending the operation again", async (field) => {
  let revision = 0;
  vi.stubGlobal(
    "fetch",
    vi.fn<typeof globalThis.fetch>().mockImplementation(async (_url, init) => {
      if (init?.method === "POST") return Promise.withResolvers<Response>().promise;
      return Response.json({
        epoch: "boot",
        profile: "default",
        operation: "/api/sessions/s/ensure",
        revision: ++revision,
        ...(revision > 1 ? { [field]: "replacement" } : {}),
      });
    }),
  );
  const result = preparationFetch("/api/sessions/s/ensure", { method: "POST" }, 60).catch((e: unknown) => e);
  await vi.advanceTimersByTimeAsync(25);
  expect(await result).toMatchObject({
    message: "The server changed while preparing this request. Its outcome is unknown.",
  });
});

it("preserves caller cancellation and leaves non-preparation requests alone", async () => {
  const fetch = vi.fn<typeof globalThis.fetch>().mockResolvedValue(new Response(null));
  vi.stubGlobal("fetch", fetch);
  const controller = new AbortController();
  controller.abort();
  await expect(
    preparationFetch("/api/sessions/s/start", { method: "POST", signal: controller.signal }, 60),
  ).rejects.toMatchObject({ name: "AbortError" });
  expect(fetch).not.toHaveBeenCalled();
  const init = { method: "POST" };
  await preparationFetch("/api/sessions/s/stop", init, 60);
  expect(fetch).toHaveBeenCalledExactlyOnceWith("/api/sessions/s/stop", init);
});
