import { expect, it } from "vitest";
import type { PluginPage } from "../api";
import { buildPluginPageActions } from "../pluginPages";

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
