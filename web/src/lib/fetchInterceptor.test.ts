// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { classifyAuthError, isLoginAttemptPath } from "./fetchInterceptor";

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

vi.mock("./token", () => ({
  getToken: () => storedToken,
  saveToken: (t: string) => saveToken(t),
  clearToken: () => clearToken(),
}));
vi.mock("./deviceBinding", () => ({ getOrCreateDeviceBindingSecret: () => getOrCreateDeviceBindingSecret() }));
vi.mock("./connectionState", () => ({ isServerDown: () => serverDown }));
vi.mock("./toastBus", () => ({ reportError: (m: string) => reportError(m) }));

const json = (status: number, body: unknown, headers: Record<string, string> = {}) =>
  new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json", ...headers } });

describe("classifyAuthError", () => {
  it.each<[string, Response, string | null]>([
    ["200", json(200, { ok: true }), null],
    ["403", json(403, { error: "x" }), null],
    ["500", json(500, { error: "x" }), null],
    ["401 login_required", json(401, { error: "login_required" }), "login_required"],
    ["401 unauthorized", json(401, { error: "unauthorized" }), "unauthorized"],
    ["401 non-JSON", new Response("not json", { status: 401 }), "unauthorized"],
    ["401 without an error field", json(401, { message: "no error key" }), "unauthorized"],
  ])("%s", async (_name, res, expected) => {
    expect(await classifyAuthError(res)).toBe(expected);
  });

  it("leaves the original response body readable", async () => {
    const res = json(401, { error: "login_required" });
    await classifyAuthError(res);
    expect(await res.json()).toEqual({ error: "login_required" });
  });
});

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
    Object.defineProperty(document, "visibilityState", { value: "visible", configurable: true });
  });

  it("installs the wrapper exactly once", async () => {
    await install();
    const wrapped = window.fetch;
    mod.installFetchErrorToasts();
    expect(window.fetch).toBe(wrapped);
    expect(window.fetch).not.toBe(original);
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
      expect(onExpired).toHaveBeenCalledOnce();
      mod.resetTokenExpired();
      await window.fetch("/api/sessions");
      expect(onExpired).toHaveBeenCalledTimes(2);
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

    it("does not open token entry when switching to login aborts a poll's 401 body", async () => {
      await install();
      const poll = new AbortController();
      const body = new ReadableStream({
        start(stream) {
          poll.signal.addEventListener("abort", () => stream.error(poll.signal.reason), { once: true });
        },
      });
      original
        .mockResolvedValueOnce(new Response(body, { status: 401, headers: { "X-Aoe-Token": "rotated" } }))
        .mockResolvedValueOnce(json(401, { error: "login_required" }));
      const onLogin = listen(mod.LOGIN_REQUIRED_EVENT).mockImplementationOnce(() => poll.abort());
      const onExpired = listen(mod.TOKEN_EXPIRED_EVENT);

      const pendingPoll = window.fetch("/api/sessions", { signal: poll.signal });
      await window.fetch("/api/devices");
      await pendingPoll;

      expect(onLogin).toHaveBeenCalledOnce();
      expect(onExpired).not.toHaveBeenCalled();
      expect(clearToken).not.toHaveBeenCalled();
      expect(saveToken).not.toHaveBeenCalled();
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

    it.each<string | null>(["tok", null])(
      "a 200 rotation header on a request with its own Authorization is not saved (stored %s)",
      async (stored) => {
        storedToken = stored;
        await install();
        original.mockResolvedValue(json(200, {}, { "x-aoe-token": "rotated" }));
        await window.fetch("/api/sessions", { headers: { Authorization: "Bearer own" } });
        expect(saveToken).not.toHaveBeenCalled();
      },
    );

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

    it("a 403 judges the inline-elevation header the request was sent with", async () => {
      await install();
      const onElevation = listen(mod.ELEVATION_REQUIRED_EVENT);
      const req = new Request("http://localhost/api/settings", {
        method: "PATCH",
        headers: { [mod.INLINE_ELEVATION_HEADER]: "1" },
      });
      original.mockImplementation(async () => {
        req.headers.delete(mod.INLINE_ELEVATION_HEADER);
        return json(403, { error: "elevation_required" });
      });
      await window.fetch(req);
      expect(onElevation).not.toHaveBeenCalled();
    });

    it("a 403 on an inline-elevation request leaves the global prompt alone", async () => {
      await install();
      const onElevation = listen(mod.ELEVATION_REQUIRED_EVENT);
      const marked = { [mod.INLINE_ELEVATION_HEADER]: "1" };
      original.mockImplementation(async () => json(403, { error: "elevation_required" }));
      await window.fetch("/api/settings", { method: "PATCH", headers: marked });
      await window.fetch(new Request("http://localhost/api/settings", { method: "PATCH", headers: marked }));
      expect(onElevation).not.toHaveBeenCalled();
    });
  });

  it.each<[string, Response, string, RequestInit | undefined, boolean, string | null]>([
    ["an /api 5xx", json(503, {}), "/api/projects", undefined, false, "Server error 503 from /api/projects"],
    ["a 5xx while the server is known down", json(500, {}), "/api/projects", undefined, true, null],
    ["a non-/api 5xx", json(500, {}), "/static", undefined, false, null],
    // Every view that loads suggestions shows its own error.
    ["the suggestions snapshot", json(500, {}), "/api/suggestions", undefined, false, null],
    ["plugin discovery", json(503, {}), "/api/plugins/discover?q=x", undefined, false, null],
    [
      "a suggestions mutation",
      json(500, {}),
      "/api/suggestions/start",
      { method: "POST" },
      false,
      "Server error 500 from /api/suggestions/start",
    ],
    [
      "worker_not_ready on /acp/prompt",
      new Response("worker_not_ready", { status: 503 }),
      "/api/sessions/abc/acp/prompt",
      { method: "POST" },
      false,
      null,
    ],
    [
      "worker_capacity_full on /acp/prompt",
      new Response("worker_capacity_full (4/4)", { status: 503 }),
      "/api/sessions/abc/acp/prompt",
      { method: "POST" },
      false,
      "Server error 503 from /api/sessions/abc/acp/prompt",
    ],
    [
      "worker_not_ready off the prompt route",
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

  it.each<[string, Error, string, boolean, string | null]>([
    ["an /api failure", new TypeError("Failed to fetch"), "/api/projects", false, networkToast],
    ["a known-down server", new TypeError("Failed to fetch"), "/api/projects", true, null],
    ["the sessions poll, which raises the banner", new TypeError("Failed to fetch"), "/api/sessions", false, null],
    ["the suggestions snapshot", new TypeError("Failed to fetch"), "/api/suggestions", false, null],
    ["AbortError", new DOMException("aborted", "AbortError"), "/api/sessions", false, null],
    ["TimeoutError", new DOMException("timed out", "TimeoutError"), "/api/sessions", false, null],
    ["a non-/api path", new TypeError("Failed to fetch"), "/asset.js", false, null],
  ])("rethrows a network error for %s", async (_name, error, url, down, toast) => {
    serverDown = down;
    await install();
    original.mockRejectedValue(error);
    await expect(window.fetch(url)).rejects.toBe(error);
    if (toast) expect(reportError).toHaveBeenCalledWith(toast);
    else expect(reportError).not.toHaveBeenCalled();
  });

  it("suppresses network toasts on a device with no network", async () => {
    await install();
    original.mockRejectedValue(new TypeError("Failed to fetch"));
    vi.spyOn(navigator, "onLine", "get").mockReturnValue(false);
    await expect(window.fetch("/api/projects")).rejects.toThrow();
    expect(reportError).not.toHaveBeenCalled();
    vi.restoreAllMocks();
  });

  it("suppresses network toasts while hidden", async () => {
    await install();
    original.mockRejectedValue(new TypeError("Failed to fetch"));
    Object.defineProperty(document, "visibilityState", { value: "hidden", configurable: true });
    document.dispatchEvent(new Event("visibilitychange"));
    await expect(window.fetch("/api/projects")).rejects.toThrow();
    expect(reportError).not.toHaveBeenCalled();
  });

  it("suppresses network toasts only briefly after focus returns", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(10_000);
    await install();
    original.mockRejectedValue(new TypeError("Failed to fetch"));
    window.dispatchEvent(new Event("focus"));
    await expect(window.fetch("/api/projects")).rejects.toThrow();
    expect(reportError).not.toHaveBeenCalled();
    vi.setSystemTime(13_000);
    await expect(window.fetch("/api/projects")).rejects.toThrow();
    expect(reportError).toHaveBeenCalledWith(networkToast);
  });
});
