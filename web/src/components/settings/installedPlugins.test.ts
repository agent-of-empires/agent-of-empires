import { describe, expect, it } from "vitest";

import type { PluginView } from "../../lib/api";
import { githubUrl, splitInstalled, type CheckedUpdate } from "./installedPlugins";

const plugin = (id: string, builtin = false): PluginView =>
  ({ id, builtin, version: "1.0.0", revision: "commitA", source: `gh:acme/${id}` }) as PluginView;
const update = (id: string, over: Partial<CheckedUpdate> = {}): CheckedUpdate => ({
  id,
  source: `gh:acme/${id}`,
  current: "1.0.0",
  available: "1.1.0",
  needs_update: true,
  error: null,
  installed: "commitA",
  ...over,
});

describe("splitInstalled", () => {
  const plugins = [plugin("aoe.web", true), plugin("a"), plugin("b")];
  it.each([
    ["no check yet", {}, 0],
    ["an update for one of yours", { a: update("a") }, 1],
    ["a result from before a reinstall of the same version", { a: update("a", { installed: "commit0" }) }, 0],
    ["a result for the same revision from another source", { a: update("a", { source: "gh:other/a" }) }, 0],
    ["a failed check", { a: update("a", { needs_update: false, available: null, error: "offline" }) }, 0],
    ["two up to date, one not", { a: update("a"), b: update("b", { needs_update: false }) }, 1],
  ])("%s", (_label, updates, count) => {
    const split = splitInstalled(plugins, updates);
    expect(split.yours.map((p) => p.id)).toEqual(["a", "b"]);
    expect(split.builtIn.map((p) => p.id)).toEqual(["aoe.web"]);
    expect(split.updateCount).toBe(count);
  });
});

it.each([
  ["gh:acme/widget", "https://github.com/acme/widget"],
  ["gh:acme/widget@v1.2", "https://github.com/acme/widget"],
  ["/home/me/plugins/widget", null],
  [null, null],
])("githubUrl(%s)", (source, url) => expect(githubUrl(source)).toBe(url));
