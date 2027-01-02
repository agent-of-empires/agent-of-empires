import { describe, expect, it } from "vitest";

import type { PluginUpdateStatus, PluginView } from "../../lib/api";
import { githubUrl, splitInstalled, updateFor } from "./installedPlugins";

const plugin = (id: string, builtin = false): PluginView =>
  ({
    id,
    builtin,
    version: "1.0.0",
    revision: "commitA",
    installation_id: "installA",
    source: `gh:acme/${id}`,
  }) as PluginView;
const update = (id: string, over: Partial<PluginUpdateStatus> = {}): PluginUpdateStatus => ({
  id,
  source: `gh:acme/${id}`,
  current: "1.0.0",
  available: "1.1.0",
  needs_update: true,
  error: null,
  installation_id: "installA",
  ...over,
});

describe("splitInstalled", () => {
  const plugins = [plugin("aoe.web", true), plugin("a"), plugin("b")];
  it.each([
    ["no check yet", {}, 0],
    ["an update for one of yours", { a: update("a") }, 1],
    ["a result from before a reinstall of the same revision", { a: update("a", { installation_id: "install0" }) }, 0],
    ["a result without an installation identity", { a: update("a", { installation_id: null }) }, 0],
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

it("does not match two missing installation identities", () => {
  expect(updateFor({ ...plugin("a"), installation_id: null }, update("a", { installation_id: null }))).toBeUndefined();
});

it.each([
  ["gh:acme/widget", "https://github.com/acme/widget"],
  ["gh:acme/widget@v1.2", "https://github.com/acme/widget"],
  ["/home/me/plugins/widget", null],
  [null, null],
])("githubUrl(%s)", (source, url) => expect(githubUrl(source)).toBe(url));
