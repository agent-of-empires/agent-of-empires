import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import vm from "node:vm";
import { readMessage } from "./bridge.ts";
import { appEdges, macScript, microphoneName } from "./macPage.ts";
import { canStep, countOnce, nextSize, readStoredSize, scaleOf, SIZES } from "./size.ts";

const SHEETS = () => {
  const css: string[] = [];
  class CSSStyleSheet {
    replaceSync = (text: string) => void css.push(text);
  }
  return { css, CSSStyleSheet, document: { adoptedStyleSheets: ["the page's own"] as unknown[] } };
};

test("a page is as large as in Safari until someone changes it", () => {
  assert.equal(readStoredSize(null), 1);
  assert.equal(readStoredSize("7"), 1);
  assert.equal(readStoredSize("1.25"), 1.25);
  // macOS's 77 percent and ours together.
  assert.ok(Math.abs(scaleOf(1) * 0.77 - 1) < 1e-9);
});

test("the size goes step by step, stops at both ends and can go back", () => {
  let size = 1;
  for (let i = 0; i < 20; i++) size = nextSize(size, 1);
  assert.equal(size, SIZES.at(-1));
  for (let i = 0; i < 20; i++) size = nextSize(size, -1);
  assert.equal(size, SIZES[0]);
  assert.equal(nextSize(size, 0), 1);
});

test("one press counts once, whether the menu bar or the page says it first, and a held key goes on", () => {
  for (const [first, second] of [
    ["menu", "page"],
    ["page", "menu"],
  ] as const) {
    let time = 1000;
    const counts = countOnce(() => time);
    assert.equal(counts(first), true);
    assert.equal(counts(second), false);
    time += 30;
    assert.equal(counts(first), true);
    assert.equal(counts(second), false);
    time += 500;
    assert.equal(counts(second), true);
  }
});

test("the menu bar offers no step past either end", () => {
  assert.deepEqual([canStep(0.8, -1), canStep(0.8, 1), canStep(1, -1), canStep(1, 1)], [false, true, true, true]);
  assert.deepEqual([canStep(2, -1), canStep(2, 1)], [true, false]);
});

test("a page sends Cmd +, Cmd - and Cmd 0, and leaves every other key alone", () => {
  let listener: (event: object) => void = () => {};
  const sent: string[] = [];
  const page = {
    addEventListener: (_: string, added: typeof listener) => (listener = added),
    ReactNativeWebView: { postMessage: (text: string) => sent.push(text) },
  };
  vm.runInNewContext(macScript(true, "secret"), { ...page, ...SHEETS(), window: page });
  const press = (key: string, more: object = {}) => {
    let taken = false;
    const stop = () => (taken = true);
    listener({
      key,
      metaKey: true,
      ctrlKey: false,
      altKey: false,
      preventDefault: stop,
      stopPropagation: stop,
      ...more,
    });
    return taken;
  };
  assert.ok(["+", "=", "-", "0"].every((key) => press(key)));
  assert.deepEqual(
    sent.map((text) => readMessage(text, "secret")),
    [1, 1, -1, 0].map((by) => ({ kind: "size", by })),
  );
  assert.equal(readMessage(sent[0]!, "other"), null);
  assert.ok(!press("k") && !press("+", { metaKey: false }));
  assert.ok(!press("-", { ctrlKey: true }) && !press("0", { altKey: true }));
  assert.equal(sent.length, 4);
  assert.equal(readMessage(JSON.stringify({ kind: "size", by: 5, key: "secret" }), "secret"), null);
});

test("on a Mac there is no strip for a phone's clock, in the page and above it", () => {
  const page = SHEETS();
  vm.runInNewContext(macScript(true, "secret"), { ...page, window: {}, addEventListener: () => {} });
  assert.deepEqual(page.css, [":root { --page-top: 0px !important; } .safe-area-inset { padding-top: 0 !important; }"]);
  assert.equal(page.document.adoptedStyleSheets.length, 2);
  for (const underClock of [true, false]) assert.deepEqual(appEdges(true, underClock), ["left", "right"]);
});

/** A page on a Mac over a pretend native recorder, which answers `ask` and `start` as told. */
function recorder(answers: { ask?: () => Promise<unknown>; start?: () => Promise<unknown> }) {
  const said: unknown[] = [];
  const pieces: unknown[] = [];
  const postMessage = (message: { do: string; id?: number }) => {
    said.push(message.id === undefined ? message.do : `${message.do} ${message.id}`);
    if (message.do === "ask") return answers.ask?.() ?? Promise.resolve();
    if (message.do === "start") return answers.start?.() ?? Promise.resolve({ id: 7, rate: 48000 });
    return Promise.resolve(message.do === "read" ? pieces.shift() : undefined);
  };
  const window: Record<string, any> = { aoeApp: {}, webkit: { messageHandlers: { aoeSound: { postMessage } } } };
  const context = { ...SHEETS(), window, atob, addEventListener: () => {} };
  vm.runInNewContext(macScript(true, "secret"), context);
  return { said, pieces, app: window.aoeApp };
}

test("on a Mac the app records for the page: the questions first, then piece by piece", async () => {
  const { said, pieces, app } = recorder({});
  const sound = await app.openMicrophone();
  assert.deepEqual([said, sound.rate], [["new page", "ask", "start"], 48000]);
  pieces.push(Buffer.from(new Int16Array([0, 16384, -32768]).buffer).toString("base64"), null);
  assert.deepEqual([...(await sound.read())], [0, 0.5, -1]);
  assert.equal(await sound.read(), null, "over");
  sound.close();
  assert.deepEqual(said.slice(3), ["read 7", "read 7", "close 7"]);
});

test("a page learns in plain words why the app does not record, and an older app offers nothing", async () => {
  const no = (why: string) => async () => Promise.reject(new Error(why));
  const asked = recorder({ ask: no("system") });
  await assert.rejects(asked.app.openMicrophone(), /^Error: macOS does not let aoe use the microphone/);
  assert.deepEqual(asked.said, ["new page", "ask"], "nothing starts");
  const ios = readFileSync(new URL("../modules/page-top/ios/PageSound.m", import.meta.url), "utf8");
  for (const why of ["server", "system", "none"]) {
    assert.ok(ios.includes(`@"${why}"`), why);
    await assert.rejects(
      recorder({ start: no(why) }).app.openMicrophone(),
      (e: Error) => !/did not open/.test(e.message),
    );
  }
  await assert.rejects(recorder({ ask: no("refused") }).app.openMicrophone(), /did not open/);
  const older = { aoeApp: {} as Record<string, unknown> };
  vm.runInNewContext(macScript(true, "secret"), { ...SHEETS(), window: older, addEventListener: () => {} });
  assert.equal("openMicrophone" in older.aoeApp, false);
});

test("a removed server's yes to the microphone is found under the name it was kept by", () => {
  const read = (file: string) => readFileSync(new URL(`../modules/${file}`, import.meta.url), "utf8");
  const kept = read("page-top/ios/PageTop.m");
  assert.ok(kept.includes('@"%@://%@:%ld", origin.protocol, origin.host, (long)origin.port'));
  for (const file of [kept, read("aoe-mac/ios/AoeMacModule.swift")]) assert.ok(file.includes('"microphone-servers"'));
  assert.equal(microphoneName("https://mini.example.ts.net"), "https://mini.example.ts.net:0");
  assert.equal(microphoneName("https://mini.example.ts.net:8443"), "https://mini.example.ts.net:8443");
});

test("without a Mac everything stays as it was", () => {
  assert.equal(macScript(false, "secret"), "");
  assert.deepEqual(appEdges(false, true), ["left", "right"]);
  assert.deepEqual(appEdges(false, false), ["top", "left", "right"]);
});
