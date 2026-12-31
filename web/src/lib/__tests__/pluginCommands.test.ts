import { describe, expect, it, vi } from "vitest";

import type { PluginCommand, PluginUiEntry } from "../api";
import { buildPluginCommandActions, pickKeybindEffect, resolveCommandLinks } from "../pluginCommands";

vi.mock("../api", async (orig) => ({
  ...(await orig<typeof import("../api")>()),
  invokePluginCommand: vi.fn().mockResolvedValue(true),
}));
import { invokePluginCommand } from "../api";

const openPr: PluginCommand = {
  fqid: "plugin.acme.github.open_pr",
  plugin_id: "acme.github",
  id: "open_pr",
  title: "Open GitHub PR",
  description: "",
  keybinds: ["Ctrl+Shift+G"],
  action: { kind: "open-ui-link", slot: "row-column", id: "pr" },
};
const refresh: PluginCommand = {
  ...openPr,
  fqid: "plugin.acme.github.refresh",
  id: "refresh",
  title: "Refresh PRs",
  keybinds: ["Ctrl+Shift+R"],
  action: null,
};

const entry = (payload: Record<string, unknown>, plugin_id = "acme.github"): PluginUiEntry => ({
  plugin_id,
  slot: "row-column",
  id: "pr",
  session_id: "s1",
  payload,
});
const prA = { href: "https://github.com/o/a/pull/1", tooltip: "a: PR #1" };
const prB = { href: "https://github.com/o/b/pull/2", tooltip: "b: PR #2" };
const key = (k: string, over: Partial<KeyboardEvent> = {}) =>
  ({ ctrlKey: true, shiftKey: true, altKey: false, metaKey: false, key: k, ...over }) as KeyboardEvent;

describe("resolveCommandLinks", () => {
  it.each<[string, Record<string, unknown>, { href: string; label: string }[]]>([
    [
      "one link per item href",
      { items: [prA, prB, { tooltip: "c: no PR" }] },
      [
        { href: prA.href, label: prA.tooltip },
        { href: prB.href, label: prB.tooltip },
      ],
    ],
    ["deduped hrefs", { items: [prA, prA] }, [{ href: prA.href, label: prA.tooltip }]],
    ["malformed items skipped", { items: [null, "nope", 42, prA] }, [{ href: prA.href, label: prA.tooltip }]],
    ["items: [] clears the top-level href", { items: [], href: "https://github.com/o/a/pull/9" }, []],
    [
      "the top-level href fallback",
      { href: "https://github.com/o/a/pull/9" },
      [{ href: "https://github.com/o/a/pull/9", label: "https://github.com/o/a/pull/9" }],
    ],
  ])("%s", (_name, payload, expected) => {
    expect(resolveCommandLinks(openPr, [entry(payload)], "s1")).toEqual(expected);
  });
});

describe("buildPluginCommandActions", () => {
  it("invokes an action-less command only with an active session", () => {
    expect(buildPluginCommandActions([refresh], [], null)).toEqual([]);
    const [action] = buildPluginCommandActions([refresh], [], "s1");
    expect(action).toMatchObject({
      id: "plugin:plugin.acme.github.refresh",
      title: "Refresh PRs",
      shortcut: "Ctrl+Shift+R",
    });
    vi.mocked(invokePluginCommand).mockClear();
    action!.perform();
    expect(invokePluginCommand).toHaveBeenCalledWith("plugin.acme.github.refresh", "s1");
  });
});

describe("pickKeybindEffect", () => {
  const cmdA: PluginCommand = { ...openPr, fqid: "plugin.acme.a.open", plugin_id: "acme.a" };
  const cmdB: PluginCommand = { ...cmdA, fqid: "plugin.acme.b.open", plugin_id: "acme.b" };

  it.each<[string, PluginCommand[], PluginUiEntry[], string | null, KeyboardEvent, unknown]>([
    ["skips an action-less command without a session", [refresh], [], null, key("r"), null],
    [
      "falls through to a later command sharing the chord",
      [cmdA, cmdB],
      [entry({ href: "https://x.test/2" }, "acme.b")],
      "s1",
      key("g"),
      { kind: "open", href: "https://x.test/2" },
    ],
    ["returns null when nothing can execute", [cmdA, cmdB], [], "s1", key("g"), null],
    [
      "ignores non-matching chords",
      [cmdA],
      [entry({ href: "https://x.test/1" }, "acme.a")],
      "s1",
      key("x", { ctrlKey: false, shiftKey: false }),
      null,
    ],
  ])("%s", (_name, commands, entries, session, event, expected) => {
    expect(pickKeybindEffect(commands, entries, session, event)).toEqual(expected);
  });
});
