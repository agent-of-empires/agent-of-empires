import { describe, expect, it } from "vitest";
import {
  fieldShownOn,
  pageForTabId,
  profileScopedPages,
  resolveSettingsRoute,
  sectionShownOn,
  showsEveryProfile,
} from "../settingsRoutes";
import { descriptor } from "./fixtures";

const field = (key: string, web_tab?: string) => {
  const [section, name] = key.split(".");
  return descriptor({ section, field: name, label: name, web_tab });
};
// The Daemon names the page a field moved to by an earlier tab id.
const SCHEMA = [
  ...["acp.acp_defaults", "acp.rate_limit_auto_resume", "session.delete_to_trash", "session.smart_rename"].map((k) =>
    field(k),
  ),
  ...["web.notify_on_idle", "sound.enabled", "systemd.enabled", "serve.port", "sandbox.enabled_by_default"].map((k) =>
    field(k),
  ),
  field("web.auto_open_diff_pane", "panels"),
  field("web.mobile_key_bar", "terminal"),
  field("session.tie_workdir_to_name", "worktrees"),
  field("session.pre_trust_agent_folders", "worktrees"),
];

describe("resolveSettingsRoute", () => {
  it.each([
    // Every earlier tab id moves to the page that took it over.
    ["panels", null, false, "layout"],
    ["diff", null, false, "layout"],
    ["sound", null, false, "notifications"],
    ["mcp", null, false, "mcp-servers"],
    ["session", null, false, "defaults"],
    ["structured-view", null, false, "defaults"],
    ["worktree", null, false, "worktrees"],
    ["systemd", null, false, "idle-and-sleep"],
    ["terminal", null, false, "web-terminal"],
    ["telemetry", null, false, "usage-data"],
    ["logging", null, false, "logs"],
    // CityHall's Sessions tab was its trash fields, and CityHall has no Defaults.
    ["session", null, true, "trash"],
    ["mcp", null, true, "mcp-servers"],
    // A current page, the phone's list and an unknown id stay put.
    ["theme", null, false, null],
    ["logs", null, false, null],
    [null, null, false, null],
    ["nope", null, false, null],
    // `?field=` opens the page that now holds the key, whatever the tab says.
    [null, "acp.acp_defaults", false, "defaults"],
    ["structured-view", "acp.rate_limit_auto_resume", false, "defaults"],
    ["theme", "session.delete_to_trash", false, "trash"],
    ["session", "session.smart_rename", false, "defaults"],
    [null, "web.auto_open_diff_pane", false, "layout"],
    [null, "web.mobile_key_bar", false, "web-terminal"],
    ["session", "session.tie_workdir_to_name", false, "worktrees"],
    [null, "session.pre_trust_agent_folders", false, "worktrees"],
    [null, "web.notify_on_idle", false, "notifications"],
    [null, "sound.enabled", false, "notifications"],
    [null, "systemd.enabled", false, "idle-and-sleep"],
    [null, "serve.port", false, "updates"],
    ["sandbox", "sandbox.enabled_by_default", false, null],
    // An unknown key, or one on a page CityHall hides, leaves the tab to decide.
    ["sandbox", "made_up.x", false, null],
    [null, "nodot", false, null],
    ["mcp", "acp.acp_defaults", true, "mcp-servers"],
    ["theme", "session.delete_to_trash", true, "trash"],
  ] as const)("%s with ?field=%s (CityHall %s) goes to %s", (tab, key, cityhall, expected) => {
    expect(resolveSettingsRoute(tab, key, cityhall, SCHEMA)).toBe(expected);
  });

  it("resolves only the tab until the schema says which page holds the field", () => {
    expect(resolveSettingsRoute(null, "web.auto_open_diff_pane", false, null)).toBeNull();
    expect(resolveSettingsRoute("diff", "web.auto_open_diff_pane", false, null)).toBe("layout");
    expect(resolveSettingsRoute("theme", "web.auto_open_diff_pane", false, null)).toBeNull();
  });
});

describe("showsEveryProfile", () => {
  const global = (key: string, over: Partial<ReturnType<typeof descriptor>> = {}) => ({
    ...field(key),
    profile_overridable: false,
    ...over,
  });
  it.each([
    ["an opted-in page whose fields are all global", [global("theme.name"), global("theme.color_mode")], "theme", true],
    [
      "an opted-in page with a per-Profile field",
      [global("theme.name"), field("theme.idle_decay_minutes")],
      "theme",
      false,
    ],
    [
      "a per-Profile field that moved off the page",
      [global("theme.name"), { ...field("theme.idle_decay_minutes"), web_tab: "layout" }],
      "theme",
      true,
    ],
    [
      "a local-only per-Profile field, which the page doesn't show",
      [global("theme.name"), { ...field("theme.x"), web_write: { policy: "local_only" as const } }],
      "theme",
      true,
    ],
    ["an opted-in page with no fields yet", [], "theme", false],
    ["a page that hasn't opted in, though its fields are all global", [global("logging.default_level")], "logs", false],
  ] as const)("%s", (_, schema, tab, shown) => {
    expect(showsEveryProfile([...schema], tab)).toBe(shown);
  });
});

describe("pageForTabId", () => {
  it("maps a remembered earlier tab id, as a browser's last-tab key may hold one", () => {
    expect(pageForTabId("diff", false)).toBe("layout");
    expect(pageForTabId("session", true)).toBe("trash");
    expect(pageForTabId("trash", false)).toBe("trash");
    expect(pageForTabId("nope", false)).toBeUndefined();
  });
});

describe("profileScopedPages", () => {
  it("lists, in nav order, each page that renders a field a Profile can override", () => {
    const overridable = [
      "session.default_tool",
      "acp.default_agent",
      "session.delete_to_trash",
      "theme.name",
      "sandbox.default_image",
      "worktree.path_template",
      "tmux.status_bar",
      "updates.update_check_mode",
      "mcp.access",
      "diff.context_lines",
    ].map((k) => field(k));
    const notOverridable = descriptor({
      section: "systemd",
      field: "enabled",
      label: "enabled",
      profile_overridable: false,
    });
    const localOnly = descriptor({
      section: "sound",
      field: "enabled",
      label: "enabled",
      web_write: { policy: "local_only", reason: "" },
    });
    expect(profileScopedPages([...overridable, notOverridable, localOnly])).toEqual([
      "theme",
      "mcp-servers",
      "defaults",
      "worktrees",
      "sandbox",
      "trash",
      "tmux",
      "updates",
    ]);
  });
});

describe("sectionShownOn and fieldShownOn", () => {
  it.each([
    ["systemd.enabled", undefined, "linux", true],
    ["systemd.enabled", undefined, "macos", false],
    ["systemd.enabled", undefined, undefined, false],
    ["session.prevent_sleep_when_active", "idle-and-sleep", "macos", true],
    ["acp.auto_stop_idle_secs", "idle-and-sleep", undefined, true],
    ["tmux.mouse", undefined, "macos", true],
  ] as const)("%s (web_tab %s) for a Daemon on %s: %s", (key, webTab, platform, shown) => {
    expect(sectionShownOn("idle-and-sleep", key.split(".")[0]!, platform)).toBe(shown);
    expect(fieldShownOn(field(key, webTab), platform)).toBe(shown);
  });

  it("keeps a field with no page, which the palette still toggles directly", () => {
    expect(fieldShownOn(field("status_hooks.enabled"), "macos")).toBe(true);
  });
});
