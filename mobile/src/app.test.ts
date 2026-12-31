import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import vm from "node:vm";
import {
  bridgeScript,
  goScript,
  hideInstallCardScript,
  readMessage,
  renameScript,
  saveScript,
  signInScript,
  unsavedScript,
  writingScript,
} from "./bridge.ts";
import { keyboardState, type KeyboardState } from "./keyboard.ts";
import { leadsTo, linkTarget, windowTarget } from "./links.ts";
import { openingView } from "./opening.ts";
import { parseServer, readStoredServers, serverList, type Server } from "./servers.ts";
import { listLink, MOST, readList } from "./listLink.ts";
import { readScan, readTyped } from "./scan.ts";
import { countWaiting } from "./sessions.ts";
import { PAGE_COLORS, readStoredLooks, type Look } from "./theme.ts";
import { loadAgain, Questions } from "./unsaved.ts";
import { wayBack } from "./wayBack.ts";

const HOME = { origin: "https://mini.example.ts.net", name: "mini" };
const LIGHT = {
  light: true,
  colors: Object.fromEntries(
    Object.keys(PAGE_COLORS).map((name) => [
      name,
      /surface|raised|sheet|field|line|onBrand/.test(name) ? "#faf9f5" : "#1f1e1b",
    ]),
  ),
} as Look;

test("a printed link adds a server, and its token is not part of what is stored", () => {
  const parsed = parseServer(" https://mini.example.ts.net/?token=abc ", "", []);
  assert.ok(parsed.ok);
  assert.deepEqual(parsed.server, HOME);
  assert.equal(parsed.firstUrl, "https://mini.example.ts.net/?token=abc");
  assert.deepEqual(readStoredServers(JSON.stringify([parsed.server])), [HOME]);
});

test("plain http, a known server and a second port on the same host are refused", () => {
  for (const address of ["http://10.0.0.4:8080", "mini.example.ts.net", "https://mini.example.ts.net:8443"]) {
    assert.equal(parseServer(address, "", [HOME]).ok, false, address);
  }
});

test("a server whose short name is taken gets its whole address as its name", () => {
  const parsed = parseServer("https://Mini.other.example", "", [HOME]);
  assert.ok(parsed.ok);
  assert.equal(parsed.server.name, "mini.other.example");
});

test("a stored server without a valid address is left out, and an address of numbers is its own name", () => {
  assert.deepEqual(readStoredServers(JSON.stringify([{ origin: "mini", name: "mini" }, HOME])), [HOME]);
  for (const address of ["https://100.64.0.7", "https://[fd7a::7]:8443"]) {
    const parsed = parseServer(address, "", []);
    assert.equal(parsed.ok && parsed.server.name, new URL(address).host);
  }
});

test("the list changes only after it was read, and always the newest one", () => {
  const stored: string[] = [];
  let shown: Server[] | null = null;
  const list = serverList(
    (servers) => (shown = servers),
    (json) => stored.push(json),
  );
  const add = { origin: "https://work.example.ts.net", name: "work" };
  list.change((all) => [...all, add]);
  assert.deepEqual([stored, shown], [[], null], "nothing is written over a list that could not be read");
  const incompatible = JSON.stringify([{ address: HOME.origin }]);
  for (const damaged of ['[{"origin":"https://mi', "", "null", "{}", incompatible]) {
    assert.equal(list.read(damaged), false, damaged);
    list.change((all) => [...all, add]);
    assert.deepEqual([stored, shown], [[], null], `nothing is written over ${damaged}`);
  }
  assert.equal(list.read(null), true, "no list yet");
  assert.deepEqual([stored, shown], [[], []]);
  assert.equal(list.read(JSON.stringify([HOME, add])), true);
  const remove = () => list.change((all) => all.filter((s) => s.origin !== HOME.origin));
  list.change((all) => all.map((s) => (s === all[1] ? { ...s, name: "office" } : s)));
  remove();
  assert.deepEqual(shown, [{ ...add, name: "office" }], "a new name from before the yes stays");
  assert.deepEqual(readStoredServers(stored.at(-1)!), shown);
});

test("only the links aoe makes are read from a QR code", () => {
  const read = readScan("https://work.example.ts.net/login#code=BCDF-GHJK", [HOME]);
  assert.ok(read.ok && read.oneTime && !read.known);
  assert.deepEqual(read.server, { origin: "https://work.example.ts.net", name: "work" });
  const again = readScan(`${HOME.origin}/?token=abc`, [HOME]);
  assert.ok(again.ok && again.known && !again.oneTime);
  for (const text of [
    "WIFI:S:home;T:WPA;P:example;;",
    "https://example.com/menu",
    "https://example.com/",
    "http://192.0.2.7:8080/?token=abc",
    "https://mini.example.ts.net@evil.example/login#code=BCDF-GHJK",
    "https://mini.example.ts.net:8443/?token=abc",
  ]) {
    assert.equal(readScan(text, [HOME]).ok, false, text);
  }
  const local = "http://localhost:8080/?token=abc";
  assert.deepEqual([readScan(local, []).ok, readScan(local, [], true).ok], [false, true], "only where aoe can run");
});

test("an address with a code signs in like a scan, also a pasted link, and an address alone does not", () => {
  const signsIn = "https://work.example.ts.net/login#code=";
  for (const [address, code] of [
    ["work.example.ts.net", " bcdf-ghjk "],
    ["https://work.example.ts.net/", "BCDF GHJK"],
    ["work.example.ts.net/login#code=BCDF-GHJK", ""],
  ] as const) {
    const read = readTyped(address, code, [HOME]);
    assert.ok(read?.ok && read.oneTime && !read.known, address);
    assert.equal(read.firstUrl.replace(/-/g, "").toUpperCase(), `${signsIn}BCDFGHJK`.replace(/-/g, "").toUpperCase());
  }
  const again = readTyped(HOME.origin, "BCDF-GHJK", [HOME]);
  assert.ok(again?.ok && again.known, "a server of the list can be signed in again");
  assert.equal(readTyped("work.example.ts.net", "", [HOME]), null);
  for (const [address, code] of [
    ["work.example.ts.net", "BCDF"],
    ["", "BCDF-GHJK"],
  ] as const) {
    assert.equal(readTyped(address, code, [HOME])?.ok, false, `${address} ${code}`);
  }
});

test("an address that looks like another server's is refused, with a code and without", () => {
  const other = "https://other.example";
  for (const address of [
    "https://work.example.ts.net@other.example",
    "work.example.ts.net:443@other.example",
    "https://work.example.ts.net:x@other.example/login#code=BCDF-GHJK",
    "https://work.example.ts.net\t.other.example",
    "https://work.example.ts.net\u200b.other.example",
    "https://work\u00ad.example.ts.net",
    "https://other.example/\u202eten.st.elpmaxe.krow//:sptth",
  ]) {
    assert.equal(readTyped(address, "BCDF-GHJK", [HOME])?.ok, false, address);
    assert.equal(readTyped(address, "", [HOME])?.ok ?? parseServer(address, "", [HOME]).ok, false, address);
  }
  // Only the code goes on without another question.
  for (const more of [
    "/https://work.example.ts.net",
    "/@work.example.ts.net",
    "\\@work.example.ts.net",
    "?work",
    "#work",
  ]) {
    assert.equal(readTyped(other + more, "BCDF-GHJK", [HOME])?.ok, false, more);
  }
  assert.ok(readTyped(`${other}/login`, "BCDF-GHJK", [HOME])?.ok);
  const refused = parseServer("https://work.example.ts.net@other.example", "", []);
  assert.match(refused.ok ? "" : refused.error, /leads to other\.example/);
});

test("a list is sent only as another device can read it", () => {
  const many = (n: number) => Array.from({ length: n }, (_, i) => ({ origin: `https://s${i}.example`, name: `s${i}` }));
  const here = ["http://localhost:8080", "https://localhost", "https://dev.localhost", "https://127.0.0.1:8443", "https://[::1]"].map(
    (origin) => ({ origin, name: "here" }),
  );
  const full = listLink([...many(MOST), ...here]);
  const read = full.ok ? readList(full.link, []) : null;
  assert.equal(read?.ok && read.add.length, MOST);
  for (const servers of [[], here, many(MOST + 1)]) {
    assert.equal(listLink(servers).ok, false, `${servers.length}`);
  }
});

test("a sent list holds no sign-in, adds nothing twice, and says what it can't add", () => {
  const work = { origin: "https://work.example.ts.net", name: "work & play" };
  const local = { origin: "http://localhost:8080", name: "here" };
  const link = (servers: Server[]) => {
    const sent = listLink(servers);
    return sent.ok ? sent.link : assert.fail(sent.error);
  };
  assert.deepEqual(readList(` ${link([HOME, work, local, work, HOME])}\n`, [HOME]), {
    ok: true,
    add: [work],
    known: [HOME],
    refused: [],
  });
  const other = readList(link([{ origin: `${HOME.origin}:8443`, name: "second" }]), [HOME]);
  assert.ok(other?.ok && other.add.length === 0 && other.refused.length === 1);
  const forged = (...entries: unknown[]) => `aoe://servers#${encodeURIComponent(JSON.stringify(entries))}`;
  for (const text of [
    "aoe://servers#%",
    forged(),
    forged(["https://work.example.ts.net/?token=abc", "work"]),
    forged(["https://work.example.ts.net@evil.example", "work"]),
    forged(["http://192.0.2.7", "work"]),
  ]) {
    assert.equal(readList(text, [HOME])?.ok, false, text);
  }
  assert.equal(readList("https://work.example.ts.net", [HOME]), null);

  const names = (...given: string[]) => {
    const saved = [HOME, { origin: "https://other.example", name: "s3.example" }];
    const read = readList(forged(...given.map((name, i) => [`https://s${i}.example`, name])), saved);
    return read?.ok ? read.add.map((s) => s.name) : null;
  };
  assert.deepEqual(names("st\u200bu\u202edio\u0007", " Studio ", "\u200b\u200b"), [
    "studio",
    "s1.example",
    "s2.example",
  ]);
  assert.deepEqual(names(" MINI", "mini.example.ts.net", "S0.example"), ["s0.example", "s1.example", "s2.example"]);
  assert.equal(names("a", "b", "c", "mini")?.[3], "s3.example (2)", "the address is somebody's name too");
});

test("another site never opens in the page that holds the sign-in, and a server of the list opens in the app", () => {
  const work = { origin: "https://work.example.ts.net", name: "work" };
  const cases = [
    ["https://work.example.ts.net", true, "switch"],
    ["https://work.example.ts.net/session/1", true, "browser"],
    ["https://mini.example.ts.net/session/1", true, "page"],
    ["https://mini.example.ts.net.evil.example/", true, "browser"],
    ["https://github.com/a/b", true, "browser"],
    ["https://github.com/a/b", false, "page"],
    ["tel:123", true, "nowhere"],
    ["about:blank", true, "nowhere"],
    ["about:blank", false, "page"],
    [`blob:${HOME.origin}/1`, true, "nowhere"],
  ] as const;
  for (const [url, top, want] of cases) assert.equal(linkTarget(url, HOME.origin, top, [HOME, work], true), want, url);
  for (const [url, top, want] of cases)
    assert.equal(linkTarget(url, HOME.origin, top, [HOME, work], false), want === "page" ? want : "nowhere", url);
});

test("a new window saves the page's own file, and an empty one leaves the dashboard where it is", () => {
  const cases = [
    ["about:blank", "wait"],
    [`blob:${HOME.origin}/1-2`, "save"],
    ["blob:https://mini.example.ts.net.evil.example/1-2", "nowhere"],
    [`${HOME.origin}/session/1`, "page"],
    ["https://github.com/a/b", "browser"],
  ] as const;
  for (const [url, want] of cases) assert.equal(windowTarget(url, HOME.origin, [HOME], true), want, url);
  for (const [url] of cases.slice(1)) assert.equal(windowTarget(url, HOME.origin, [HOME], false), "nowhere", url);
  const opener = dashboard("lib/openInNewTab.ts");
  assert.ok(opener.includes('window.open("about:blank"') && opener.includes("window.open(objectUrl"));
});

test("files that the page opens in new tabs keep their own names, also when a later one comes first", async () => {
  let cut = false;
  const { context, fetch } = page(async () => {
    if (!cut) return new Response("made up");
    cut = false;
    throw new TypeError("Load failed");
  });
  const open = async (asked: string) => {
    context.window.open("about:blank", "_blank");
    const answer = await fetch(asked);
    await fetch("/api/sessions");
    return answer;
  };
  const first = await open("/api/sessions/1/artifacts/my%20notes.txt");
  const second = await open("/api/sessions/1/file/raw?path=docs%2Fplan.pdf");
  assert.ok((await open("/api/sessions/1/artifacts/%E0")).ok, "a broken name does not stop the request");
  const save = (address: string) => {
    const link = { href: "", download: "", clicked: false, click: () => (link.clicked = true) };
    context.document.createElement = () => link;
    vm.runInContext(saveScript(address), context);
    assert.deepEqual([link.clicked, link.href], [true, address]);
    return link.download;
  };
  const later = context.URL.createObjectURL(await second.blob());
  const earlier = context.URL.createObjectURL(await first.blob());
  assert.deepEqual([save(later), save(earlier)], ["plan.pdf", "my notes.txt"]);
  assert.equal(save('blob:"'), "", "a file without a name");
  cut = true;
  await assert.rejects(open("/api/sessions/1/artifacts/late.txt"));
  await fetch("/api/sessions");
  const again = await fetch("/api/sessions/1/artifacts/late.txt");
  assert.equal(save(context.URL.createObjectURL(await again.blob())), "late.txt", "the second try after a cut");
});

test("the list counts the sessions that need you, quiet ones left out", () => {
  const sessions = [
    { status: "Idle" },
    { status: "Waiting" },
    { status: "Error" },
    { status: "Idle", urgent: true },
    { status: "Waiting", archived_at: "2026-12-27T10:00:00Z" },
    { status: "Waiting", hidden: true },
  ];
  assert.equal(countWaiting({ sessions }), 3);
  assert.equal(countWaiting({ error: "no" }), null);
});

/** Runs the script as the page would, with `answer` as the network. */
function page(answer: (path: string) => Promise<Response>, html = dashboard("../index.html")) {
  const sent: string[] = [];
  const renamed: string[] = [];
  const heard: Record<string, (event?: object) => void> = {};
  const bodies = new WeakMap<Response, Promise<unknown>>();
  const watched = async (path: string, init?: RequestInit) => {
    const res = await new Promise<Response>((resolve, reject) => {
      init?.signal?.addEventListener("abort", () => reject(init.signal!.reason));
      answer(path).then(resolve, reject);
    });
    const clone = res.clone.bind(res);
    res.clone = () => {
      const copy = clone();
      const json = copy.json.bind(copy);
      copy.json = () => {
        const body = json();
        bodies.set(res, body);
        return body;
      };
      return copy;
    };
    return res;
  };
  /** Waits until the bridge is done with an answer: it has waited for the same answer and body for longer. */
  const read = async (path: string, init?: RequestInit) => {
    const res: Response = await window.fetch(path, init);
    await bodies.get(res)?.catch(() => {});
    return res;
  };
  const kinds = () => sent.map((text) => readMessage(text, "k")?.kind).join(" ");
  const window: Record<string, any> = {
    fetch: watched,
    addEventListener: (name: string, listener: () => void) => (heard[name] = listener),
    open: () => null,
    dispatchEvent: (event: Event) => renamed.push(`${event.type} ${window.aoeApp.serverName}`),
    ReactNativeWebView: { postMessage: (text: string) => sent.push(text) },
  };
  class MutationObserver {
    constructor(changed: () => void) {
      changed();
    }
    observe() {}
  }
  const parsed: (() => void)[] = [];
  const document = {
    documentElement: { dataset: { themeAppearance: "light" } },
    createElement: () => ({}),
    head: { append: () => {} },
    addEventListener: (_: string, listener: () => void) => parsed.push(listener),
    querySelector: (selector: string) => (html.includes(selector.replace(/^script\[|\]$/g, "")) ? {} : null),
  };
  // A dashboard from before the newest names of colors.
  const getComputedStyle = () => ({
    getPropertyValue: (name: string) =>
      /brand-hover|waiting-text/.test(name) ? "" : /surface|on-brand/.test(name) ? " #faf9f5" : " #1f1e1b",
  });
  const context = vm.createContext({
    ...{ window, document, getComputedStyle, MutationObserver, Event, CustomEvent, URL },
    location: new URL(HOME.origin),
  });
  vm.runInContext(bridgeScript("k", HOME.name, null), context);
  parsed.forEach((listener) => listener());
  const first = sent.splice(0).map((text) => readMessage(text, "k"));
  return {
    sent,
    first,
    renamed,
    heard,
    read,
    kinds,
    app: window.aoeApp,
    fetch: window.fetch as typeof fetch,
    context,
  };
}

test("the bridge reports the dashboard's own reads and leaves the answer readable", async () => {
  const { sent, read } = page(async (path) =>
    Response.json({ sessions: path.endsWith("=trashed") ? [] : [{ status: "Waiting" }] }),
  );
  await read("/api/sessions", { method: "POST" });
  assert.equal(sent.length, 0);
  await (await read("/api/sessions?state=untrashed")).json();
  await read("/api/sessions?state=untrashed");
  await read("/api/sessions?state=trashed");
  await read("/api/sessions?state=untrashed");
  assert.equal(sent.length, 1, "an unchanged list is sent once");
  assert.equal(readMessage(sent[0]!, "k")?.kind, "sessions");
  assert.equal(readMessage(sent[0]!, "other"), null, "a frame without the key is ignored");
});

test("signing out brings the app's own row back once, also when the server cannot be reached", async () => {
  const answers = [
    async () => Promise.reject(new TypeError("Load failed")),
    async () => new Response("", { status: 502 }),
    async () => new Response(null, { status: 204 }),
    async () => new Response("", { status: 401 }),
  ];
  for (const answer of answers) {
    const { sent, read } = page(answer);
    const want = await answer().then((res) => res.status, String);
    const got = await read("/api/logout", { method: "POST" }).then((res) => res.status, String);
    assert.equal(got, want, "the dashboard gets the answer itself");
    assert.deepEqual(
      sent.map((text) => readMessage(text, "k")),
      [{ kind: "sign-in" }],
      String(want),
    );
  }
});

/** A page whose answers come when the test gives them. */
function slowPage() {
  const waiting: ((res: Response) => void)[] = [];
  const { first, app, heard, kinds, read } = page(() => new Promise((resolve) => waiting.push(resolve)));
  /** Asks now, and returns how to answer. That waits until the bridge is done with the answer. */
  const ask = (path: string, signal?: AbortSignal) => {
    const done = read(path, { signal });
    const give = waiting.at(-1)!;
    return (res: Response) => {
      give(res);
      return done;
    };
  };
  const list = (body: BodyInit = '{"sessions":[]}') => new Response(body);
  const login = (authenticated: boolean, required = true) => Response.json({ required, authenticated });
  return { first, app, heard, ask, list, login, kinds };
}

test("a ready page that loads again is ready no more, and signed out when it says so", async () => {
  const ready = slowPage();
  await ready.ask("/api/sessions")(ready.list());
  assert.equal(ready.kinds(), "sessions");
  assert.ok(dashboard("App.tsx").includes("if (loginRequired && !loginAuthenticated) {"));
  for (const [authenticated, required, want] of [
    [false, true, "sign-in"],
    [true, true, ""],
    [true, false, ""],
  ] as const) {
    const { first, ask, login, kinds } = slowPage();
    assert.deepEqual(first[0], { kind: "connecting" }, "the first word of the new document");
    await ask("/api/login/status?origin=x")(login(authenticated, required));
    assert.equal(kinds(), want);
  }
});

test("what the sign-in page asked for itself does not undo the sign-in", async () => {
  const { ask, list, login, kinds } = slowPage();
  await ask("/api/login/status")(login(false));
  const slow = ask("/api/login/status");
  const slower = ask("/api/login/status");
  const signedIn = ask("/api/sessions");
  await slow(login(false));
  await signedIn(list());
  assert.equal(kinds(), "sign-in sessions");
  await slower(login(false));
  assert.equal(kinds(), "sign-in sessions");
});

test("a wrong passphrase is no sign-out, only the dashboard's own word is", async () => {
  for (const name of ["aoe:login-required", "aoe:token-expired"]) {
    const { heard, ask, list, kinds } = slowPage();
    const first = ask("/api/sessions");
    await ask("/api/login/elevate")(Response.json({ error: "unauthorized" }, { status: 401 }));
    assert.equal(kinds(), "");
    await first(list());
    assert.equal(kinds(), "sessions", "the list that was on its way still counts");
    const old = ask("/api/sessions");
    assert.ok(dashboard("lib/fetchInterceptor.ts").includes(`_EVENT = "${name}"`));
    heard[name]!();
    await old(list());
    assert.equal(kinds(), "sessions sign-in", name);
    await ask("/api/sessions")(list());
    assert.equal(kinds(), "sessions sign-in sessions", "signed in again");
  }
});

test("a list from before signing out changes nothing any more", async () => {
  const { ask, list, kinds } = slowPage();
  const slow = ask("/api/sessions");
  const body = new TransformStream();
  const stillRead = ask("/api/sessions")(list(body.readable));
  await ask("/api/logout")(new Response());
  assert.equal(kinds(), "sign-in");
  await slow(list());
  const writer = body.writable.getWriter();
  void writer.write(new TextEncoder().encode('{"sessions":[]}'));
  void writer.close();
  await stillRead;
  assert.equal(kinds(), "sign-in", "neither an old list nor one that was still being read");
});

const TWO = '{"sessions":[{"status":"Waiting"},{"status":"Error"}]}';

test("what the dashboard says it shows counts, and nothing the bridge could guess", async () => {
  const { app, heard, ask, list, login, kinds } = slowPage();
  app.pageIs("connected");
  assert.equal(kinds(), "", "connecting until there is a list");
  await ask("/api/sessions")(list());
  // A reconnect gives up the read of before, however long that took, and reads again.
  const old = new AbortController();
  const given = ask("/api/sessions", old.signal);
  const hanging = new AbortController();
  const poll = ask("/api/sessions", hanging.signal);
  old.abort();
  await assert.rejects(given(new Response()));
  assert.equal(kinds(), "sessions");
  // Another reader's newer list does not hide that the poll before it ran out.
  await ask("/api/sessions")(list());
  hanging.abort();
  app.pageIs("unreachable");
  await assert.rejects(poll(new Response()));
  assert.equal(kinds(), "sessions unreachable");
  await ask("/api/sessions")(list(TWO));
  assert.equal(kinds(), "sessions unreachable", "nor does one that comes while the page still says so");
  app.pageIs("connected");
  assert.equal(kinds(), "sessions unreachable sessions");
  // Failures, sign-in checks and events alone change nothing.
  await ask("/api/sessions")(new Response("", { status: 502 }));
  await ask("/api/login/status")(login(false));
  await ask("/api/logout")(new Response());
  heard["aoe:login-required"]!();
  assert.equal(kinds(), "sessions unreachable sessions");
});

test("after the dashboard's word for a sign-out, lists from before it are old", async () => {
  const { app, ask, list, kinds } = slowPage();
  app.pageIs("connected");
  const before = ask("/api/sessions");
  app.pageIs("signed-out");
  await before(list());
  const first = ask("/api/sessions");
  app.pageIs("connected");
  assert.equal(kinds(), "sign-in", "until the first list of the new sign-in");
  await first(list());
  assert.equal(kinds(), "sign-in sessions");
});

test("an older dashboard says nothing: a read it gave up does not count, whatever its age", async () => {
  const { ask, list, kinds } = slowPage();
  await ask("/api/sessions")(list());
  const poll = new AbortController();
  const given = ask("/api/sessions", poll.signal);
  poll.abort();
  await assert.rejects(given(new Response()));
  assert.equal(kinds(), "sessions");
});

test("in an older dashboard an answer that is no list means unreachable, unless aoe itself refuses", async () => {
  const list = "/api/sessions?state=untrashed";
  for (const [status, body, want] of [
    [502, "", "unreachable "],
    [403, "<html>", "unreachable "],
    [401, "{}", "unreachable "],
    [200, "<html>", "unreachable "],
    [200, "{}", "unreachable "],
    [401, '{"error":"login_required"}', ""],
    [401, '{"error":"unauthorized"}', ""],
    [429, '{"error":"rate_limited"}', ""],
  ] as const) {
    const { ask, login, kinds } = slowPage();
    await ask(list)(new Response(body, { status }));
    await ask("/api/sessions?state=all")(new Response("", { status: 502 }));
    // The next news comes last, so nothing more follows from the answers above.
    await ask("/api/login/status")(login(false));
    assert.equal(kinds(), `${want}sign-in`, `${status} ${body}`);
  }
});

test("the dashboard's own switcher and Settings open the app's, every time they are tapped", () => {
  const { sent, first, renamed, app, context } = page(async () => new Response());
  assert.deepEqual(first, [{ kind: "connecting" }, { kind: "look", look: LIGHT }]);
  app.hasSwitcher();
  app.openServers();
  app.openServers();
  app.hasSettings(true);
  app.openSettings();
  app.hasSettings(false);
  assert.deepEqual(
    sent.map((text) => readMessage(text, "k")),
    [
      { kind: "switcher" },
      { kind: "open-servers" },
      { kind: "open-servers" },
      { kind: "settings", has: true },
      { kind: "open-settings" },
      { kind: "settings", has: false },
    ],
  );
  const name = '"; alert(1); "';
  vm.runInContext(renameScript(name), context);
  assert.deepEqual(renamed, [`aoe-app-renamed ${name}`]);
});

test("the app's own row waits until a page's own button or its sign-in is known", () => {
  const row = { opening: false, row: true, cover: false };
  const cover = { opening: true, row: false, cover: true };
  const shown = (...[shell, state, had = true, late = false]: Partial<Parameters<typeof openingView>>) =>
    openingView(shell, state, had, late);
  for (const state of [undefined, "connecting", "ready"] as const) assert.deepEqual(shown("started", state), cover);
  assert.deepEqual(shown("switcher", "ready"), { opening: false, row: false, cover: false });
  assert.deepEqual(shown("started", "sign-in"), row);
  assert.deepEqual(shown("switcher", "sign-in"), row);
  assert.deepEqual(shown("other", "unreachable"), row);
  assert.deepEqual(shown("started", "ready", false), row, "an older dashboard has no button");
  // A slow one can be left for another server, and what its page has to say is not covered for long.
  assert.deepEqual(shown("loading", "connecting", true, true), { opening: true, row: true, cover: true });
  assert.deepEqual(shown("started", "connecting", true, true), { opening: true, row: true, cover: false });

  const proxy = page(async () => new Response(), "<title>Sign in</title>").first;
  assert.deepEqual(proxy.at(-1), { kind: "other" }, "a page that is no dashboard is not waited for");
});

/** Follows a web view through documents of a server. `null` is one that runs no script. */
function webView(said: string[] = []) {
  const web = wayBack((back, failed) => said.push(`${back ? "Back" : "no Back"}${failed ? ", failed" : ""}`));
  const hear = (words: ReturnType<typeof readMessage>[], canGoBack: boolean) =>
    words.forEach((word) => word && web.says(word.kind, canGoBack));
  /** Opens one, and returns what it does once it is back from WebKit's cache. */
  const opens = (html: string | null, { canGoBack = true, status = 200 } = {}) => {
    web.starts();
    if (status >= 500) web.fails();
    const { first, sent, heard } = page(async () => new Response(), html ?? "");
    if (html !== null) hear(first, canGoBack);
    if (status < 500) web.loaded(canGoBack);
    return () => {
      web.starts();
      sent.length = 0;
      heard.pageshow!({ persisted: true });
      hear(
        sent.map((text) => readMessage(text, "k")),
        canGoBack,
      );
      web.loaded(canGoBack);
    };
  };
  return { web, opens, now: () => said.at(-1), said };
}
const ANSWER = '{"version":"1.31.0"}';

test("a link that leaves the dashboard for another document of the server shows the way back", async () => {
  const { opens, now, said } = webView();
  opens(dashboard("../index.html"), { canGoBack: false });
  assert.equal(now(), "no Back");
  // Cancel leaves the page where it is, and the same link after a yes does not.
  const follow = () => void opens(ANSWER);
  said.length = 0;
  await loadAgain({ unsaved: async () => true }, () => {}, follow);
  assert.deepEqual(said, []);
  await loadAgain({ unsaved: async () => true }, (load) => load(), follow);
  assert.equal(now(), "Back", "the server's own answer, such as /api/about");
  opens(dashboard("../index.html"));
  assert.equal(now(), "no Back");
  opens(null);
  assert.equal(now(), "Back", "a PDF");
  opens("<title>Sign in</title>", { canGoBack: false });
  assert.equal(now(), "no Back", "a proxy's sign-in has nothing behind it");
});

test("Back stays while the dashboard is still behind a document, also one from the cache or one that fails", () => {
  const { web, opens, now } = webView();
  const dashboardAgain = opens(dashboard("../index.html"), { canGoBack: false });
  const answerAgain = opens(ANSWER);
  opens("<h1>another document</h1>");
  answerAgain();
  assert.equal(now(), "Back", "from the cache");
  // No network: no document comes, and nothing is said.
  web.starts();
  web.fails();
  assert.equal(now(), "Back");
  opens("<h1>Bad gateway</h1>", { status: 502 });
  assert.equal(now(), "Back, failed", "and the server stays unreachable");
  dashboardAgain();
  assert.equal(now(), "no Back");
});

test("a page made anew, for a scanned code, starts without Back, also when it does not load", () => {
  const { opens, now, said } = webView();
  opens(ANSWER);
  assert.equal(now(), "Back");
  const { web } = webView(said);
  web.begins();
  web.starts();
  web.fails();
  assert.equal(now(), "no Back");
});

test("a page that goes on after Back says again what it is", async () => {
  const { sent, app, heard, read } = page(async () => Response.json({ sessions: [{ status: "Waiting" }] }));
  app.hasSwitcher();
  app.hasSettings(true);
  app.pageIs("connected");
  await read("/api/sessions");
  sent.length = 0;
  heard.pageshow!({ persisted: false });
  assert.equal(sent.length, 0);
  heard.pageshow!({ persisted: true });
  assert.deepEqual(
    sent.map((text) => readMessage(text, "k")),
    [{ kind: "connecting" }, { kind: "switcher" }, { kind: "settings", has: true }, { kind: "sessions", waiting: 1 }],
  );
});

test("a sign-in link reaches the page's address without being part of the request", () => {
  let at = "/login";
  const history = { replaceState: (_: null, __: string, path: string) => (at = path) };
  vm.runInNewContext(signInScript(`${HOME.origin}/login#code=BCDF-GHJK`), { history });
  assert.equal(at, "/login#code=BCDF-GHJK");
});

test("the dashboard's card about notifications in Safari counts as dismissed", () => {
  const stored = new Map<string, string>();
  const localStorage = { getItem: () => null, setItem: (key: string, value: string) => stored.set(key, value) };
  vm.runInNewContext(hideInstallCardScript, { localStorage });
  const card = readFileSync(new URL("../../web/src/components/InstallBanner.tsx", import.meta.url), "utf8");
  const key = /INSTALL_BANNER_DISMISSED_KEY = "(.+)"/.exec(card)?.[1];
  assert.equal(stored.get(key!), "1");
});

test("a page whose address leads to another site is known by that site", () => {
  assert.equal(leadsTo("https://auth.example.com/login?next=/", HOME.origin), "auth.example.com");
  assert.equal(leadsTo(HOME.origin.replace("https:", "http:"), HOME.origin), new URL(HOME.origin).host);
  for (const url of [`${HOME.origin}/login`, "about:blank", "mailto:a@example.com", "not an address"]) {
    assert.equal(leadsTo(url, HOME.origin), null, url);
  }
});

test("only a keyboard that covers the page counts, not every one iOS reports as shown", () => {
  const sideways = { width: 874, height: 402 };
  assert.equal(keyboardState({ screenY: 178, height: 224 }, sideways), "cramped");
  assert.equal(keyboardState({ screenY: 402, height: 0 }, sideways), "closed");
  assert.equal(keyboardState({ screenY: 402, height: 224 }, sideways), "closed");
  assert.equal(keyboardState({ screenY: 333, height: 69 }, sideways), "closed", "the bar of a hardware keyboard");
  assert.equal(keyboardState({ screenY: 538, height: 336 }, { width: 402, height: 874 }), "open");
});

test("a page is asked whether something is not saved, and stores its drafts then", () => {
  const { sent, context } = page(async () => new Response());
  let dirty = false;
  context.window.dispatchEvent = (event: Event) => {
    assert.equal(event.type, "beforeunload");
    if (dirty) event.preventDefault();
  };
  for (dirty of [false, true]) {
    vm.runInContext(unsavedScript(7), context);
    assert.deepEqual(readMessage(sent.pop()!, "k"), { kind: "unsaved", id: 7, unsaved: dirty });
  }
});

test("a page goes to a notification itself, or says what loading it would lose", () => {
  const { sent, context } = page(async () => new Response());
  const link = `${HOME.origin}/session/s-1`;
  for (const [takes, dirty, answer] of [
    [true, true, { kind: "went", id: 7 }],
    [false, true, { kind: "unsaved", id: 7, unsaved: true }],
    [false, false, { kind: "unsaved", id: 7, unsaved: false }],
  ] as const) {
    context.window.dispatchEvent = (event: Event) => {
      const mine = event.type === "aoe-app-open";
      if (mine) assert.equal((event as CustomEvent).detail, link);
      if (mine ? takes : dirty) event.preventDefault();
      return !event.defaultPrevented;
    };
    vm.runInContext(goScript(link, 7), context);
    assert.deepEqual(
      sent.splice(0).map((said) => readMessage(said, "k")),
      [answer],
    );
  }
});

test("an answer that comes too late, or from a page that is gone, settles no later question", async () => {
  const page = new Questions<string>();
  assert.equal(await page.ask(1, "silence", () => {}), "silence");
  let second = 0;
  const later = page.ask(100, "silence", (id) => (second = id));
  page.answered(second - 1, "nothing unsaved");
  page.answered(second, "unsaved");
  assert.equal(await later, "unsaved");
  const last = page.ask(100, "silence", () => {});
  page.end("gone");
  assert.equal(await last, "gone");
});

test("a page with something unsaved loads again only after a yes", async () => {
  for (const [unsaved, yes, loads] of [
    [false, false, 1],
    [true, false, 0],
    [true, true, 1],
  ] as const) {
    let loaded = 0;
    let asked = 0;
    const ask = (load: () => void) => {
      asked++;
      if (yes) load();
    };
    await loadAgain({ unsaved: async () => unsaved }, ask, () => loaded++);
    assert.deepEqual([asked, loaded], [unsaved ? 1 : 0, loads]);
  }
});

test("a look is kept for the next start, and half a look is none", () => {
  const half = { ...LIGHT, colors: { ...LIGHT.colors, text: "" } };
  assert.deepEqual(readStoredLooks(JSON.stringify({ [HOME.origin]: LIGHT, "https://old.example.com": half })), {
    [HOME.origin]: LIGHT,
  });
  assert.deepEqual(readStoredLooks("not json"), {});
  for (const names of Object.values(PAGE_COLORS)) assert.ok(dashboard("index.css").includes(`${names.at(-1)}:`));
});

/** Runs the script in a page where `field` has the focus, and returns its style and what the page listens to. */
function writing(keyboard: KeyboardState, field: "message" | "queued" | "other") {
  const style = { textContent: "", remove: () => (style.textContent = "") };
  const on: Record<string, (event: object) => void> = {};
  let removes = false;
  const button = { closest: (): object => button, matches: () => removes };
  let attached = false;
  const form = { contains: (at: unknown) => at === "send" || at === button, querySelector: () => attached };
  let later = () => {};
  const box = {
    blurred: false,
    value: "a message",
    form,
    matches: (names: string) =>
      field === "message" || (field === "queued" && names.startsWith('[data-testid="structured-view-root"]')),
    blur: () => (box.blurred = true),
  };
  let under = "";
  const document = {
    activeElement: box,
    querySelector: () => box,
    createElement: () => style,
    head: { append: () => {} },
    addEventListener: (name: string, f: (event: object) => void) => (on[name] = f),
    elementFromPoint: () => under,
  };
  vm.runInNewContext(writingScript(keyboard), { document, window: {}, setTimeout: (f: () => void) => (later(), f()) });
  /** Whether a scroll that starts there closed the keyboard. */
  const scroll = (at: string) => {
    box.blurred = false;
    on.touchstart?.({ touches: [{ clientX: 9, clientY: 9 }] });
    on.touchmove?.({ touches: [{ clientX: 9, clientY: 60 }], target: { closest: () => at === "messages" } });
    return box.blurred;
  };
  /** Whether a button of the box closed the keyboard, one that `sends` or another. */
  const press = (sends: boolean) => {
    box.blurred = false;
    box.value = "a message";
    later = () => (box.value = sends ? "" : box.value);
    on.click?.({ target: button });
    return box.blurred;
  };
  /** The same with only an attachment, which Send and the attachment's own ✕ both take away. */
  const pressAttached = (what: "send" | "remove") => {
    box.blurred = false;
    box.value = "";
    attached = true;
    removes = what === "remove";
    later = () => (attached = false);
    on.click?.({ target: button });
    return box.blurred;
  };
  /** Whether a touch closed the keyboard, and whether the page may still act on it. */
  const touch = (at: string, moved = 0) => {
    under = at;
    box.blurred = false;
    let kept = true;
    on.touchstart?.({ touches: [{ clientX: 9, clientY: 9 }] });
    on.touchend?.({ changedTouches: [{ clientX: 9, clientY: 9 + moved }], preventDefault: () => (kept = false) });
    return [box.blurred, kept];
  };
  return { style, touch, scroll, press, pressAttached };
}

const dashboard = (file: string) => readFileSync(new URL(`../../web/src/${file}`, import.meta.url), "utf8");

test("what stands above the message box is hidden only while someone writes there on a cramped screen", () => {
  assert.match(writing("cramped", "message").style.textContent, /clip-path/);
  assert.match(writing("cramped", "queued").style.textContent, /^header [^\n]*$/, "its own field stays in sight");
  assert.equal(writing("cramped", "other").style.textContent, "");
  assert.equal(writing("closed", "message").style.textContent, "");
  assert.doesNotMatch(writing("open", "message").style.textContent, /clip-path|header/, "upright it only scrolls");
  for (const [file, name] of [
    ["App.tsx", "data-phone-banner"],
    ["components/TopBar.tsx", "<header\n"],
    ["components/CollapsibleChrome.tsx", " h-0 "],
    ["components/acp/StructuredView.tsx", 'data-testid="structured-view-root"'],
    ["components/acp/StructuredView.tsx", 'data-testid="acp-viewport"'],
    ["components/acp/StructuredView.tsx", "<CollapsibleRegion id={`conversation-composer-"],
    ["components/acp/ComposerControls.tsx", 'title="Remove attachment"'],
    ["components/acp/PlanStrip.tsx", 'data-testid="plan-strip"'],
    ["components/acp/NeedsYouBar.tsx", 'data-testid="needs-you-bar"'],
    ["components/acp/PromptStrips.tsx", 'aria-label="Retry rejected prompt"'],
    ["components/acp/SessionBanners.tsx", 'data-testid="interaction-error"'],
  ] as const)
    assert.ok(dashboard(file).includes(name), `${name} in ${file}`);
});

test("a tap outside the message box closes the keyboard and does nothing else", () => {
  const { touch } = writing("cramped", "message");
  assert.deepEqual(touch("a suggested prompt"), [true, false]);
  assert.deepEqual(touch("a suggested prompt", 40), [false, false], "a scroll is not a tap");
  assert.deepEqual(touch("send"), [false, true]);
  assert.deepEqual(writing("cramped", "queued").touch("save"), [false, true]);
});

test("scrolling the messages and sending close the keyboard, upright and sideways", () => {
  for (const keyboard of ["open", "cramped"] as const) {
    const { scroll, press, pressAttached } = writing(keyboard, "message");
    assert.equal(scroll("messages"), true);
    assert.equal(scroll("the lines above the box"), false);
    assert.equal(press(true), true);
    assert.equal(press(false), false, "attach, dictate and the model list keep it open");
    assert.equal(pressAttached("send"), true);
    assert.equal(pressAttached("remove"), false);
  }
  const { scroll } = writing("open", "other");
  assert.equal(scroll("messages"), false, "a search field keeps it open");
  assert.equal(writing("closed", "message").scroll("messages"), false, "a hardware keyboard keeps its cursor");
  assert.deepEqual(writing("open", "message").touch("a link"), [false, true], "upright iOS closes it by itself");
});
