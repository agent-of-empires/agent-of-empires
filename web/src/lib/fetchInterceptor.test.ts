// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { isLoginAttemptPath } from "./fetchInterceptor";
import { READ_RETRY_PAUSE_MS } from "./readRetry";

const saveToken = vi.fn();
const clearToken = vi.fn();
let storedToken: string | null = null;
let bindingSecret: string | null = "binding-secret";
const getOrCreateDeviceBindingSecret = vi.fn(() => {
  if (bindingSecret === null) throw new Error("no binding");
  return bindingSecret;
});
let serverDown = false;
const reportError = vi.fn();
const noteAuthRejection = vi.fn();
const setAuthLockout = vi.fn();

vi.mock("./token", () => ({
  getToken: () => storedToken,
  saveToken: (t: string) => saveToken(t),
  clearToken: () => clearToken(),
}));
vi.mock("./deviceBinding", () => ({ getOrCreateDeviceBindingSecret: () => getOrCreateDeviceBindingSecret() }));
vi.mock("./connectionState", () => ({
  isServerDown: () => serverDown,
  noteAuthRejection: (signal: unknown) => noteAuthRejection(signal),
  setAuthLockout: (lockout: unknown) => setAuthLockout(lockout),
}));
vi.mock("./toastBus", () => ({ reportError: (m: string) => reportError(m) }));

const json = (status: number, body: unknown, headers: Record<string, string> = {}) =>
  new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json", ...headers } });

it.each([
  ["/api/login", true],
  ["/api/login/elevate", true],
  ["/api/login/passkey/start", true],
  ["/api/login/passkey/finish", true],
  ["/api/passkeys/register/finish", false],
  ["/api/login/status", false],
  ["/api/logout", false],
  ["/api/sessions", false],
  ["/api/login/something-else", false],
])("isLoginAttemptPath(%s) is %s", (path, expected) => {
  expect(isLoginAttemptPath(path)).toBe(expected);
});

describe("installFetchErrorToasts", () => {
  let original: ReturnType<typeof vi.fn>;
  let mod: typeof import("./fetchInterceptor");
  const listeners: [string, EventListener][] = [];

  async function install() {
    vi.resetModules();
    delete (window as unknown as { __aoeFetchPatched?: boolean }).__aoeFetchPatched;
    original = vi.fn();
    window.fetch = original as unknown as typeof fetch;
    mod = await import("./fetchInterceptor");
    mod.installFetchErrorToasts();
  }

  function listen(name: string) {
    const spy = vi.fn();
    window.addEventListener(name, spy);
    listeners.push([name, spy]);
    return spy;
  }

  const sentHeaders = (call = 0) => new Headers((original.mock.calls[call]![1] as RequestInit).headers);
  const networkToast = "Network error contacting /api/projects. Check your connection.";

  beforeEach(() => {
    vi.clearAllMocks();
    storedToken = null;
    bindingSecret = "binding-secret";
    serverDown = false;
  });

  afterEach(() => {
    for (const [name, spy] of listeners.splice(0)) window.removeEventListener(name, spy);
    vi.useRealTimers();
  });

  describe("request headers", () => {
    it.each<[string, string | null, string | null, string, RequestInit | undefined, Record<string, string | null>]>([
      [
        "token, binding, and request id on /api",
        "tok",
        "binding-secret",
        "/api/sessions",
        undefined,
        { Authorization: "Bearer tok", "X-Aoe-Device-Binding": "binding-secret", "X-Request-Id": "*" },
      ],
      [
        "caller headers kept",
        "tok",
        "binding-secret",
        "/api/sessions",
        { headers: { Authorization: "Bearer caller", "X-Request-Id": "caller-id" } },
        { Authorization: "Bearer caller", "X-Request-Id": "caller-id" },
      ],
      [
        "no request id off /api",
        "tok",
        "binding-secret",
        "/index.html",
        undefined,
        { Authorization: "Bearer tok", "X-Request-Id": null },
      ],
      [
        "no credentials available",
        null,
        null,
        "/api/sessions",
        undefined,
        { Authorization: null, "X-Aoe-Device-Binding": null, "X-Request-Id": "*" },
      ],
      [
        "a throwing binding secret",
        "tok",
        null,
        "/api/sessions",
        undefined,
        { Authorization: "Bearer tok", "X-Aoe-Device-Binding": null },
      ],
      [
        "an absolute same-origin URL",
        "tok",
        "binding-secret",
        `${window.location.origin}/api/sessions`,
        undefined,
        { "X-Request-Id": "*" },
      ],
    ])("%s", async (_name, token, secret, url, init, expected) => {
      storedToken = token;
      bindingSecret = secret;
      await install();
      original.mockResolvedValue(json(200, {}));
      await window.fetch(url, init);
      const headers = sentHeaders();
      for (const [key, value] of Object.entries(expected)) {
        if (value === "*") expect(headers.get(key)).toBeTruthy();
        else expect(headers.get(key)).toBe(value);
      }
    });

    it.each<[string, string | null, string | null]>([
      ["no credentials", null, null],
      ["credentials", "tok", "binding-secret"],
    ])("keeps a Request input's own headers with %s and no init", async (_name, token, secret) => {
      storedToken = token;
      bindingSecret = secret;
      await install();
      original.mockResolvedValue(json(200, {}));
      const req = new Request(`${window.location.origin}/api/sessions`, {
        method: "POST",
        headers: { Authorization: "Bearer own", "Content-Type": "application/json" },
      });
      await window.fetch(req);
      const headers = sentHeaders();
      expect(headers.get("Authorization")).toBe("Bearer own");
      expect(headers.get("Content-Type")).toBe("application/json");
      expect(headers.get("X-Request-Id")).toBeTruthy();
    });

    it("leaves cross-origin requests untouched", async () => {
      storedToken = "tok";
      await install();
      original.mockResolvedValue(json(200, {}));
      await window.fetch("https://example.com/api/thing");
      expect(original.mock.calls[0]![1]).toBeUndefined();
      expect(getOrCreateDeviceBindingSecret).not.toHaveBeenCalled();
    });
  });

  it("saves a rotated X-Aoe-Token only when present", async () => {
    await install();
    original.mockResolvedValueOnce(json(200, {})).mockResolvedValueOnce(json(200, {}, { "x-aoe-token": "rotated" }));
    await window.fetch("/api/sessions");
    expect(saveToken).not.toHaveBeenCalled();
    await window.fetch("/api/sessions");
    expect(saveToken).toHaveBeenCalledWith("rotated");
  });

  it.each<[string, string | null, string | null, Response, boolean]>([
    ["the token the request carried", "t1", "t1", json(200, {}, { "x-aoe-token": "t2" }), true],
    ["no token on a cookie-bound device", null, null, json(200, {}, { "x-aoe-token": "t2" }), true],
    ["a token saved while the request was in flight", "t1", "t3", json(200, {}, { "x-aoe-token": "t2" }), false],
    [
      "a token Connect saved before a login 401 landed",
      "old",
      "new",
      json(401, { error: "unauthorized" }, { "x-aoe-token": "old" }),
      false,
    ],
  ])("a rotated X-Aoe-Token, with %s stored", async (_name, sentWith, current, response, adopted) => {
    storedToken = sentWith;
    await install();
    let answer!: (res: Response) => void;
    original.mockReturnValueOnce(new Promise<Response>((resolve) => (answer = resolve)));
    const inFlight = window.fetch(response.status === 401 ? "/api/login" : "/api/sessions");
    storedToken = current;
    answer(response);
    await inFlight;
    expect(saveToken).toHaveBeenCalledTimes(adopted ? 1 : 0);
  });

  describe("auth failures", () => {
    it("a generic 401 clears the token and fires one deduped event until re-armed", async () => {
      await install();
      original.mockResolvedValue(json(401, { error: "unauthorized" }));
      const onExpired = listen(mod.TOKEN_EXPIRED_EVENT);
      await window.fetch("/api/sessions");
      await window.fetch("/api/sessions");
      expect(clearToken).toHaveBeenCalledTimes(2);
      expect(noteAuthRejection).toHaveBeenCalledTimes(2);
      expect(onExpired).toHaveBeenCalledOnce();
      mod.resetTokenExpired();
      await window.fetch("/api/sessions");
      expect(onExpired).toHaveBeenCalledTimes(2);
    });

    it.each([
      ["a sign-in page", "<!doctype html>"],
      ["an empty body", null],
      ["another service's JSON", '{"error":"denied"}'],
    ])("keeps the token after a 401 with %s, which the Daemon did not send", async (_, body) => {
      await install();
      original.mockResolvedValueOnce(new Response(body, { status: 401 }));
      const onExpired = listen(mod.TOKEN_EXPIRED_EVENT);
      await window.fetch("/api/sessions");
      expect(clearToken).not.toHaveBeenCalled();
      expect(noteAuthRejection).not.toHaveBeenCalled();
      expect(onExpired).not.toHaveBeenCalled();
    });

    it("surfaces a 429 rate_limited lockout with its retry-after", async () => {
      await install();
      original.mockResolvedValue(
        json(
          429,
          { error: "rate_limited", message: "Too many failed attempts. Try again in 900 seconds." },
          { "retry-after": "900" },
        ),
      );
      const controller = new AbortController();
      await window.fetch("/api/sessions", { signal: controller.signal });
      expect(noteAuthRejection).toHaveBeenCalledOnce();
      expect(noteAuthRejection).toHaveBeenCalledWith(controller.signal);
      expect(setAuthLockout).toHaveBeenCalledWith({
        message: "Too many failed attempts. Try again in 900 seconds.",
        retryAfterSecs: 900,
      });
    });

    it.each<[string, Response, unknown, boolean]>([
      [
        "rate_limited without a message uses retry-after",
        json(429, { error: "rate_limited" }, { "retry-after": "60" }),
        { message: "Too many failed attempts. Try again in 60 seconds.", retryAfterSecs: 60 },
        true,
      ],
      [
        "rate_limited without retry-after uses a generic message",
        json(429, { error: "rate_limited" }),
        { message: "Too many failed attempts. Try again later.", retryAfterSecs: null },
        true,
      ],
      [
        "a proxy 429 is neither an auth rejection nor an auth lockout",
        json(429, { error: "too_many_logins" }),
        undefined,
        false,
      ],
    ])("%s", async (_name, response, expected, isAuthRejection) => {
      await install();
      original.mockResolvedValue(response);
      await window.fetch("/api/sessions");
      if (isAuthRejection) expect(noteAuthRejection).toHaveBeenCalledOnce();
      else expect(noteAuthRejection).not.toHaveBeenCalled();
      if (expected === undefined) expect(setAuthLockout).not.toHaveBeenCalled();
      else expect(setAuthLockout).toHaveBeenCalledWith(expected);
    });

    it("clears the auth lockout on a successful API response", async () => {
      await install();
      original.mockResolvedValue(json(200, {}));
      await window.fetch("/api/sessions");
      expect(setAuthLockout).toHaveBeenCalledWith(null);
    });

    it.each<[string, string | null, boolean]>([
      ["no token", null, false],
      ["the previous token", "old", false],
      ["the current token", "new", true],
    ])("a 401 for a request sent under %s, landing after Connect", async (_name, sentWith, expires) => {
      storedToken = sentWith;
      await install();
      let answer!: (res: Response) => void;
      original.mockReturnValueOnce(new Promise<Response>((resolve) => (answer = resolve)));
      const onExpired = listen(mod.TOKEN_EXPIRED_EVENT);
      const inFlight = window.fetch("/api/settings");

      // Connect: save the new token, re-arm the event, verify it.
      storedToken = "new";
      mod.resetTokenExpired();
      original.mockResolvedValueOnce(json(200, { required: false }));
      expect((await window.fetch("/api/login/status")).ok).toBe(true);

      answer(json(401, { error: "unauthorized" }));
      await inFlight;
      expect(clearToken).toHaveBeenCalledTimes(expires ? 1 : 0);
      expect(onExpired).toHaveBeenCalledTimes(expires ? 1 : 0);
    });

    it("a 401 login_required asks for login without clearing the token", async () => {
      await install();
      original.mockResolvedValue(json(401, { error: "login_required" }));
      const onLogin = listen(mod.LOGIN_REQUIRED_EVENT);
      const onExpired = listen(mod.TOKEN_EXPIRED_EVENT);
      await window.fetch("/api/sessions");
      expect(onLogin).toHaveBeenCalledOnce();
      expect(onExpired).not.toHaveBeenCalled();
      expect(clearToken).not.toHaveBeenCalled();
    });

    it("a 401 whose body the switch to LoginPage aborts does not ask for a token", async () => {
      storedToken = "tok";
      await install();
      const poll = new AbortController();
      const cutOff = new ReadableStream<Uint8Array>({
        start(body) {
          poll.signal.addEventListener("abort", () => body.error(new DOMException("aborted", "AbortError")));
        },
      });
      original
        .mockResolvedValueOnce(new Response(cutOff, { status: 401 }))
        .mockResolvedValueOnce(json(401, { error: "login_required" }));
      // LoginPage replaces the dashboard, whose sessions poll is still reading its own 401.
      const onLogin = listen(mod.LOGIN_REQUIRED_EVENT).mockImplementation(() => poll.abort());
      const onExpired = listen(mod.TOKEN_EXPIRED_EVENT);
      const reading = window.fetch("/api/sessions", { signal: poll.signal });
      await window.fetch("/api/plugins/ui-state");
      expect((await reading).status).toBe(401);
      expect(onLogin).toHaveBeenCalledOnce();
      expect(onExpired).not.toHaveBeenCalled();
      expect(clearToken).not.toHaveBeenCalled();
    });

    it.each<[string, string | null, () => [RequestInfo, RequestInit?]]>([
      ["init headers, token stored", "tok", () => ["/api/sessions", { headers: { Authorization: "Bearer own" } }]],
      ["init headers, no token", null, () => ["/api/sessions", { headers: { Authorization: "Bearer own" } }]],
      [
        "a Request input, token stored",
        "tok",
        () => [new Request(`${window.location.origin}/api/sessions`, { headers: { Authorization: "Bearer own" } })],
      ],
      [
        "a Request input, no token",
        null,
        () => [new Request(`${window.location.origin}/api/sessions`, { headers: { Authorization: "Bearer own" } })],
      ],
    ])("a 401 for a request with its own Authorization (%s) leaves token state alone", async (_name, stored, args) => {
      storedToken = stored;
      await install();
      original.mockResolvedValue(json(401, { error: "unauthorized" }, { "x-aoe-token": "rotated" }));
      const onExpired = listen(mod.TOKEN_EXPIRED_EVENT);
      await window.fetch(...args());
      expect(clearToken).not.toHaveBeenCalled();
      expect(onExpired).not.toHaveBeenCalled();
      expect(saveToken).not.toHaveBeenCalled();
    });

    it.each(["/api/login", "/not-api"])("a 401 on %s fires no token event", async (path) => {
      await install();
      original.mockResolvedValue(json(401, { error: "unauthorized" }));
      const onExpired = listen(mod.TOKEN_EXPIRED_EVENT);
      await window.fetch(path);
      expect(onExpired).not.toHaveBeenCalled();
      if (path === "/not-api") expect(clearToken).not.toHaveBeenCalled();
    });

    it.each<[Response, number]>([
      [json(403, { error: "elevation_required" }), 1],
      [json(403, { error: "forbidden" }), 0],
      [new Response("nope", { status: 403 }), 0],
    ])("a 403 fires the elevation event only for elevation_required (%#)", async (response, calls) => {
      await install();
      original.mockResolvedValue(response);
      const onElevation = listen(mod.ELEVATION_REQUIRED_EVENT);
      await window.fetch("/api/sessions");
      expect(onElevation).toHaveBeenCalledTimes(calls);
    });
  });

  it.each<[string, Response, string, RequestInit | undefined, boolean, string | null]>([
    ["an /api 5xx", json(503, {}), "/api/projects", undefined, false, "Server error 503 from /api/projects"],
    ["a query string", json(500, {}), "/api/projects?q=x", undefined, false, "Server error 500 from /api/projects"],
    ["a 5xx while the server is known down", json(500, {}), "/api/projects", undefined, true, null],
    ["a non-/api 5xx", json(500, {}), "/static", undefined, false, null],
    // Every view that loads suggestions shows its own error.
    ["the suggestions snapshot", json(500, {}), "/api/suggestions", undefined, false, null],
    ["plugin discovery", json(503, {}), "/api/plugins/discover?q=x", undefined, false, null],
    ["a page's search", json(504, {}), "/api/plugins/acme.a/pages/p/search?q=x", undefined, false, null],
    ["the About watch", json(503, {}), "/api/about", undefined, false, null],
    ["the key for notifications", json(500, {}), "/api/push/vapid-public-key", undefined, false, null],
    ["turning notifications off", json(500, {}), "/api/push/unsubscribe", { method: "POST" }, false, null],
    ["a refused Daemon restart", json(500, {}), "/api/daemon/restart", { method: "POST" }, false, null],
    ["the speech server's models", json(502, {}), "/api/speech/models", undefined, false, null],
    [
      "a suggestions mutation",
      json(500, {}),
      "/api/suggestions/start",
      { method: "POST" },
      false,
      "Server error 500 from /api/suggestions/start",
    ],
    // Its caller says "Failed to stop session".
    ["a session action", json(500, {}), "/api/sessions/abc/stop", { method: "POST" }, false, null],
    // The session that sent it says so, or the bar does with the session's name.
    ["a prompt", json(500, {}), "/api/sessions/abc/acp/prompt", { method: "POST" }, false, null],
    ["a queued message's removal", json(500, {}), "/api/sessions/abc/queue/q1", { method: "DELETE" }, false, null],
    ["one with its token", json(500, {}), "/api/sessions/abc/queue/q1?removal=t1", { method: "DELETE" }, false, null],
    ["its withdrawal", json(503, {}), "/api/sessions/abc/queue/q1/keep", { method: "POST" }, false, null],
    ["an agent switch", json(500, {}), "/api/sessions/abc/acp/switch-agent", { method: "POST" }, false, null],
    ["a provider switch", json(500, {}), "/api/sessions/abc/acp/switch-provider", { method: "POST" }, false, null],
    [
      "queueing a message",
      json(500, {}),
      "/api/sessions/abc/queue",
      { method: "POST" },
      false,
      "Server error 500 from /api/sessions/abc/queue",
    ],
    [
      "another agent route",
      new Response("worker_not_ready", { status: 503 }),
      "/api/sessions/abc/acp/cancel",
      { method: "POST" },
      false,
      "Server error 503 from /api/sessions/abc/acp/cancel",
    ],
  ])("toast for %s", async (_name, response, url, init, down, toast) => {
    serverDown = down;
    await install();
    original.mockResolvedValue(response);
    await window.fetch(url, init);
    if (toast) expect(reportError).toHaveBeenCalledWith(toast);
    else expect(reportError).not.toHaveBeenCalled();
  });

  it.each<[string, Error, string, boolean, string | null, RequestInit?]>([
    ["an /api failure", new TypeError("Failed to fetch"), "/api/projects", false, networkToast],
    ["a query string", new TypeError("Failed to fetch"), "/api/projects?q=x", false, networkToast],
    ["a known-down server", new TypeError("Failed to fetch"), "/api/projects", true, null],
    ["the sessions poll, which raises the banner", new TypeError("Failed to fetch"), "/api/sessions", false, null],
    ["the suggestions snapshot", new TypeError("Failed to fetch"), "/api/suggestions", false, null],
    ["the About watch", new TypeError("Failed to fetch"), "/api/about", false, null],
    ["a Daemon restart", new TypeError("Failed to fetch"), "/api/daemon/restart", false, null, { method: "POST" }],
    ["AbortError", new DOMException("aborted", "AbortError"), "/api/sessions", false, null],
    ["TimeoutError", new DOMException("timed out", "TimeoutError"), "/api/sessions", false, null],
    ["a non-/api path", new TypeError("Failed to fetch"), "/asset.js", false, null],
  ])("rethrows a network error for %s", async (_name, error, url, down, toast, init) => {
    serverDown = down;
    await install();
    original.mockRejectedValue(error);
    await expect(window.fetch(url, init)).rejects.toBe(error);
    expect(reportError.mock.calls).toEqual(toast ? [[toast]] : []);
  });

  describe("a read whose connection is cut", () => {
    const cut = new TypeError("Failed to fetch");
    const read = (init?: RequestInit) => window.fetch("/api/projects", init);

    it("goes out once more, without a message", async () => {
      await install();
      original.mockRejectedValueOnce(cut).mockResolvedValue(json(200, {}));
      expect((await read()).status).toBe(200);
      expect(original).toHaveBeenCalledTimes(2);
      expect(reportError).not.toHaveBeenCalled();
    });

    it("gives one message when both tries fail", async () => {
      await install();
      original.mockRejectedValue(cut);
      await expect(read()).rejects.toBe(cut);
      expect(original).toHaveBeenCalledTimes(2);
      expect(reportError.mock.calls).toEqual([[networkToast]]);
    });

    it.each<[string, string, RequestInit | undefined, boolean]>([
      ["a write", "/api/projects", { method: "POST" }, false],
      ["the sessions poll, which has a retry of its own", "/api/sessions", undefined, false],
      ["another origin's", "https://example.com/api/projects", undefined, false],
      ["one while the server is known down", "/api/projects", undefined, true],
    ])("%s goes out once", async (_name, url, init, down) => {
      serverDown = down;
      await install();
      original.mockRejectedValue(cut);
      await expect(window.fetch(url, init)).rejects.toBe(cut);
      expect(original).toHaveBeenCalledOnce();
    });

    it.each(["session.archive", "session.trash"] as const)(
      "fails a plugin's %s instead of writing on a later answer",
      async (method) => {
        await install();
        const { runCall } = await import("../components/plugin/pageBridgeCalls");
        const url = "/api/plugins/acme.kit/sessions";
        original.mockRejectedValueOnce(cut).mockImplementation(async () => json(200, { sessions: [{ id: "s" }] }));
        const host = {} as Parameters<typeof runCall>[2];
        await expect(runCall({ method, sessionId: "s" }, "acme.kit", host)).rejects.toThrow("sessions unavailable");
        expect(original.mock.calls.map(([sent]) => sent)).toEqual([url]);
        // The same read that no write waits on still goes out once more.
        original.mockClear().mockRejectedValueOnce(cut);
        await expect(runCall({ method: "sessions.list" }, "acme.kit", host)).resolves.toEqual([{ id: "s" }]);
        expect(original.mock.calls.map(([sent]) => sent)).toEqual([url, url]);
      },
    );

    it("waits for the network when the page has just returned, and stays quiet as before", async () => {
      vi.useFakeTimers();
      await install();
      window.dispatchEvent(new Event("pageshow"));
      original.mockRejectedValue(cut);
      const reading = expect(read()).rejects.toBe(cut);
      await vi.advanceTimersByTimeAsync(READ_RETRY_PAUSE_MS - 1);
      expect(original).toHaveBeenCalledOnce();
      await vi.advanceTimersByTimeAsync(1);
      await reading;
      expect(original).toHaveBeenCalledTimes(2);
      expect(reportError).not.toHaveBeenCalled();
    });

    it("does not end a login made meanwhile, whose own rejection still counts", async () => {
      vi.useFakeTimers();
      await install();
      window.dispatchEvent(new Event("pageshow"));
      const refused = () => json(401, { error: "login_required" });
      original.mockRejectedValueOnce(cut).mockImplementation(async () => refused());
      const onLogin = listen(mod.LOGIN_REQUIRED_EVENT);
      const old = read();
      await vi.advanceTimersByTimeAsync(100);
      mod.noteSignIn();
      await vi.advanceTimersByTimeAsync(READ_RETRY_PAUSE_MS);
      expect((await old).status).toBe(401);
      expect(onLogin).not.toHaveBeenCalled();
      await read();
      expect(onLogin).toHaveBeenCalledOnce();
    });

    it.each(["abort", "server down"])("is given up when the pause ends in: %s", async (end) => {
      vi.useFakeTimers();
      await install();
      window.dispatchEvent(new Event("pageshow"));
      // Late enough that the failure alone would show the message.
      await vi.advanceTimersByTimeAsync(3000);
      original.mockRejectedValue(cut);
      const caller = new AbortController();
      const reading = expect(read({ signal: caller.signal })).rejects.toMatchObject({
        name: end === "abort" ? "AbortError" : "TypeError",
      });
      await vi.advanceTimersByTimeAsync(100);
      if (end === "abort") caller.abort();
      else {
        serverDown = true;
        await vi.advanceTimersByTimeAsync(READ_RETRY_PAUSE_MS);
      }
      await reading;
      expect(vi.getTimerCount()).toBe(0);
      expect(original).toHaveBeenCalledOnce();
      expect(reportError).not.toHaveBeenCalled();
    });
  });
});
