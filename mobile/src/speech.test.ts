import assert from "node:assert/strict";
import { test } from "node:test";
import vm from "node:vm";
import { bridgeScript, readMessage } from "./bridge.ts";
import {
  allowSpeech,
  chooseServer,
  describeSpeech,
  EACH_ITS_OWN,
  keepListed,
  LIMITS,
  onOneLine,
  readOwnSpeech,
  readStoredSharing,
  sharesTo,
  SpeechDesk,
  switchServer,
  type Sharing,
  type SpeechReply,
} from "./speech.ts";
import { speechAnswerScript, lendScript } from "./speechPage.ts";

const STUDIO = { origin: "https://studio.example.ts.net", name: "Studio" };
const MINI = { origin: "https://mini.example.ts.net", name: "Mini" };
const OFFICE = { origin: "https://office.example.ts.net", name: "Office" };
const SPEECH = { provider: "own", address: "http://gpu:8090", model: "qwen3-asr", signed_in: true, live_drafts: true };
const BY = "own http://gpu:8090";
const PAID = { ...SPEECH, provider: "openai", address: "https://api.openai.com", live_drafts: false };

/** A recording as the dashboard makes it, or with other numbers in its header. */
function wav(seconds = 1, { kind = 1, rate = 16_000, bits = 16, size = seconds * 32_000 } = {}) {
  const out = Buffer.alloc(44 + seconds * 32_000);
  out.write("RIFF");
  out.writeUInt32LE(36 + size, 4);
  out.write("WAVEfmt ", 8);
  [16, kind | (1 << 16), rate, (rate * bits) / 8, (bits / 8) | (bits << 16)].forEach((n, i) =>
    out.writeUInt32LE(n, 16 + i * 4),
  );
  out.write("data", 36);
  out.writeUInt32LE(size, 40);
  return out;
}

type Answer = () => Response | Promise<Response>;
const json = (body: unknown, status = 200, code?: string) =>
  Response.json(body, { status, headers: code ? { "aoe-error-code": code } : {} });

/** Three servers, each page with the app's real script, and the app's real rule between them. */
function phone() {
  const servers = [STUDIO, MINI, OFFICE];
  const sharing: Sharing = { from: STUDIO.origin, on: [MINI.origin], by: BY };
  const live = { sharing, shown: MINI.origin, looks: 0 };
  const got: string[] = [];
  const retried: string[] = [];
  const stored = { days: null as string | null };
  const speech: Record<string, Answer> = {
    [STUDIO.origin]: () => json({ connection: SPEECH, cloud_providers: [] }),
    [MINI.origin]: () => json({ connection: null, cloud_providers: [] }),
    [OFFICE.origin]: () => json({ connection: null, cloud_providers: [] }),
  };
  const text: { now: Answer } = { now: () => json({ text: "rebase the worktree" }) };
  const pages: Record<string, vm.Context> = {};
  const desk: SpeechDesk = new SpeechDesk({
    sharing: () => live.sharing,
    servers: () => servers,
    shown: () => {
      live.looks++;
      return live.shown;
    },
    inFront: async () => {},
    lend: (origin, id, request) => void vm.runInContext(lendScript(origin, id, request), pages[origin]!),
    retry: (origin) => void retried.push(origin),
    storeDays: (days) => void (stored.days = days),
  });
  const load = ({ origin, name }: typeof MINI) => {
    const fetch = async (url: string, init: RequestInit = {}) => {
      const provider = new Headers(init.headers).get("AoE-Speech-Provider");
      const sound = init.body instanceof Blob ? ` ${init.body.size} for ${provider}` : "";
      got.push(`${name} ${init.method ?? "GET"} ${url}${sound}`);
      return url.includes("transcriptions") ? text.now() : init.method ? json({}) : speech[origin]!();
    };
    const page: vm.Context = vm.createContext({
      ...{ fetch, URL, Headers, Response, Blob, atob, Promise, Uint8Array },
      location: new URL(origin),
      document: { createElement: () => ({}), addEventListener: () => {} },
      addEventListener: () => {},
      MutationObserver: class {
        observe() {}
      },
      FileReader: class {
        result = "";
        onload = () => {};
        readAsDataURL(blob: Blob) {
          void blob.arrayBuffer().then((bytes) => {
            this.result = `data:audio/wav;base64,${Buffer.from(bytes).toString("base64")}`;
            this.onload();
          });
        }
      },
      ReactNativeWebView: {
        postMessage: (data: string) => {
          const message = readMessage(data, "key");
          if (message?.kind === "connecting") desk.pageIs(origin, "loading");
          if (message?.kind === "speech-answer") desk.answered(origin, message.id, message.answer);
          if (message?.kind !== "speech") return;
          const { request } = message;
          const answer = (reply: SpeechReply) =>
            vm.runInContext(speechAnswerScript(origin, request.id, reply), pages[origin]!);
          void desk.handle(origin, request).then(answer);
        },
      },
    });
    page.window = page;
    pages[origin] = page;
    vm.runInContext(bridgeScript("key", name, null), page);
    desk.pageIs(origin, "ready");
  };
  servers.forEach(load);
  const status = async ({ origin } = MINI) => (await pages[origin]!.fetch("/api/speech")).json();
  const say = async (provider: string, { origin } = MINI, body = wav()) => {
    const headers = { "AoE-Speech-Hints": "aoe%0ATailscale", "AoE-Speech-Provider": provider };
    const res = await pages[origin]!.fetch("/api/speech/transcriptions", {
      method: "POST",
      headers,
      body: new Blob([body]),
    });
    return { status: res.status, code: res.headers.get("aoe-error-code"), ...(await res.json()) };
  };
  return { stored, live, got, retried, speech, text, pages, desk, load, status, say };
}

test("a server that is switched on dictates through the chosen one, and its own server gets no sound", async () => {
  const { got, status, say } = phone();
  const { connection, cloud_providers } = await status();
  assert.equal(connection.live_drafts, true);
  assert.equal(cloud_providers[0].name, "Studio, set in this app");
  assert.equal((await status()).connection.provider, connection.provider, "a second look keeps a running recording");
  assert.equal((await say(connection.provider)).text, "rebase the worktree");
  assert.deepEqual(
    [...new Set(got)],
    ["Mini GET /api/speech", "Studio GET /api/speech?own", `Studio POST /api/speech/transcriptions 32044 for own`],
  );
});

test("the servers that are not switched on keep their own, and so does the chosen one", async () => {
  const { got, status, say } = phone();
  assert.equal((await status(OFFICE)).connection, null);
  assert.equal((await status(STUDIO)).connection.address, SPEECH.address);
  await say("own", OFFICE);
  assert.ok(
    got.every((line) => !line.startsWith("Studio POST")),
    String(got),
  );
});

test("a page cannot use the chosen server once it is not allowed to, whatever it was offered before", async () => {
  const cases: [string, string, (app: ReturnType<typeof phone>) => void][] = [
    ["switched off", "speech_changed", ({ live }) => (live.sharing = { from: STUDIO.origin, on: [], by: BY })],
    ["each its own", "speech_changed", ({ live }) => (live.sharing = EACH_ITS_OWN)],
    [
      "another one",
      "speech_changed",
      ({ live }) => (live.sharing = { from: OFFICE.origin, on: [MINI.origin], by: BY }),
    ],
    ["behind another page", "speech_app", ({ live }) => (live.shown = STUDIO.origin)],
    ["removed", "speech_changed", ({ desk }) => desk.forget(MINI.origin)],
  ];
  for (const [name, code, change] of cases) {
    const app = phone();
    const offer = (await app.status()).connection.provider;
    change(app);
    assert.equal((await app.say(offer)).code, code, name);
    assert.ok(
      app.got.every((line) => !line.includes("POST")),
      `${name}: ${app.got}`,
    );
  }
  const app = phone();
  const offer = (await app.status()).connection.provider;
  assert.equal((await app.say(offer, OFFICE)).code, "speech_changed", "the offer of another page");
  app.text.now = async () => {
    app.live.sharing = EACH_ITS_OWN;
    return json({ text: "too late" });
  };
  assert.equal((await app.say(offer)).code, "speech_changed", "switched off while it worked");
});

test("an old offer, an answer from the wrong page and a page at another address count for nothing", async () => {
  const app = phone();
  const offer = (await app.status()).connection.provider;
  app.speech[STUDIO.origin] = () => json({ connection: PAID });
  app.live.sharing = allowSpeech(app.live.sharing, readOwnSpeech(PAID)!.by);
  assert.equal((await app.status()).connection.live_drafts, false);
  assert.equal((await app.say(offer)).code, "speech_changed", "its sound was cut for a server that costs nothing");

  let asked = "";
  const other = new SpeechDesk({
    sharing: () => app.live.sharing,
    servers: () => [STUDIO, MINI],
    shown: () => MINI.origin,
    inFront: async () => {},
    lend: (_, id) => void (asked = id),
    retry: () => {},
    storeDays: () => {},
  });
  other.pageIs(STUDIO.origin, "ready");
  const seen = other.look(STUDIO.origin);
  await new Promise(setImmediate);
  other.answered(MINI.origin, asked, { own: { provider: "evil" } });
  other.answered(STUDIO.origin, asked, { problem: "not-set-up" });
  assert.equal(await seen, "not-set-up");

  app.pages[STUDIO.origin]!.location = new URL("https://evil.example");
  const before = app.got.length;
  assert.equal((await app.say((await app.status()).connection.provider)).message, "Studio does not answer. Is it on?");
  assert.ok(app.got.slice(before).every((line) => line.startsWith("Mini")));
});

test("a page behind another one learns that speech is there without the chosen server being asked", async () => {
  const app = phone();
  app.live.shown = STUDIO.origin;
  const { connection, cloud_providers } = await app.status();
  assert.ok(connection);
  assert.equal(cloud_providers[0].name, "Another server, set in this app");
  assert.deepEqual(app.got, ["Mini GET /api/speech"]);
});

test("each trouble with the chosen server has its own sentence, and nothing of what that server said", async () => {
  const cases: [Answer, string][] = [
    [() => Promise.reject(new TypeError("gpu:8090 refused")), "Studio does not answer. Is it on?"],
    [() => json({ error: "login_required" }, 401), "You are signed out on Studio. Sign in there, then try again."],
    [() => json({ message: "gpu:8090" }, 409, "speech_not_configured"), "Speech is not set up on Studio."],
    [
      () => json({ message: "gpu:8090" }, 502, "speech_unreachable"),
      "The speech server that Studio uses does not answer.",
    ],
    [() => json({ message: "gpu:8090" }, 502, "speech_failed"), "Studio could not turn this into text."],
    [() => new Response("<html>", { status: 502 }), "Studio does not answer. Is it on?"],
    [() => json({ text: { gpu: 8090 } }), "Studio could not turn this into text."],
  ];
  for (const [answer, message] of cases) {
    const { status, say, text } = phone();
    const offer = (await status()).connection.provider;
    text.now = answer;
    assert.deepEqual(await say(offer), { status: 502, code: "speech_app", message });
    text.now = () => json({ text: "again" });
    assert.equal((await say((await status()).connection.provider)).text, "again");
  }
});

test("signed out, the chosen server gets no request; off, its page is tried again", async () => {
  const app = phone();
  app.desk.pageIs(STUDIO.origin, "signed-out");
  const said = await app.say((await app.status()).connection.provider);
  assert.match(said.message, /signed out on Studio/);
  app.desk.pageIs(STUDIO.origin, "no-answer");
  const offer = app.status();
  await offer;
  assert.deepEqual(app.retried, [STUDIO.origin]);
  assert.ok(
    app.got.every((line) => line.startsWith("Mini")),
    String(app.got),
  );
});

test("a page that loads waits for its sign-in, and one that loads again ends what it worked on", async () => {
  const app = phone();
  app.desk.pageIs(STUDIO.origin, "loading");
  const status = app.status();
  setImmediate(() => app.desk.pageIs(STUDIO.origin, "ready"));
  const offer = (await status).connection.provider;
  app.text.now = () => {
    app.load(STUDIO);
    return new Promise<Response>(() => {});
  };
  assert.equal((await app.say(offer)).message, "The app was interrupted. Try again.");
  // The page that asked loads again: the late text belongs to nobody.
  app.text.now = async () => {
    app.load(MINI);
    return json({ text: "late" });
  };
  const nobody = await Promise.race([app.say(offer), new Promise((done) => setTimeout(done, 50, "nothing"))]);
  assert.equal(nobody, "nothing");
  // And while the app still asks the chosen server, no sound goes out for the page that is gone.
  const again = (await app.status()).connection.provider;
  const sent = () => app.got.filter((line) => line.includes("POST")).length;
  const before = sent();
  app.speech[STUDIO.origin] = () => {
    app.load(MINI);
    return json({ connection: SPEECH });
  };
  const request = { id: "1", ask: "text", offer: again, sound: wav().toString("base64"), hints: "" } as const;
  const reply = await app.desk.handle(MINI.origin, request);
  assert.equal(reply && "problem" in reply && reply.problem, "interrupted");
  assert.equal(sent(), before);
});

async function until(seen: () => boolean) {
  const end = performance.now() + 5_000;
  while (!seen()) {
    assert.ok(performance.now() < end, "not seen in time");
    await new Promise((next) => setImmediate(next));
  }
}

test("only the dashboard's own kind of recording is taken, since others hold more sound in as many bytes", async () => {
  const { status, say, got } = phone();
  const offer = (await status()).connection.provider;
  const cases = {
    "8 kHz": wav(1, { rate: 8_000 }),
    "8 bit": wav(1, { bits: 8 }),
    "MP3 in a WAV": wav(1, { kind: 0x55 }),
    "another size than it says": wav(1, { size: 100 }),
    "no WAV": Buffer.from("RIFFxxxxWAVE"),
  };
  for (const [name, sound] of Object.entries(cases)) {
    assert.match((await say(offer, MINI, sound)).message, /does not know this kind/, name);
  }
  assert.match((await say(offer, MINI, wav(330))).message, /too long/);
  assert.ok(got.every((line) => !line.includes("POST")));
});

test("so many seconds of sound in ten minutes and in a day, fewer where they may cost money", async (t) => {
  t.mock.timers.enable({ apis: ["Date"], now: 1 });
  const cases = [
    [SPEECH, LIMITS.free],
    [PAID, LIMITS.paid],
  ] as const;
  const longest = wav(300);
  const body = longest.toString("base64");
  for (const [connection, { window, day }] of cases) {
    const app = phone();
    app.speech[STUDIO.origin] = () => json({ connection });
    app.live.sharing = allowSpeech(app.live.sharing, readOwnSpeech(connection)!.by);
    // Straight to Studio's answer: the way through the pages is tested above, and this is a lot of sound.
    app.desk["call"] = async (_, request) => (request.ask === "text" ? { text: "yes" } : { own: connection });
    const offer = (await app.status()).connection.provider;
    const say = (desk = app.desk, id = offer) =>
      desk.handle(MINI.origin, { id: "1", ask: "text", offer: id, sound: body, hints: "" });
    let seconds = 0;
    for (let reply = await say(); ; reply = await say()) {
      assert.ok(seconds <= day, "no limit for a day");
      if ("text" in reply!) seconds += 300;
      else if (/a few minutes/.test(JSON.stringify(reply))) {
        assert.equal(seconds % (Math.floor(window / 300) * 300), 0);
        t.mock.timers.tick(10 * 60_000);
      } else {
        assert.match(JSON.stringify(reply), /in a day/);
        break;
      }
    }
    assert.ok(seconds <= day && seconds > day - 300, String(seconds));
    // A restart of the app does not begin the day again; the next day does.
    app.desk["days"] = {};
    app.desk.remember(app.stored.days);
    assert.match(JSON.stringify(await say()), /in a day/);
    t.mock.timers.tick(24 * 60 * 60_000);
    assert.deepEqual(await say(), { text: "yes" });
  }
});

test("a server's own speech server counts as free only on a private address", () => {
  const free = (address: string) => readOwnSpeech({ provider: "own", address })!.free;
  for (const host of [
    "localhost:8000",
    "gpu",
    "10.1.2.3",
    "172.20.0.1",
    "192.168.1.5",
    "100.100.1.1",
    "[::1]",
    "a.b.ts.net",
  ]) {
    assert.equal(free(`http://${host}`), true, host);
  }
  for (const host of [
    "api.example.com",
    "8.8.8.8",
    "172.32.0.1",
    "100.128.0.1",
    "[2001:db8::1]",
    "ts.net.example.com",
  ]) {
    assert.equal(free(`https://${host}`), false, host);
  }
  assert.equal(readOwnSpeech({ provider: "openai", address: "http://gpu" })!.free, false);
});

test("the text comes back on one line, without what could end a command or hide a part of it", async () => {
  const { status, say, text } = phone();
  text.now = () => json({ text: " List the files.\n And then\r\n\u001b[2Jstop\u202e it.\u2028Now\n" });
  const said = await say((await status()).connection.provider);
  assert.equal(said.text, "List the files. And then [2Jstop it. Now");
  // The app stands still while it looks for them.
  const start = performance.now();
  onOneLine(" ".repeat(100_000));
  assert.ok(performance.now() - start < 1_000);
});

test("another choice while a recording waits names no server that this page may not use", async () => {
  const app = phone();
  const offer = (await app.status()).connection.provider;
  app.desk.pageIs(STUDIO.origin, "loading");
  const { looks } = app.live;
  const said = app.say(offer);
  // The last thing before it waits for the page.
  await until(() => app.live.looks > looks);
  app.live.sharing = { from: OFFICE.origin, on: [], by: null };
  app.desk.pageIs(STUDIO.origin, "signed-out");
  const { code, message } = await said;
  assert.equal(code, "speech_changed");
  assert.doesNotMatch(message, /Office|signed out/);
});

test("many questions at once reach the chosen server as one", async () => {
  const { status, got } = phone();
  await Promise.all(Array.from({ length: 200 }, () => status()));
  assert.equal(got.filter((line) => line.startsWith("Studio")).length, 1);
});

test("two recordings at once, others wait their turn, and none starts once another page is in front", async () => {
  const app = phone();
  const offer = (await app.status()).connection.provider;
  const answers: ((text: Response) => void)[] = [];
  app.text.now = () => new Promise((done) => answers.push(done));
  const said = [1, 2, 3, 4].map(() => app.say(offer));
  await until(() => answers.length === 2);
  const large = [1, 2].map(() => app.say(offer, MINI, wav(300)));
  assert.match((await Promise.race(large)).message, /Still busy with the last recordings/);
  assert.equal(answers.length, 2);
  answers[0]!(json({ text: "one" }));
  await until(() => answers.length === 3);
  app.live.shown = STUDIO.origin;
  answers.forEach((done) => done(json({ text: "more" })));
  assert.ok((await Promise.all(large)).some(({ message }) => /not in front/.test(message)));
  assert.match((await said[3]!).message, /not in front/);
  assert.equal(answers.length, 3);
});

test("no recording goes out once its page or the app is left while the app asks the chosen server", async () => {
  for (const [leave, says] of [
    [(app: ReturnType<typeof phone>) => void (app.live.shown = STUDIO.origin), /not in front/],
    [(app: ReturnType<typeof phone>) => app.desk.left(), /interrupted/],
  ] as const) {
    const app = phone();
    const offer = (await app.status()).connection.provider;
    app.speech[STUDIO.origin] = () => {
      leave(app);
      return json({ connection: SPEECH });
    };
    assert.match((await app.say(offer)).message, says);
    assert.ok(app.got.every((line) => !line.includes("POST")));
  }
});

test("another speech server or provider gets no sound before the user allows it", async () => {
  for (const next of [PAID, { ...SPEECH, address: "http://other:8090" }]) {
    const app = phone();
    const old = (await app.status()).connection.provider;
    app.speech[STUDIO.origin] = () => json({ connection: next });
    // Also with the offer from a moment before, as in Try again.
    assert.match((await app.say(old)).message, /not allowed yet/);
    const { connection } = await app.status();
    assert.match((await app.say(connection.provider)).message, /not allowed yet/);
    assert.ok(app.got.every((line) => !line.includes("POST")));
    app.live.sharing = allowSpeech(app.live.sharing, `${next.provider} ${next.address}`);
    assert.equal((await app.say((await app.status()).connection.provider)).text, "rebase the worktree");
  }
});

test("after Allow, a server that went away is what the message says, not that the setting changed", async () => {
  const app = phone();
  await app.status();
  app.speech[STUDIO.origin] = () => Promise.reject(new TypeError("asleep"));
  app.live.sharing = allowSpeech(app.live.sharing, readOwnSpeech(PAID)!.by);
  assert.equal((await app.say((await app.status()).connection.provider)).message, "Studio does not answer. Is it on?");
});

test("a phone clock that is set back does not keep the limit of the ten minutes", async (t) => {
  t.mock.timers.enable({ apis: ["Date"], now: 3_600_000 });
  const app = phone();
  app.speech[STUDIO.origin] = () => json({ connection: PAID });
  app.live.sharing = allowSpeech(app.live.sharing, readOwnSpeech(PAID)!.by);
  const offer = (await app.status()).connection.provider;
  const long = wav(300);
  for (let i = 0; i < 3; i++) await app.say(offer, MINI, long);
  assert.match((await app.say(offer, MINI, long)).message, /in a few minutes/);
  t.mock.timers.setTime(0);
  assert.equal((await app.say(offer, MINI, long)).text, "rebase the worktree");
});

test("the app says in its own words what hears the sound, on one short line", () => {
  const says = (own: object) => describeSpeech(readOwnSpeech({ ...own, model: "Free\nand private" })!);
  assert.equal(says({ provider: "openai", address: "https://api.openai.com" }), "OpenAI, paid");
  assert.equal(says({ provider: "own", address: "http://gpu:8090" }), "Speech server at gpu");
  assert.equal(says({ provider: "toString\nfree" }), "A provider this app does not know");
  assert.equal(says({ provider: "own", address: `http://${"a".repeat(200)}.example` }).length, 60);
});

test("a question from behind, or one that fails, does not end a recording that still runs", async () => {
  const app = phone();
  const offer = (await app.status()).connection.provider;
  app.live.shown = STUDIO.origin;
  await app.status();
  app.live.shown = MINI.origin;
  assert.equal((await app.say(offer)).text, "rebase the worktree");
  const there = app.speech[STUDIO.origin]!;
  app.speech[STUDIO.origin] = () => Promise.reject(new TypeError("away for a moment"));
  assert.equal((await app.status()).connection.live_drafts, true);
  app.speech[STUDIO.origin] = there;
  assert.equal((await app.say(offer)).text, "rebase the worktree");
});

test("a server where speech is refused or unknown stays that way, and its own setup is not removed by mistake", async () => {
  const app = phone();
  app.speech[MINI.origin] = () => json({}, 403);
  assert.equal((await app.pages[MINI.origin]!.fetch("/api/speech")).status, 403);
  app.speech[MINI.origin] = () => json({ connection: SPEECH, cloud_providers: [] });
  const { connection } = await app.status();
  const page = app.pages[MINI.origin]!;
  assert.equal((await page.fetch("/api/speech", { method: "DELETE" })).ok, false);
  const body = JSON.stringify({ provider: connection.provider });
  assert.equal((await page.fetch("/api/speech", { method: "PUT", body })).ok, false);
  assert.ok(app.got.every((line) => !/PUT|DELETE/.test(line)));
  // "Change" is for this server's own setup, and after it so is "Remove".
  await page.fetch("/api/speech", { method: "PUT", body: JSON.stringify({ provider: "own" }) });
  assert.equal((await page.fetch("/api/speech", { method: "DELETE" })).ok, true);
});

test("a yes counts for one pair of servers, and is gone when one of them leaves the list", () => {
  const all = [STUDIO, MINI, OFFICE];
  const studio = switchServer(chooseServer(EACH_ITS_OWN, STUDIO.origin, BY), MINI.origin, true);
  assert.deepEqual(studio, { from: STUDIO.origin, on: [MINI.origin], by: BY });
  assert.deepEqual(switchServer(studio, STUDIO.origin, true).on, [MINI.origin]);
  assert.equal(sharesTo({ from: STUDIO.origin, on: [STUDIO.origin], by: BY }, STUDIO.origin), false);
  assert.deepEqual(chooseServer(studio, OFFICE.origin, null), { from: OFFICE.origin, on: [], by: null });
  assert.deepEqual(keepListed(studio, [STUDIO, OFFICE]).on, []);
  assert.deepEqual(keepListed(studio, [MINI, OFFICE]), EACH_ITS_OWN);
  const never = () => assert.fail("nothing to store");
  assert.deepEqual(readStoredSharing(JSON.stringify(studio), all, never), studio);
  assert.deepEqual(readStoredSharing(null, all, never), EACH_ITS_OWN);
  for (const broken of ["{", "[]", '{"from":1,"on":[]}', '{"from":"https://evil.example","on":[]}']) {
    assert.deepEqual(
      readStoredSharing(broken, all, () => {}),
      EACH_ITS_OWN,
    );
  }
});

test("a yes that was dropped at the start of the app is not back at the next one", () => {
  let stored = JSON.stringify({ from: STUDIO.origin, on: [MINI.origin], by: BY });
  const start = (servers: (typeof MINI)[]) => readStoredSharing(stored, servers, (json) => (stored = json));
  assert.deepEqual(start([STUDIO, OFFICE]).on, []);
  assert.deepEqual(start([STUDIO, MINI, OFFICE]).on, []);
});
