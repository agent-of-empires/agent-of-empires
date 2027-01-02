import assert from "node:assert/strict";
import { test } from "node:test";
import vm from "node:vm";
import {
  answerScript,
  bridgeScript,
  frontScript,
  hideInstallCardScript,
  openScript,
  readMessage,
  signOffScript,
} from "./bridge.ts";
import { linkTarget } from "./links.ts";
import { wasOpened } from "./opening.ts";
import {
  answerPush,
  forgetPush,
  onlyNewTaps,
  pageCount,
  resolveAction,
  tapTarget,
  type PushPhone,
  type StoredSubscription,
} from "./pushCalls.ts";

/** What the bridge touches of it. */
const DOCUMENT = { createElement: () => ({}), addEventListener: () => {}, hasFocus: () => true };
const HOME = { origin: "https://mini.example.ts.net", name: "mini" };

function phone(token: () => Promise<string>, names = new Map<string, string>()) {
  const kept = new Map<string, StoredSubscription>();
  let made = 0;
  const side: PushPhone = {
    permission: async (ask) => (ask ? "granted" : "default"),
    token,
    load: async (origin) => kept.get(origin) ?? null,
    create: async (origin, endpoint, name) => {
      names.set(origin, name);
      const sub = { endpoint, p256dh: `key ${++made}`, auth: "auth" };
      kept.set(origin, sub);
      return sub;
    },
    rename: async (origin, name) => void names.set(origin, name),
    forget: async (origin) => void kept.delete(origin),
    clearCount: async () => {},
    setCount: async () => {},
  };
  return side;
}

/** The dashboard's page with the app behind it. */
function page(side: PushPhone) {
  const window: Record<string, any> = { fetch: async () => new Response(), addEventListener: () => {} };
  class MutationObserver {
    observe() {}
  }
  const context = vm.createContext({
    window,
    document: DOCUMENT,
    MutationObserver,
    URL,
    location: new URL(HOME.origin),
  });
  window.ReactNativeWebView = {
    postMessage: async (text: string) => {
      const message = readMessage(text, "k");
      if (message?.kind !== "push") return;
      const answer = await answerPush(side, HOME, message.call, 5).then(
        (value) => ({ value }),
        (e: Error) => ({ error: e.message }),
      );
      vm.runInContext(answerScript(message.id, answer), context);
    },
  };
  vm.runInContext(bridgeScript("k", HOME.name, null, true), context);
  return window.aoeAppPush;
}

/** What comes out of the page's own world has other prototypes. */
const plain = (value: unknown) => JSON.parse(JSON.stringify(value));

test("the dashboard turns notifications on and off, with new keys each time and one set per computer", async () => {
  const side = phone(async () => "ExponentPushToken[example]");
  const app = page(side);
  assert.deepEqual(plain(await app.status()), { permission: "default", subscription: null });
  assert.equal(await app.requestPermission(), "granted");
  const subscription = {
    endpoint: "expo:ExponentPushToken[example]",
    keys: { p256dh: "key 1", auth: "auth" },
    silent: true,
  };
  assert.deepEqual(plain(await app.subscribe()), subscription);
  assert.deepEqual(plain((await app.status()).subscription), subscription);
  assert.equal(await side.load("https://work.example.ts.net"), null);
  await app.unsubscribe();
  assert.equal((await app.status()).subscription, null);
  assert.equal((await app.subscribe()).keys.p256dh, "key 2");
});

test("a call ends with an error, and leaves no keys, when Expo refuses or does not answer", async () => {
  const refused = page(phone(() => Promise.reject(new Error("no address"))));
  await assert.rejects(refused.subscribe(), { message: "no address" });
  const silent = page(phone(() => new Promise(() => {})));
  await assert.rejects(silent.subscribe(), { message: /did not answer/ });
  assert.equal((await silent.status()).subscription, null);
});

test("a message from a frame, or for a call there is not, is refused", () => {
  const message = { kind: "push", call: "status", id: "1" };
  assert.deepEqual(readMessage(JSON.stringify({ ...message, key: "k" }), "k"), message);
  assert.equal(readMessage(JSON.stringify(message), "k"), null, "a frame does not have the key");
  assert.equal(readMessage(JSON.stringify({ ...message, key: "k", call: "forget" }), "k"), null);
  assert.doesNotMatch(
    bridgeScript("k", "mini", null),
    /aoeAppPush/,
    "a build without notifications does not offer them",
  );
});

test("a notification carries the name the server has in the list", async () => {
  const names = new Map<string, string>();
  await answerPush(
    phone(async () => "ExponentPushToken[example]", names),
    HOME,
    "subscribe",
  );
  assert.equal(names.get(HOME.origin), "mini");
});

test("removing a server asks whether it really lets go of the phone", async () => {
  const cases: [(path: string) => Promise<Response>, boolean][] = [
    [
      async (path) =>
        path.includes("status")
          ? Response.json({ subscription: { registered: false } })
          : new Response(null, { status: 204 }),
      true,
    ],
    [
      async (path) =>
        path.includes("status")
          ? Response.json({ subscription: { registered: false } })
          : new Response("", { status: 403 }),
      true,
    ],
    [
      async (path) =>
        path.includes("status")
          ? Response.json({ subscription: { registered: true } })
          : new Response("", { status: 403 }),
      false,
    ],
    [() => Promise.reject(new TypeError("Load failed")), false],
  ];
  for (const [answer, gone] of cases) {
    const asked: string[] = [];
    const said: unknown[] = [];
    const window = {
      fetch: (path: string) => (asked.push(path), answer(path)),
      aoeAppSignedOff: (ok: boolean) => said.push(ok),
    };
    vm.runInNewContext(signOffScript("expo:ExponentPushToken[example]"), { window });
    await new Promise((resolve) => setTimeout(resolve));
    assert.deepEqual([asked[0], said], ["/api/push/unsubscribe", [gone]]);
  }
  assert.deepEqual(readMessage('{"key":"k","kind":"signed-off","gone":true}', "k"), { kind: "signed-off", gone: true });
});

test("only an older aoe gets the phone's address in the address of the request", async () => {
  const endpoint = "expo:ExponentPushToken[example]";
  for (const older of [false, true]) {
    const asked: string[] = [];
    const said: unknown[] = [];
    const window = {
      fetch: async (path: string, init?: { headers?: Record<string, string> }) => {
        asked.push(path);
        const named = older ? path.includes("?endpoint=") : init?.headers?.["X-Aoe-Push-Endpoint"] === endpoint;
        return Response.json(named ? { subscription: { registered: false } } : {});
      },
      aoeAppSignedOff: (gone: boolean) => said.push(gone),
    };
    vm.runInNewContext(signOffScript(endpoint), { window, encodeURIComponent });
    await new Promise((resolve) => setTimeout(resolve));
    assert.deepEqual(said, [true]);
    assert.equal(asked.filter((path) => path.includes("ExponentPushToken")).length, older ? 1 : 0);
  }
});

test("only the page in front counts as looked at", () => {
  const events: string[] = [];
  const document = { ...DOCUMENT };
  const window: Record<string, any> = { fetch: async () => new Response(), addEventListener: () => {} };
  window.ReactNativeWebView = { postMessage: () => {} };
  window.dispatchEvent = (event: Event) => events.push(event.type);
  class MutationObserver {
    observe() {}
  }
  const context = vm.createContext({ window, document, MutationObserver, URL, Event, location: new URL(HOME.origin) });
  vm.runInContext(bridgeScript("k", "mini", null), context);
  assert.equal(document.hasFocus(), false, "a page that loads behind");
  for (const front of [true, true, false]) vm.runInContext(frontScript(front), context);
  assert.deepEqual([events, document.hasFocus()], [["focus", "blur"], false]);
});

test("the dashboard's card shows only where notifications can be turned on, and stays away once dismissed", () => {
  const stored = new Map<string, string>();
  const localStorage = {
    getItem: (key: string) => stored.get(key) ?? null,
    setItem: (key: string, value: string) => stored.set(key, value),
    removeItem: (key: string) => stored.delete(key),
  };
  const load = (looks: boolean) => {
    const window: Record<string, any> = { fetch: async () => new Response(), addEventListener: () => {} };
    window.ReactNativeWebView = { postMessage: () => {} };
    class MutationObserver {
      observe() {}
    }
    const context = { window, document: DOCUMENT, MutationObserver, localStorage, URL, location: new URL(HOME.origin) };
    vm.runInNewContext(hideInstallCardScript + bridgeScript("k", "mini", null, true), context);
    if (looks) assert.equal(typeof window.aoeAppPush.status, "function");
    return stored.get("aoe-install-banner-dismissed");
  };
  assert.equal(load(false), "1", "an older dashboard has only the steps for Safari");
  assert.equal(load(true), undefined);
  stored.set("aoe-install-banner-dismissed", "1");
  assert.equal(load(true), "1", "dismissed by the person");
});

test("a notification choice sends its signed token, with typed text for a reply, and reports refusal", async () => {
  const asks: [string, { body: string }][] = [];
  let status = 204;
  const ask = async (url: string, init: { body: string }) => (asks.push([url, init]), { ok: status < 300, status });
  const action = { origin: HOME.origin, token: "signed" };
  assert.equal(await resolveAction(action, undefined, ask), true);
  assert.equal(asks[0]?.[0], `${HOME.origin}/api/push/action`);
  assert.deepEqual(JSON.parse(asks[0]![1].body), { token: "signed" });
  assert.equal(await resolveAction(action, "Approve it", ask), true);
  assert.deepEqual(JSON.parse(asks[1]![1].body), { token: "signed", text: "Approve it" });
  // A 200 is a sign-in proxy page, not the daemon's accepted answer.
  status = 200;
  assert.equal(await resolveAction(action, undefined, ask), false);
  status = 409;
  assert.equal(await resolveAction(action, undefined, ask), false);
  assert.equal(
    await resolveAction(action, undefined, async () => {
      throw new Error("offline");
    }),
    false,
  );
});

test("a tapped notification opens the computer its keys belong to, at the address inside", () => {
  const url = "https://moved.example.com/session/s-1?a=1#b";
  const link = `${HOME.origin}/session/s-1?a=1#b`;
  assert.deepEqual(tapTarget({ origin: HOME.origin, url }, [HOME]), { origin: HOME.origin, link });
  assert.deepEqual(tapTarget({ origin: HOME.origin }, [HOME]), { origin: HOME.origin }, "without an address");
  assert.equal(tapTarget({ origin: "https://removed.example.com", url }, [HOME]), null);

  assert.deepEqual(goes(HOME.origin, link), [link]);
  assert.deepEqual(goes(link, link), [], "a page that is already there stays as it is");
});

/** Where a loaded page at `href` goes for a tap, as a browser reads it. */
function goes(href: string, link: string) {
  const went: string[] = [];
  const assign = (to: string) => went.push(new URL(to, href).href);
  vm.runInNewContext(openScript(link), { location: Object.assign(new URL(href), { assign }) });
  return went;
}

test("a tap never leaves the computer, whatever the address looks like", () => {
  for (const url of [
    "https://a.example//evil.example/x",
    "https://a.example/\\evil.example/x",
    "a:.evil.example/x",
    "a:@evil.example/x",
  ]) {
    const { link } = tapTarget({ origin: HOME.origin, url }, [HOME])!;
    for (const to of link ? goes(HOME.origin, link) : []) {
      assert.equal(linkTarget(to, HOME.origin, true, [HOME], true), "page", url);
    }
  }
});

test("a tap with a broken address opens the computer alone", () => {
  for (const url of ["/session/s-1", "", "https://"]) {
    assert.deepEqual(tapTarget({ origin: HOME.origin, url }, [HOME]), { origin: HOME.origin }, url);
  }
});

test("a later notification of the same session can be tapped too, and one tap counts once", () => {
  const isNew = onlyNewTaps();
  const tap = (date: number) => isNew({ date, request: { identifier: "session 1" } });
  assert.deepEqual([tap(1), tap(1), tap(2)], [true, false, true]);
});

test("no keys are made when the server is removed or turned off while Expo is asked", async () => {
  for (const off of [forgetPush, (side: PushPhone) => answerPush(side, HOME, "unsubscribe")]) {
    let answer = (_: string) => {};
    const side = phone(() => new Promise((resolve) => (answer = resolve)));
    const on = answerPush(side, HOME, "subscribe");
    await off(side, HOME.origin);
    answer("ExponentPushToken[example]");
    await assert.rejects(on, { message: /turned off/ });
    assert.equal(await side.load(HOME.origin), null);
  }
});

test("an app that iOS starts for a message without a text loads nothing until someone opens it", () => {
  let opened = false;
  const states = ["background", "background", "inactive", "background"];
  assert.deepEqual(
    states.map((state) => (opened = wasOpened(opened, state))),
    [false, false, true, true],
  );
  for (const state of ["active", "unknown", undefined]) assert.equal(wasOpened(false, state), true, state);
});

test("a page's number counts only with notifications on", async () => {
  const counts = new Map<string, number>();
  const side: PushPhone = {
    ...phone(async () => "token"),
    setCount: async (origin, badge) => void counts.set(origin, badge),
    clearCount: async (origin) => void counts.delete(origin),
  };
  await pageCount(side, HOME.origin, 3, 1);
  assert.equal(counts.size, 0, "notifications off");
  assert.equal((await page(side).subscribe()).silent, true);
  await pageCount(side, HOME.origin, 3, 1);
  assert.equal(counts.get(HOME.origin), 3);
  const off = {
    ...side,
    setCount: async (origin: string, badge: number) => {
      counts.set(origin, badge);
      await side.forget(origin);
    },
  };
  await pageCount(off, HOME.origin, 4, 2);
  assert.equal(counts.size, 0, "turned off meanwhile");

  const read = (badge: unknown, badgeAt: unknown = 1) =>
    readMessage(JSON.stringify({ key: "k", kind: "count", badge, badgeAt }), "k");
  assert.deepEqual(read(0), { kind: "count", badge: 0, badgeAt: 1 });
  for (const strange of [-1, 10_000, 2.5, "7", true, null]) assert.equal(read(strange), null);
  assert.equal(read(1, "1"), null);
});
