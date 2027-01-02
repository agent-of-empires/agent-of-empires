// @vitest-environment jsdom

import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { setServerDown } from "../lib/connectionState";
import { tellAppCount } from "../lib/phoneApp";
import { APP_ANSWER_MS } from "../lib/pushDevice";
import { usePushSubscription, type PushState } from "./usePushSubscription";

type Hook = ReturnType<typeof usePushSubscription>;

// SERVER_KEY is base64url for the bytes of "ABC".
const SERVER_KEY = "QUJD";
const keyBytes = (s: string) => new TextEncoder().encode(s).buffer;

function makeSubscription(endpoint = "https://push.example/abc", key: ArrayBuffer | null = null) {
  const sub = {
    endpoint,
    options: { applicationServerKey: key },
    toJSON: () => ({ endpoint, keys: { p256dh: "key", auth: "auth" } }),
    unsubscribe: vi.fn(async () => true),
  };
  sub.unsubscribe.mockImplementation(async () => {
    if (currentSub === sub) currentSub = null;
    return true;
  });
  return sub;
}
type FakeSubscription = ReturnType<typeof makeSubscription>;

let currentSub: FakeSubscription | null;
let subscribeImpl: () => Promise<FakeSubscription>;
let calls: string[];

const IOS_UA = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X)";
const DISABLED_BY_SERVER = { status: { ok: true, body: { enabled: false } } };

type StubStatusResponse = { ok: boolean; body: unknown } | Error;
type StubUnsubscribeResponse = number | Error;

function setServiceWorkerReady(ready: Promise<unknown>) {
  Object.defineProperty(navigator, "serviceWorker", { configurable: true, value: { ready } });
}

function rejectServiceWorker(message: string) {
  const rejected = Promise.reject(new Error(message));
  rejected.catch(() => {});
  setServiceWorkerReady(rejected);
}

interface FetchOverrides {
  status?: { ok: boolean; body: unknown };
  statusResponses?: StubStatusResponse[] | (() => StubStatusResponse);
  statusError?: Error;
  vapid?: number;
  subscribe?: number;
  unsubscribe?: number;
  unsubscribeResponses?: StubUnsubscribeResponse[] | (() => StubUnsubscribeResponse);
  test?: number;
  testBody?: unknown;
}

function installFetch(overrides: FetchOverrides = {}) {
  calls = [];
  let statusIndex = 0;
  let unsubscribeIndex = 0;
  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      const named = new Headers(init?.headers).get("X-Aoe-Push-Endpoint");
      calls.push(named ? `${url} ${named}` : url);
      if (url.includes("/status")) {
        const responses = overrides.statusResponses;
        const response = typeof responses === "function" ? responses() : responses?.[statusIndex++];
        if (response instanceof Error) throw response;
        if (overrides.statusError) throw overrides.statusError;
        const o = response ?? overrides.status ?? { ok: true, body: { enabled: true } };
        return new Response(JSON.stringify(o.body), { status: o.ok ? 200 : 500 });
      }
      if (url.includes("/vapid-public-key")) {
        return new Response(JSON.stringify({ public_key: SERVER_KEY }), { status: overrides.vapid ?? 200 });
      }
      if (url.includes("/test")) {
        return new Response(JSON.stringify(overrides.testBody ?? {}), { status: overrides.test ?? 200 });
      }
      if (url.includes("/unsubscribe")) {
        const responses = overrides.unsubscribeResponses;
        const response = typeof responses === "function" ? responses() : responses?.[unsubscribeIndex++];
        if (response instanceof Error) throw response;
        return new Response("{}", { status: response ?? overrides.unsubscribe ?? 200 });
      }
      const status = url.includes("/subscribe") ? overrides.subscribe : 200;
      return new Response("{}", { status: status ?? 200 });
    }),
  );
}

function setPermission(perm: NotificationPermission) {
  vi.stubGlobal(
    "Notification",
    Object.assign(vi.fn(), { permission: perm, requestPermission: vi.fn(async () => perm) }),
  );
}

function setUserAgent(ua: string) {
  Object.defineProperty(navigator, "userAgent", { configurable: true, value: ua });
}

function setInsecureHost(hostname: string) {
  Object.defineProperty(window, "isSecureContext", { configurable: true, value: false });
  Object.defineProperty(window, "location", { configurable: true, value: { hostname } });
}

const removePushManager = () => delete (window as unknown as { PushManager?: unknown }).PushManager;
const noSubscription = () => {
  currentSub = null;
};
const called = (fragment: string) => calls.some((u) => u.includes(fragment));

const originalDescriptors = {
  serviceWorker: Object.getOwnPropertyDescriptor(navigator, "serviceWorker"),
  userAgent: Object.getOwnPropertyDescriptor(navigator, "userAgent"),
};

beforeEach(() => {
  localStorage.clear();
  currentSub = makeSubscription();
  subscribeImpl = async () => (currentSub = makeSubscription());
  const pushManager = { getSubscription: vi.fn(async () => currentSub), subscribe: vi.fn(() => subscribeImpl()) };
  setServiceWorkerReady(Promise.resolve({ pushManager }));
  installFetch();
  setPermission("granted");
  setUserAgent("Mozilla/5.0 (Macintosh)");
  vi.stubGlobal("PushManager", function PushManager() {});
  vi.stubGlobal(
    "matchMedia",
    vi.fn(() => ({ matches: false })),
  );
  Object.defineProperty(window, "isSecureContext", { configurable: true, value: true });
  vi.stubGlobal("atob", (s: string) => Buffer.from(s, "base64").toString("binary"));
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  for (const [key, descriptor] of Object.entries(originalDescriptors)) {
    if (descriptor) Object.defineProperty(navigator, key, descriptor);
  }
  delete (navigator as { maxTouchPoints?: number }).maxTouchPoints;
});

async function mountAndSettle() {
  const rendered = renderHook(() => usePushSubscription());
  await act(async () => {
    await new Promise((r) => setTimeout(r, 0));
    for (let i = 0; i < 10; i++) await Promise.resolve();
  });
  return rendered;
}

const unsupported = (reason: string): PushState => ({ kind: "unsupported", reason }) as PushState;
const error = (message: string): PushState => ({ kind: "error", message });

describe("usePushSubscription initial refresh", () => {
  it.each<[string, () => void, PushState]>([
    ["granted with a subscription", () => {}, { kind: "enabled" }],
    ["granted with no subscription", noSubscription, { kind: "off" }],
    ["denied permission", () => setPermission("denied"), { kind: "denied" }],
    ["push disabled on the server", () => installFetch(DISABLED_BY_SERVER), { kind: "disabled-by-server" }],
    ["a failing status endpoint", () => installFetch({ status: { ok: false, body: {} } }), { kind: "enabled" }],
    ["a rejected serviceWorker.ready", () => rejectServiceWorker("sw boom"), error("sw boom")],
    ["an insecure LAN origin", () => setInsecureHost("192.168.1.5"), unsupported("insecure-origin")],
    ["localhost over http", () => setInsecureHost("localhost"), { kind: "enabled" }],
    ["no PushManager", removePushManager, unsupported("no-api")],
    [
      "an iOS Safari tab",
      () => {
        removePushManager();
        setUserAgent(IOS_UA);
      },
      unsupported("ios-not-standalone"),
    ],
    [
      "an iPad Safari tab in desktop mode",
      () => {
        removePushManager();
        setUserAgent(
          "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 Version/17.0 Safari/605.1.15",
        );
        Object.defineProperty(navigator, "maxTouchPoints", { configurable: true, value: 5 });
      },
      unsupported("ios-not-standalone"),
    ],
  ])("with %s", async (_label, arrange, expected) => {
    arrange();
    const { result } = await mountAndSettle();
    expect(result.current.state).toEqual(expected);
  });

  it("re-registers an existing subscription with the server on open (#3386)", async () => {
    await mountAndSettle();
    expect(called("/api/push/subscribe")).toBe(true);
  });

  it("retains existing subscription intent when the initial status request fails", async () => {
    installFetch({ statusError: new Error("status unavailable") });
    const { result } = await mountAndSettle();
    expect(result.current.state).toEqual({ kind: "enabled" });
    expect(result.current.health).toBe("unknown");
    expect(localStorage.getItem("aoe.push.wanted")).toBe("1");
    expect(called("/api/push/subscribe")).toBe(false);

    noSubscription();
    installFetch(statusWith(serverSub({ registered: false, owned: false })));
    await act_(result, "refresh");
    expect(result.current.state).toEqual({ kind: "off" });
    expect(result.current.health).toBe("revoked");
    expect(called("/api/push/subscribe")).toBe(false);
  });
});

async function act_(result: { current: Hook }, action: keyof Omit<Hook, "state">) {
  await act(async () => {
    await result.current[action]();
  });
  return result.current.state;
}

describe("usePushSubscription in the phone app", () => {
  const subscription = { endpoint: "expo:example", keys: { p256dh: "key", auth: "auth" }, silent: false };

  function installApp(permission: NotificationPermission) {
    let held: typeof subscription | null = null;
    const app = {
      status: vi.fn(async () => ({ permission, subscription: held })),
      requestPermission: async () => permission,
      subscribe: vi.fn(async () => (held = subscription)),
      unsubscribe: vi.fn(async () => {
        held = null;
      }),
    };
    vi.stubGlobal("aoeAppPush", app);
    removePushManager();
    setUserAgent(IOS_UA);
    setInsecureHost("192.168.1.5");
    return app;
  }

  it("gives the app the number again once notifications are on, as it kept none before", async () => {
    installApp("granted");
    const setCount = vi.fn();
    vi.stubGlobal("aoeApp", { setCount });
    setUserAgent(`${IOS_UA} AoEApp/1`);
    tellAppCount({ count: 3, at: 100 });
    const { result } = await mountAndSettle();
    await act_(result, "enable");
    expect(setCount.mock.calls).toEqual([
      [3, 100],
      [3, 100],
    ]);
  });

  it("makes no keys when the phone refuses", async () => {
    const app = installApp("denied");
    const { result } = await mountAndSettle();
    expect(await act_(result, "enable")).toEqual({ kind: "denied" });
    expect(app.subscribe).not.toHaveBeenCalled();
    expect(called("/api/push/subscribe")).toBe(false);
  });

  it("forgets the keys when the server rejects the phone", async () => {
    const app = installApp("granted");
    installFetch({ subscribe: 403 });
    const { result } = await mountAndSettle();
    expect(await act_(result, "enable")).toEqual(error("Server returned 403 on subscribe"));
    expect(app.unsubscribe).toHaveBeenCalledOnce();
  });

  it("keeps the keys when the server may still send after a failed enable", async () => {
    const app = installApp("granted");
    installFetch({ subscribe: 500, unsubscribe: 500 });
    const { result } = await mountAndSettle();
    expect(await act_(result, "enable")).toEqual(error("Server returned 500 on subscribe"));
    expect(app.unsubscribe).not.toHaveBeenCalled();
  });

  it.each([
    { answer: 500, registered: true, problem: "Server returned 500" },
    { answer: new Error("offline"), registered: true, problem: "offline" },
    { answer: new Error("offline"), registered: false, problem: null }, // only the answer was lost
    { answer: 403, registered: true, problem: "Server returned 403" },
    { answer: 403, registered: false, problem: null }, // already gone
  ])("is off only when the server let go: $answer, registered $registered", async ({ answer, registered, problem }) => {
    const app = installApp("granted");
    installFetch({ unsubscribeResponses: () => answer, ...statusWith(serverSub({ registered })) });
    const { result } = await mountAndSettle();
    await act_(result, "enable");
    const state = await act_(result, "disable");
    expect(state).toEqual(problem ? { kind: "enabled", problem } : { kind: "off" });
    expect(app.unsubscribe).toHaveBeenCalledTimes(problem ? 0 : 1);
    expect(localStorage.getItem("aoe.push.wanted")).toBe(problem ? "t" : "0");
  });

  it("finishes turning off at a later refresh, and never signs up on the way", async () => {
    const app = installApp("granted");
    const { result } = await mountAndSettle();
    await act_(result, "enable");
    const offline = new Error("offline");
    let answer: StubStatusResponse = offline;
    installFetch({ unsubscribeResponses: () => offline, statusResponses: () => answer });
    const failed = { kind: "enabled", problem: "offline" };
    expect(await act_(result, "disable")).toEqual(failed);
    expect(await act_(result, "refresh")).toEqual(failed);
    app.status.mockRejectedValueOnce(offline);
    expect(await act_(result, "refresh")).toEqual(failed);
    answer = statusWith(serverSub()).status;
    expect(await act_(result, "refresh")).toEqual(failed);
    expect(result.current.health).toBe("not-wanted");

    answer = statusWith(serverSub({ registered: false, owned: false, session_bound: false })).status;
    expect(await act_(result, "refresh")).toEqual({ kind: "off" });
    expect(app.unsubscribe).toHaveBeenCalledOnce();
    expect(called("/api/push/subscribe")).toBe(false);
    expect(localStorage.getItem("aoe.push.wanted")).toBe("0");
  });

  it("wants notifications again when Enable follows a turn-off that failed", async () => {
    installApp("granted");
    installFetch({ unsubscribe: 500, ...statusWith(serverSub()) });
    const { result } = await mountAndSettle();
    await act_(result, "enable");
    await act_(result, "disable");
    expect(await act_(result, "enable")).toEqual({ kind: "enabled" });
    expect(await act_(result, "refresh")).toEqual({ kind: "enabled" });
    expect(localStorage.getItem("aoe.push.wanted")).toBe("1");
  });

  it("signs up again when the server encrypts with other keys", async () => {
    installApp("granted");
    const { result } = await mountAndSettle();
    await act_(result, "enable");
    for (const [p256dh, again] of [
      ["key", false],
      ["older", true],
    ] as const) {
      installFetch(statusWith(serverSub({ p256dh })));
      await act_(result, "refresh");
      expect(called("/api/push/subscribe")).toBe(again);
      expect(result.current.health).toBe("healthy");
    }
  });

  it("keeps a working device when the server refuses to renew it", async () => {
    const app = installApp("granted");
    const { result } = await mountAndSettle();
    await act_(result, "enable");
    installFetch({ subscribe: 403, ...statusWith(serverSub()) });
    expect((await act_(result, "enable")).kind).toBe("error");
    expect(called("/api/push/unsubscribe")).toBe(false);
    expect(app.unsubscribe).not.toHaveBeenCalled();
    expect(await act_(result, "refresh")).toEqual({ kind: "enabled" });
  });

  it("stays off when the server let go but the app kept its keys", async () => {
    const app = installApp("granted");
    installFetch(statusWith(serverSub({ registered: false, owned: false, session_bound: false })));
    const { result } = await mountAndSettle();
    await act_(result, "enable");
    app.unsubscribe.mockRejectedValue(new Error("keychain"));
    expect(await act_(result, "disable")).toEqual({ kind: "off" });

    calls = [];
    expect(await act_(result, "refresh")).toEqual({ kind: "off" });
    expect(called("/api/push/subscribe")).toBe(false);
    installFetch({ statusError: new Error("offline") });
    expect(await act_(result, "refresh")).toEqual({ kind: "off" });
  });

  it("leaves a phone that is gone to Re-subscribe, which makes new keys", async () => {
    const app = installApp("granted");
    const { result } = await mountAndSettle();
    await act_(result, "enable");
    const row = { registered: false, owned: false, session_bound: false, silent: null };
    installFetch(statusWith(serverSub({ ...row, last_failure: "gone", last_failure_at: "2026-09-01T10:00:00Z" })));
    for (let i = 0; i < 2; i++) await act_(result, "refresh");
    expect(called("/api/push/subscribe")).toBe(false);
    expect(result.current.health).toBe("delivery-failed");

    expect(await act_(result, "enable")).toEqual({ kind: "enabled" });
    expect(app.unsubscribe).toHaveBeenCalledOnce();
    expect(app.subscribe).toHaveBeenCalledTimes(2);
  });

  it.each([
    { stored: { silent: true }, subscribe: 200, again: true, health: "healthy" },
    { stored: { silent: true }, subscribe: 500, again: true, health: "healthy" }, // what is stored still works
    { stored: { silent: false }, subscribe: 200, again: false, health: "healthy" },
    { stored: { silent: false, p256dh: "old" }, subscribe: 200, again: true, health: "healthy" },
    { stored: { silent: true, p256dh: "old" }, subscribe: 500, again: true, health: "server-forgot" },
  ])("registers again when the app takes something else or has other keys: %o", async (row) => {
    const { stored, subscribe, again, health } = row;
    installApp("granted");
    const { result } = await mountAndSettle();
    await act_(result, "enable");
    installFetch({ subscribe, ...statusWith(serverSub(stored)) });
    calls = [];
    await act_(result, "refresh");
    expect(called("/api/push/subscribe")).toBe(again);
    expect(result.current.health).toBe(health);
  });

  it("registers no keys the app is still about to forget", async () => {
    const app = installApp("granted");
    const { result } = await mountAndSettle();
    await act_(result, "enable");
    const forget = app.unsubscribe.getMockImplementation()!;
    let finish = () => {};
    app.unsubscribe.mockImplementation(() => new Promise<void>((done) => (finish = done)).then(forget));
    vi.useFakeTimers();
    try {
      const disabled = act_(result, "disable");
      await vi.advanceTimersByTimeAsync(APP_ANSWER_MS);
      expect(await disabled).toEqual({ kind: "off" });

      calls = [];
      const enabled = act_(result, "enable");
      await vi.advanceTimersByTimeAsync(1_000);
      expect(called("/api/push/subscribe")).toBe(false);
      finish();
      expect(await enabled).toEqual({ kind: "enabled" });
      expect(app.subscribe).toHaveBeenCalledTimes(2); // new keys
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("usePushSubscription enable()", () => {
  it("requests permission, fetches the VAPID key, subscribes, and registers", async () => {
    noSubscription();
    const { result } = await mountAndSettle();
    expect(result.current.state).toEqual({ kind: "off" });
    expect(await act_(result, "enable")).toEqual({ kind: "enabled" });
    expect(called("/api/push/vapid-public-key") && called("/api/push/subscribe")).toBe(true);
  });

  it("replays a refresh asked for while permission is pending, so a Daemon with push off isn't offered", async () => {
    noSubscription();
    const { result } = await mountAndSettle();
    expect(result.current.state).toEqual({ kind: "off" });
    let answer!: (p: NotificationPermission) => void;
    vi.mocked(Notification.requestPermission).mockReturnValueOnce(new Promise((r) => (answer = r)));
    // The Daemon restarts with push off while the permission prompt is open.
    installFetch({ status: { ok: true, body: { enabled: false } }, vapid: 404 });
    let enabling!: Promise<void>;
    act(() => {
      enabling = result.current.enable();
    });
    await act(async () => {
      setServerDown(true);
      setServerDown(false);
      for (let i = 0; i < 10; i++) await Promise.resolve();
    });
    await act(async () => {
      answer("granted");
      await enabling;
      for (let i = 0; i < 10; i++) await Promise.resolve();
    });
    expect(result.current.state).toEqual({ kind: "disabled-by-server" });
  });

  it.each<[string, FetchOverrides, PushState]>([
    ["the status request fails", { statusError: new Error("status unavailable") }, error("status unavailable")],
    ["the status response is not OK", { status: { ok: false, body: {} } }, error("Could not fetch push status (500)")],
  ])("does not renew a subscription when %s", async (_label, overrides, expected) => {
    const existing = currentSub!;
    const subscribe = vi.fn(async () => makeSubscription("https://push.example/new", keyBytes("ABC")));
    subscribeImpl = subscribe;
    const { result } = await mountAndSettle();
    installFetch(overrides);

    expect(await act_(result, "enable")).toEqual(expected);
    expect(existing.unsubscribe).not.toHaveBeenCalled();
    expect(subscribe).not.toHaveBeenCalled();
    expect(currentSub).toBe(existing);
  });

  it("rolls back the browser subscription when the server rejects it", async () => {
    const sub = makeSubscription();
    subscribeImpl = async () => sub;
    const { result } = await mountAndSettle();
    installFetch({ subscribe: 422 });
    expect(await act_(result, "enable")).toEqual(error("Server returned 422 on subscribe"));
    expect(sub.unsubscribe).toHaveBeenCalled();
  });
});

describe("usePushSubscription enable() with an existing subscription", () => {
  it.each<[string, ArrayBuffer | null, boolean]>([
    ["keeps one bound to the server key", keyBytes("ABC"), false],
    ["replaces one bound to another key", keyBytes("XYZ"), true],
    ["replaces one whose key the browser hides", null, true],
  ])("%s", async (_label, key, replaced) => {
    const existing = makeSubscription("https://push.example/old", key);
    currentSub = existing;
    const { result } = await mountAndSettle();
    calls.length = 0;
    expect(await act_(result, "enable")).toEqual({ kind: "enabled" });
    expect(existing.unsubscribe).toHaveBeenCalledTimes(replaced ? 1 : 0);
    expect(called("/api/push/unsubscribe")).toBe(replaced);
    expect(called("/api/push/subscribe")).toBe(true);
  });

  it("skips requestPermission when already granted, since WebKit denies a gestureless request", async () => {
    const { result } = await mountAndSettle();
    await act_(result, "enable");
    expect(Notification.requestPermission).not.toHaveBeenCalled();
  });

  it.each<[string, boolean]>([
    ["a server error", false],
    ["a lost response after server removal", true],
  ])("continues renewal after %s during best-effort cleanup", async (_label, removed) => {
    const existing = makeSubscription("https://push.example/expired", keyBytes("ABC"));
    const replacement = makeSubscription("https://push.example/replacement", keyBytes("ABC"));
    currentSub = existing;
    const subscribe = vi.fn(async () => (currentSub = replacement));
    subscribeImpl = subscribe;
    let serverRegistered = true;
    installFetch({
      ...statusWith(
        serverSub({
          registered: true,
          owned: true,
          last_failure: "gone",
          last_failure_at: "2026-09-02T10:00:00Z",
        }),
      ),
      unsubscribeResponses: () => {
        if (removed) serverRegistered = false;
        return removed ? new Error("removal response lost") : 500;
      },
    });
    const { result } = await mountAndSettle();
    calls.length = 0;

    expect(await act_(result, "enable")).toEqual({ kind: "enabled" });
    expect(existing.unsubscribe).toHaveBeenCalledTimes(1);
    expect(subscribe).toHaveBeenCalledTimes(1);
    expect(currentSub).toBe(replacement);
    const removalIndex = calls.findLastIndex((url) => url.includes("/api/push/unsubscribe"));
    const registrationIndex = calls.findIndex((url) => url.includes("/api/push/subscribe"));
    expect(removalIndex).toBeGreaterThanOrEqual(0);
    expect(registrationIndex).toBeGreaterThan(removalIndex);
    expect(serverRegistered).toBe(!removed);
  });

  it("does not replace an endpoint when browser unsubscribe fails", async () => {
    const existing = makeSubscription("https://push.example/expired", keyBytes("ABC"));
    existing.unsubscribe.mockResolvedValue(false);
    currentSub = existing;
    subscribeImpl = vi.fn(async () => makeSubscription("https://push.example/should-not-exist", keyBytes("ABC")));
    installFetch(
      statusWith(
        serverSub({
          registered: false,
          owned: false,
          last_failure: "gone",
          last_failure_at: "2026-09-02T10:00:00Z",
        }),
      ),
    );
    const { result } = await mountAndSettle();

    expect(await act_(result, "enable")).toEqual({
      kind: "error",
      message: "Could not unsubscribe the expired notification subscription",
    });
    expect(subscribeImpl).not.toHaveBeenCalled();
  });
});

const statusWith = (subscription: unknown) => ({
  status: { ok: true, body: { enabled: true, public_key: SERVER_KEY, subscription } },
});
const serverSub = (over: object = {}) => ({
  registered: true,
  owned: true,
  last_success_at: null,
  last_failure_at: null,
  last_failure: null,
  ...over,
});

describe("usePushSubscription health", () => {
  it.each<[string, () => void, string, boolean]>([
    ["a healthy subscription", () => installFetch(statusWith(serverSub())), "healthy", false],
    [
      "a subscription the server forgot, re-posted silently",
      () => installFetch(statusWith(serverSub({ registered: false }))),
      "healthy",
      true,
    ],
    [
      "a revoked subscription the user still wants",
      () => {
        localStorage.setItem("aoe.push.wanted", "1");
        noSubscription();
      },
      "revoked",
      false,
    ],
    ["no subscription and no intent", noSubscription, "not-wanted", false],
    [
      "a subscription bound to an old server key",
      () => {
        currentSub = makeSubscription(undefined, keyBytes("XYZ"));
        installFetch(statusWith(serverSub()));
      },
      "key-mismatch",
      false,
    ],
    [
      "a push the service rejected",
      () => installFetch(statusWith(serverSub({ last_failure: "rejected", last_failure_at: "2026-09-01T10:00:00Z" }))),
      "delivery-failed",
      false,
    ],
  ])("classifies %s", async (_label, arrange, health, reposted) => {
    arrange();
    const { result } = await mountAndSettle();
    expect(result.current.health).toBe(health);
    expect(called("/api/push/subscribe")).toBe(reposted);
    expect(called("/api/push/status https://push.example/abc")).toBe(
      currentSub?.endpoint === "https://push.example/abc",
    );
  });

  it("re-registers a subscription stored before rows recorded their login session", async () => {
    installFetch({
      status: {
        ok: true,
        body: {
          enabled: true,
          public_key: SERVER_KEY,
          login_required: true,
          subscription: serverSub({ session_bound: false }),
        },
      },
    });
    const { result } = await mountAndSettle();
    // Only a bound row gets notification buttons on a passphrase daemon.
    expect(result.current.health).toBe("healthy");
    expect(called("/api/push/subscribe")).toBe(true);
  });

  it.each<[string, () => void, number, string]>([
    [
      "keeps key-mismatch after an unbound rebind",
      () => {
        currentSub = makeSubscription(undefined, keyBytes("XYZ"));
      },
      200,
      "key-mismatch",
    ],
    [
      "keeps key-mismatch when an unbound rebind POST fails",
      () => {
        currentSub = makeSubscription(undefined, keyBytes("XYZ"));
      },
      500,
      "key-mismatch",
    ],
    [
      "keeps delivery-failed after an unbound rebind",
      () => {
        installFetch({
          status: {
            ok: true,
            body: {
              enabled: true,
              public_key: SERVER_KEY,
              login_required: true,
              subscription: serverSub({
                session_bound: false,
                last_failure: "rejected",
                last_failure_at: "2026-09-01T10:00:00Z",
              }),
            },
          },
        });
      },
      200,
      "delivery-failed",
    ],
  ])("%s", async (_label, arrange, subscribe, health) => {
    installFetch({
      subscribe,
      status: {
        ok: true,
        body: {
          enabled: true,
          public_key: SERVER_KEY,
          login_required: true,
          subscription: serverSub({ session_bound: false }),
        },
      },
    });
    arrange();
    const { result } = await mountAndSettle();
    expect(result.current.health).toBe(health);
    expect(called("/api/push/subscribe")).toBe(true);
  });

  it("marks an unbound subscription incomplete when its rebind POST fails", async () => {
    installFetch({
      subscribe: 500,
      status: {
        ok: true,
        body: {
          enabled: true,
          public_key: SERVER_KEY,
          login_required: true,
          subscription: serverSub({ session_bound: false }),
        },
      },
    });
    const { result } = await mountAndSettle();
    expect(result.current.health).toBe("server-forgot");
    expect(called("/api/push/subscribe")).toBe(true);
  });

  it("keeps a failed save incomplete on a token-only daemon after a fresh status fetch", async () => {
    installFetch({
      subscribe: 500,
      status: {
        ok: true,
        body: {
          enabled: true,
          public_key: SERVER_KEY,
          subscription: serverSub({ session_bound: false }),
        },
      },
    });
    const { result } = await mountAndSettle();
    expect(result.current.health).toBe("server-forgot");
    expect(called("/api/push/subscribe")).toBe(true);

    calls.length = 0;
    await act_(result, "refresh");
    expect(result.current.health).toBe("server-forgot");
    expect(called("/api/push/subscribe")).toBe(true);
  });

  it("records intent on enable, clears it on disable, and treats an existing subscription as wanted", async () => {
    const { result } = await mountAndSettle();
    expect(localStorage.getItem("aoe.push.wanted")).toBe("1");
    await act_(result, "disable");
    expect(localStorage.getItem("aoe.push.wanted")).toBe("0");
    expect(result.current.health).toBe("not-wanted");
    await act_(result, "enable");
    expect(localStorage.getItem("aoe.push.wanted")).toBe("1");
    expect(result.current.health).toBe("healthy");
  });

  it.each([
    { kept: true, server: 500, state: { kind: "enabled", problem: "Server returned 500" } },
    { kept: true, server: 200, state: { kind: "off" } },
    { kept: false, server: 500, state: { kind: "off" } },
  ])("turning off fails only when browser and server both keep it: $kept, $server", async ({ kept, server, state }) => {
    installFetch({ unsubscribeResponses: () => server });
    const { result } = await mountAndSettle();
    calls = [];
    if (kept) currentSub!.unsubscribe.mockRejectedValue(new Error("offline"));
    expect(await act_(result, "disable")).toEqual(state);
    // Neither is undone by a refresh, also when the browser still has its subscription.
    expect(await act_(result, "refresh")).toEqual(state);
    expect(called("/api/push/subscribe")).toBe(false);
  });

  it("fails to turn off when the choice can't be saved, and asks nobody", async () => {
    const { result } = await mountAndSettle();
    calls = [];
    const full = vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new DOMException("full", "QuotaExceededError");
    });
    expect(await act_(result, "disable")).toEqual({ kind: "enabled", problem: "" });
    expect(currentSub!.unsubscribe).not.toHaveBeenCalled();
    expect(calls).toEqual([]);
    full.mockRestore();
    expect(await act_(result, "disable")).toEqual({ kind: "off" });
  });

  it("turns off with a full storage, and a kept subscription stays off", async () => {
    const { result } = await mountAndSettle();
    currentSub!.unsubscribe.mockResolvedValue(false);
    const setItem = Storage.prototype.setItem;
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (this: Storage, key, value) {
      if (value.length > (this.getItem(key) ?? "").length) throw new DOMException("full", "QuotaExceededError");
      setItem.call(this, key, value);
    });
    expect(await act_(result, "disable")).toEqual({ kind: "off" });
    calls = [];
    installFetch(statusWith(serverSub({ registered: false })));
    expect(await act_(result, "refresh")).toEqual({ kind: "off" });
    expect(called("/api/push/subscribe")).toBe(false);
  });

  it("removes a row the server still has under a stored Off", async () => {
    localStorage.setItem("aoe.push.wanted", "0");
    currentSub!.unsubscribe.mockResolvedValue(false);
    installFetch({ unsubscribe: 500, ...statusWith(serverSub()) });
    const { result } = await mountAndSettle();
    expect(result.current.state).toEqual({ kind: "enabled", problem: "Server returned 500" });
    installFetch(statusWith(serverSub()));
    expect(await act_(result, "refresh")).toEqual({ kind: "off" });
    expect(localStorage.getItem("aoe.push.wanted")).toBe("0");
    expect(called("/api/push/subscribe")).toBe(false);
  });

  it("leaves an Off from another tab when the answer to Enable comes after it", async () => {
    noSubscription();
    const { result } = await mountAndSettle();
    const real = fetch;
    vi.stubGlobal("fetch", async (input: RequestInfo | URL, init?: RequestInit) => {
      if (String(input).endsWith("/subscribe")) localStorage.setItem("aoe.push.wanted", "0");
      return real(input, init);
    });
    await act_(result, "enable");
    expect(localStorage.getItem("aoe.push.wanted")).toBe("0");
  });

  it.each([
    { answer: 0, stored: "1", state: { kind: "enabled" } }, // the server took it, its answer was lost
    { answer: 422, stored: "0", state: { kind: "off" } },
  ])("keeps the choice of an Enable after Off, answer $answer", async ({ answer, stored, state }) => {
    localStorage.setItem("aoe.push.wanted", "0");
    noSubscription();
    const { result } = await mountAndSettle();
    installFetch({ subscribe: answer || 200 });
    const real = fetch;
    vi.stubGlobal("fetch", async (input: RequestInfo | URL, init?: RequestInit) => {
      const response = await real(input, init);
      if (!answer && String(input).endsWith("/subscribe")) throw new Error("offline");
      return response;
    });
    expect((await act_(result, "enable")).kind).toBe("error");
    expect(localStorage.getItem("aoe.push.wanted")).toBe(stored);
    installFetch(statusWith(serverSub()));
    expect(await act_(result, "refresh")).toEqual(state);
    expect(called("/api/push/unsubscribe")).toBe(false);
  });

  it.each([
    ["key-mismatch", "The push service rejected this device's key. Enable notifications again."],
    ["gone", "This device's subscription has expired. Enable notifications again."],
    [
      "ineligible",
      "This device is not registered for notifications with your current login. Enable notifications again.",
    ],
    ["rejected", "The push service did not deliver the test (rejected)."],
  ])("sendTest surfaces an undelivered %s test", async (reason, message) => {
    const { result } = await mountAndSettle();
    installFetch({ testBody: { delivered: 0, reason } });
    expect(await act_(result, "sendTest")).toEqual(error(message));
    expect(result.current.health).toBe("delivery-failed");
  });
});

// Holds the first status request until released, to order a refresh against actions.
function deferFirstStatus() {
  const real = fetch;
  let held = false;
  let release!: () => void;
  let started!: () => void;
  const released = new Promise<void>((r) => (release = r));
  const request = new Promise<void>((r) => (started = r));
  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      if (String(input).includes("/status") && !held) {
        held = true;
        started();
        await released;
      }
      return real(input, init);
    }),
  );
  return { request, release };
}

const flush = () =>
  act(async () => {
    for (let i = 0; i < 10; i++) await Promise.resolve();
  });

describe("usePushSubscription shared state and stale writes", () => {
  it("does not re-register a subscription that disable removed during a refresh", async () => {
    installFetch(statusWith(serverSub({ registered: false })));
    const status = deferFirstStatus();
    const { result } = renderHook(() => usePushSubscription());
    await act(async () => {
      await new Promise((r) => setTimeout(r, 0));
      await status.request;
    });
    await act_(result, "disable");
    status.release();
    await flush();
    expect(called("/api/push/subscribe")).toBe(false);
    expect(result.current.health).toBe("not-wanted");
    expect(result.current.state).toEqual({ kind: "off" });
  });

  it("stays off when a status from before the removal arrives after it", async () => {
    const { result } = await mountAndSettle();
    currentSub!.unsubscribe.mockResolvedValue(false);
    localStorage.setItem("aoe.push.wanted", "t");
    installFetch(statusWith(serverSub()));
    const real = fetch;
    const held: Record<string, () => void> = {};
    // Holds the first removal and the second status until the test lets them go.
    vi.stubGlobal("fetch", async (input: RequestInfo | URL, init?: RequestInit) => {
      const response = await real(input, init);
      const name = String(input).split("/").at(-1)!;
      const nth = calls.filter((u) => u.includes(`/${name}`)).length;
      if (`${name} ${nth}` === "unsubscribe 1" || `${name} ${nth}` === "status 2")
        await new Promise<void>((r) => (held[name] = r));
      return response;
    });
    const removing = result.current.refresh();
    await flush();
    const late = result.current.refresh();
    await flush();
    held.unsubscribe!();
    await act(() => removing);
    expect(localStorage.getItem("aoe.push.wanted")).toBe("0");
    held.status!();
    await act(() => late);
    expect(result.current.state).toEqual({ kind: "off" });

    installFetch(statusWith(serverSub({ registered: false })));
    expect(await act_(result, "refresh")).toEqual({ kind: "off" });
    expect(called("/api/push/subscribe")).toBe(false);
  });

  it("converges two mounted consumers and ignores a conflicting action in flight", async () => {
    noSubscription();
    const first = await mountAndSettle();
    const second = await mountAndSettle();
    let finishSubscribe!: () => void;
    const subscribeStarted = new Promise<void>((started) => {
      subscribeImpl = () =>
        new Promise((resolve) => {
          started();
          finishSubscribe = () => resolve((currentSub = makeSubscription()));
        });
    });
    let enabling!: Promise<void>;
    await act(async () => {
      enabling = first.result.current.enable();
      await subscribeStarted;
    });
    expect(second.result.current.state).toEqual({ kind: "subscribing" });
    await act_(second.result, "disable");
    expect(called("/api/push/unsubscribe")).toBe(false);
    await act(async () => {
      finishSubscribe();
      await enabling;
    });
    expect(first.result.current.state).toEqual({ kind: "enabled" });
    expect(second.result.current.state).toEqual({ kind: "enabled" });
    expect(second.result.current.health).toBe("healthy");
  });
});

describe("usePushSubscription mutations that outlive their consumers", () => {
  const WANTED = "aoe.push.wanted";

  it("finishes enable and reconciles a consumer remounted while it was in flight", async () => {
    noSubscription();
    const first = await mountAndSettle();
    const real = fetch;
    const serverEndpoints = new Set<string>();
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const endpoint = init?.body ? (JSON.parse(String(init.body)) as { endpoint?: string }).endpoint : undefined;
        const response = await real(input, init);
        if (response.ok && endpoint && String(input).endsWith("/api/push/subscribe")) serverEndpoints.add(endpoint);
        return response;
      }),
    );
    let finishSubscribe!: () => void;
    const subscribeStarted = new Promise<void>((started) => {
      subscribeImpl = () =>
        new Promise((resolve) => {
          started();
          finishSubscribe = () => resolve((currentSub = makeSubscription()));
        });
    });
    let enabling!: Promise<void>;
    await act(async () => {
      enabling = first.result.current.enable();
      await subscribeStarted;
    });
    first.unmount();
    const second = await mountAndSettle();
    expect(second.result.current.state).toEqual({ kind: "subscribing" });

    await act(async () => {
      finishSubscribe();
      await enabling;
    });

    expect(second.result.current.state).toEqual({ kind: "enabled" });
    expect(second.result.current.health).toBe("healthy");
    expect(currentSub).not.toBeNull();
    expect(localStorage.getItem(WANTED)).toBe("1");
    expect([...serverEndpoints]).toEqual([currentSub!.endpoint]);
  });

  it("waits for every overlapping refresh registration before disable unsubscribes", async () => {
    installFetch(statusWith(serverSub({ registered: false })));
    const real = fetch;
    const serverEndpoints = new Set<string>();
    const events: string[] = [];
    const posts: { release: () => void; committed: Promise<void> }[] = [];
    const waiters: { count: number; resolve: () => void }[] = [];
    const postsStarted = (count: number) =>
      posts.length >= count ? Promise.resolve() : new Promise<void>((resolve) => waiters.push({ count, resolve }));
    let unsubscribed!: () => void;
    const unsubscribeDone = new Promise<void>((r) => (unsubscribed = r));
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        const endpoint = init?.body ? (JSON.parse(String(init.body)) as { endpoint?: string }).endpoint : undefined;
        if (url.endsWith("/api/push/subscribe")) {
          const label = posts.length === 0 ? "A" : "B";
          let release!: () => void;
          let commit!: () => void;
          const held = new Promise<void>((r) => (release = r));
          posts.push({ release, committed: new Promise<void>((r) => (commit = r)) });
          waiters.filter((w) => posts.length >= w.count).forEach((w) => w.resolve());
          await held;
          const resp = await real(input, init);
          serverEndpoints.add(endpoint!);
          events.push(`commit ${label}`);
          commit();
          return resp;
        }
        const resp = await real(input, init);
        if (endpoint && url.endsWith("/api/push/unsubscribe")) {
          serverEndpoints.delete(endpoint);
          events.push("unsubscribe");
          unsubscribed();
        }
        return resp;
      }),
    );
    const { result } = renderHook(() => usePushSubscription());
    await act(async () => {
      await postsStarted(1);
      document.dispatchEvent(new Event("visibilitychange"));
      await postsStarted(2);
    });

    let disabling!: Promise<void>;
    await act(async () => {
      disabling = result.current.disable();
    });
    await act(async () => {
      posts[1].release();
      await posts[1].committed;
      // Without the fix Disable unsubscribes as soon as B settles; with it Disable stays
      // parked behind A, so the window below elapses with A still held.
      await Promise.race([unsubscribeDone, new Promise((r) => setTimeout(r, 100))]);
      posts[0].release();
      await posts[0].committed;
      await disabling;
    });

    expect(events).toEqual(["commit B", "commit A", "unsubscribe"]);
    expect([...serverEndpoints]).toEqual([]);
    expect(currentSub).toBeNull();
    expect(result.current.state).toEqual({ kind: "off" });
  });
});
