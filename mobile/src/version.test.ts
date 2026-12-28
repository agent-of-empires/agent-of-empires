import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import config from "../app.config.ts";
import { NEWS, readNews, VERSION } from "./version.ts";

test("an update goes only to the build its version number names", () => {
  const { expo } = JSON.parse(readFileSync(new URL("../app.json", import.meta.url), "utf8"));
  assert.equal(VERSION.split(".")[0], expo.runtimeVersion);
  assert.equal(expo.version.split(".")[0], expo.runtimeVersion);
});

test("an update says what is new to the version before it", () => {
  const { expo } = JSON.parse(readFileSync(new URL("../app.json", import.meta.url), "utf8"));
  const expoClient = config({ config: expo } as Parameters<typeof config>[0]);
  assert.deepEqual(readNews({ extra: { expoClient } }), { version: VERSION, news: NEWS });
  assert.equal(readNews({ extra: { expoClient: expo } }), null, "without app.config.ts it says nothing");
  assert.equal(readNews(undefined), null, "a step back to the built-in version has no manifest");
});
