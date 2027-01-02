import { expect, it } from "vitest";
import type { PluginPage } from "../api";
import { buildPluginPageActions, pageCount, pageRows } from "../pluginPages";

const page = (id: string, hidden?: boolean): PluginPage => ({
  plugin_id: "acme.kit",
  id,
  title: id,
  icon: null,
  url: `/api/plugins/acme.kit/pages/${id}`,
  capabilities: [],
  hidden,
});

it("offers a palette entry per listed page, none for one whose setting is off", () => {
  expect(buildPluginPageActions(null)).toEqual([]);
  // An older daemon sends no `hidden`.
  const actions = buildPluginPageActions([page("board"), page("stats", true), page("desk", false)]);
  expect(actions.map((a) => a.id)).toEqual(["plugin-page:acme.kit:board", "plugin-page:acme.kit:desk"]);
});

it("leaves out a page's bad rows, and ignores a bad list or one of a page that hears no link", () => {
  const desks = { ...page("desks"), deep_link: true };
  const read = (rows: unknown, of = desks) => {
    const entries = [{ plugin_id: "acme.kit", id: "desks", slot: "page", payload: { aoe: { count: 2, rows } } }];
    expect(pageCount(entries, of)?.count).toBe(2);
    return pageRows(entries, of).map((row) => row.link);
  };
  const row = { link: "build", title: "Build" };
  const bad = [
    null,
    "build",
    { title: "No link" },
    { link: "a/../b", title: "Not a link" },
    { link: "a" },
    { link: "b", title: "" },
    { link: "c", title: "c".repeat(81) },
    { link: "d", title: "D", icon: 1 },
    { link: "e", title: "E", count: -1 },
    { link: "f", title: "F", count: "3" },
    { link: "g", title: "G", label: "g".repeat(81) },
    { ...row, title: "The same link again" },
  ];
  expect(read([row, ...bad, { link: "docs", title: "Docs", icon: "book", count: 0, label: "Paused" }])).toEqual([
    "build",
    "docs",
  ]);
  expect(read(Array.from({ length: 60 }, (_, i) => ({ link: `l${i}`, title: "L" })))).toHaveLength(50);
  for (const list of [undefined, null, {}, "build", 3]) expect(read(list)).toEqual([]);
  expect(read([row], page("desks"))).toEqual([]);
});
